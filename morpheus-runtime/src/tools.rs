//! Pi-parity core tools for the built-in loop.
//!
//! The surface is deliberately small: four tools (`read`, `write`, `edit`,
//! `bash`) plus `read_handle` when handle receipts are active. Under
//! `freehand: on` the tool surface collapses to `bash` (and `read_handle`),
//! which is what makes the Freehand A2 prefix reduction real rather than
//! cosmetic. `edelweiss_verify` is always present in both modes: it is a
//! read-only, in-process formal check, so agents can verify a Verus core
//! without lowering Freehand.
//!
//! Every tool result passes through an [`OutputFilter`] at the boundary, so a
//! future RTK-style compressor or OS-level permission filter can plug in
//! without touching the loop. The default [`PassThroughFilter`] changes
//! nothing.
//!
//! Tool arguments are untrusted model output. No tool ever panics on bad
//! arguments: mistakes become a normal `is_error` tool result that the model
//! can read and correct.

use crate::adapters::PermissionPosture;
use crate::error::{Result, RuntimeError};
use crate::hash::sha256_hex;
use crate::mcp::McpManager;
use crate::memory::MemoryStore;
use crate::plugins::{active_plugin_tools, invoke_plugin_json, PluginManifest};
use crate::profiles::{TOOLSETS, WORKSPACES};
use crate::skills::SkillRegistry;
use crate::providers::{detect_image_media_type, ImagePart, MAX_IMAGE_ATTACHMENT_BYTES};
use morpheus_core::{FreehandMode, Grant, MarkState, PolicyAxes, ReceiptsMode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A `bash` call with no explicit timeout uses this value.
pub const DEFAULT_BASH_TIMEOUT_MS: u64 = 30_000;
/// Hard cap on an explicit `bash` timeout.
pub const MAX_BASH_TIMEOUT_MS: u64 = 600_000;
/// A `dispatch` call with no explicit timeout uses this value.
pub const DEFAULT_DISPATCH_TIMEOUT_MS: u64 = 300_000;
/// Hard cap on an explicit `dispatch` timeout.
pub const MAX_DISPATCH_TIMEOUT_MS: u64 = 600_000;
/// Cap on a single tool result kept in the conversation. Larger results are
/// either elided to a handle by the loop or truncated here.
pub const MAX_TOOL_OUTPUT_BYTES: usize = 256 * 1024;
/// Hard cap on a single file `read`; larger files must be inspected in slices
/// (for example with `bash`), so a multi-GB artifact cannot exhaust RAM.
pub const MAX_READ_BYTES: u64 = 32 * 1024 * 1024;

/// One tool call requested by the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Parsed JSON arguments. Providers hand us a JSON string; the loop turns
    /// it into a value before execution.
    pub input: Value,
}

impl ToolCall {
    pub fn new(id: impl Into<String>, name: impl Into<String>, input: Value) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            input,
        }
    }
}

/// The stable schema of one exposed tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: Cow<'static, str>,
    pub description: Cow<'static, str>,
    pub parameters: Value,
}

impl ToolDefinition {
    pub fn builtin(
        name: &'static str,
        description: &'static str,
        parameters: Value,
    ) -> Self {
        Self {
            name: Cow::Borrowed(name),
            description: Cow::Borrowed(description),
            parameters,
        }
    }

    pub fn from_plugin(manifest: &PluginManifest) -> Self {
        Self {
            name: Cow::Owned(manifest.name.clone()),
            description: Cow::Owned(if manifest.description.trim().is_empty() {
                format!("Plugin tool `{}`.", manifest.name)
            } else {
                manifest.description.clone()
            }),
            parameters: manifest
                .parameters
                .clone()
                .unwrap_or_else(|| json!({"type": "object", "additionalProperties": true})),
        }
    }

    /// OpenAI Chat Completions `tools` entry.
    pub fn to_openai(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.description,
                "parameters": self.parameters,
            }
        })
    }

    /// Anthropic Messages `tools` entry.
    pub fn to_anthropic(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "input_schema": self.parameters,
        })
    }
}

/// One executed tool result, already filtered for the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutcome {
    pub call_id: String,
    pub tool: String,
    pub content: String,
    pub is_error: bool,
    /// Optional multimodal images recovered or produced by this tool call
    /// (for example `read_handle` re-hydrating an evicted screenshot, or a
    /// plugin tool returning visual crops).
    pub images: Vec<ImagePart>,
}

impl ToolOutcome {
    pub fn bytes(&self) -> usize {
        self.content.len()
    }

    fn error(call_id: &str, tool: &str, message: impl Into<String>) -> Self {
        Self {
            call_id: call_id.to_string(),
            tool: tool.to_string(),
            content: message.into(),
            is_error: true,
            images: Vec::new(),
        }
    }
}

/// The tool-result boundary extension point.
pub trait OutputFilter: Send + Sync {
    fn filter(&self, tool: &str, content: &str) -> String;
}

/// The default filter: every byte is preserved.
#[derive(Debug, Default, Clone, Copy)]
pub struct PassThroughFilter;

impl OutputFilter for PassThroughFilter {
    fn filter(&self, _tool: &str, content: &str) -> String {
        content.to_string()
    }
}

/// True when the named toolset bit is set in `mask`.
pub fn toolset_granted(mask: u64, name: &str) -> bool {
    TOOLSETS
        .iter()
        .position(|candidate| *candidate == name)
        .map(|idx| (mask & (1u64 << idx)) != 0)
        .unwrap_or(false)
}

/// True when the named workspace bit is set in `mask`.
pub fn workspace_granted(mask: u64, name: &str) -> bool {
    WORKSPACES
        .iter()
        .position(|candidate| *candidate == name)
        .map(|idx| (mask & (1u64 << idx)) != 0)
        .unwrap_or(false)
}

fn read_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "read",
        "Read a UTF-8 text file inside the workspace. Optional 1-based start_line/end_line select a range.",
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Workspace-relative file path."},
                "start_line": {"type": "integer", "minimum": 1},
                "end_line": {"type": "integer", "minimum": 1}
            },
            "required": ["path"],
            "additionalProperties": false
        }),
    )
}

fn write_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "write",
        "Write a UTF-8 text file inside the workspace, creating parent directories. Returns the SHA-256 of the written bytes.",
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Workspace-relative file path."},
                "content": {"type": "string", "description": "Complete file contents."}
            },
            "required": ["path", "content"],
            "additionalProperties": false
        }),
    )
}

fn edit_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "edit",
        "Replace exactly one occurrence of old_string with new_string in a workspace file. Fails if the match is absent or ambiguous.",
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Workspace-relative file path."},
                "old_string": {"type": "string", "description": "Exact text to replace; must occur exactly once."},
                "new_string": {"type": "string", "description": "Replacement text."}
            },
            "required": ["path", "old_string", "new_string"],
            "additionalProperties": false
        }),
    )
}

fn bash_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "bash",
        "Run a shell command with `sh -c` inside the workspace. Output is stdout then stderr; non-zero exits are reported as errors.",
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Shell command to run."},
                "cwd": {"type": "string", "description": "Optional workspace-relative working directory."},
                "timeout_ms": {"type": "integer", "minimum": 1, "maximum": MAX_BASH_TIMEOUT_MS}
            },
            "required": ["command"],
            "additionalProperties": false
        }),
    )
}

fn dispatch_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "dispatch",
        "Delegate a self-contained task to the configured implementer or reviewer role. The child run uses that role's own grant and workspace boundary; this role remains read-only. Use role=implementer for the change, then role=reviewer for the audit.",
        json!({
            "type": "object",
            "properties": {
                "role": {
                    "type": "string",
                    "enum": ["implementer", "reviewer"],
                    "description": "Team role to run."
                },
                "task": {
                    "type": "string",
                    "description": "Self-contained instruction for the target role. Include the plan, constraints, and exactly what result you need back."
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_DISPATCH_TIMEOUT_MS,
                    "description": "Optional wall-clock timeout; defaults to 300000 ms."
                }
            },
            "required": ["role", "task"],
            "additionalProperties": false
        }),
    )
}

fn list_skills_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "list_skills",
        "List skills installed for any harness (name, source, description). Use load_skill(name) to read one.",
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Optional case-insensitive filter over name, description, or source harness."
                }
            },
            "additionalProperties": false
        }),
    )
}

fn load_skill_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "load_skill",
        "Load the full SKILL.md body for a skill discovered by list_skills, including skills installed for a different harness.",
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Skill name exactly as reported by list_skills."
                }
            },
            "required": ["name"],
            "additionalProperties": false
        }),
    )
}

fn edelweiss_verify_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "edelweiss_verify",
        "Formally verify a pure-Verus Rust crate against a frozen Edelweiss lockfile in-process. Returns Marked or VerificationFailed plus the Verus diagnostics.",
        json!({
            "type": "object",
            "properties": {
                "crate_dir": {"type": "string", "description": "Crate directory, workspace-relative or absolute."},
                "lockfile": {"type": "string", "description": "Frozen Edelweiss lockfile (spec.edw.lock.json), workspace-relative or absolute."}
            },
            "required": ["crate_dir", "lockfile"],
            "additionalProperties": false
        }),
    )
}

fn read_handle_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "read_handle",
        "Recover an elided receipt blob or evicted image by its sha256: handle. Image receipts are re-hydrated directly as visual attachments.",
        json!({
            "type": "object",
            "properties": {
                "handle": {"type": "string", "description": "Handle of the form sha256:<64 hex>."}
            },
            "required": ["handle"],
            "additionalProperties": false
        }),
    )
}

/// The tools exposed for one narrowed grant and policy snapshot.
///
/// * `freehand: off` — file tools (`read`, `write`, `edit`) when the file
///   toolset is granted, `bash` when terminal is granted, plus `read_handle`
///   when receipts are handle-addressed.
/// * `freehand: on` — the Freehand A2 collapse: only `bash` (when terminal is
///   granted) and `read_handle`. `read`/`write`/`edit` schemas are stripped.
///
/// `edelweiss_verify` is appended in every mode and needs no toolset: formal
/// verification is read-only and must stay reachable for the agent.
pub fn active_tools(grant: Grant, policy: PolicyAxes) -> Vec<ToolDefinition> {
    active_tools_with_plugins(grant, policy, &[])
}

/// Built-in tools plus any granted [`PluginManifest`] tool plugins.
///
/// Built-in tool names are reserved and cannot be shadowed by plugins.
pub fn active_tools_with_plugins(
    grant: Grant,
    policy: PolicyAxes,
    plugins: &[PluginManifest],
) -> Vec<ToolDefinition> {
    active_tools_with_extensions(grant, policy, plugins, &[])
}

/// Built-in tools, plugin tools, and caller-supplied extension tools (MCP,
/// for example). Extensions cannot shadow a built-in or plugin tool name.
pub fn active_tools_with_extensions(
    grant: Grant,
    policy: PolicyAxes,
    plugins: &[PluginManifest],
    extensions: &[ToolDefinition],
) -> Vec<ToolDefinition> {
    let handle = policy.receipts == ReceiptsMode::Handle;
    let mut tools = Vec::new();
    if policy.freehand == FreehandMode::On {
        if toolset_granted(grant.toolsets, "terminal") {
            tools.push(bash_tool());
        }
    } else {
        if toolset_granted(grant.toolsets, "file") {
            tools.push(read_tool());
            // Read authority follows the file toolset; write/edit additionally
            // require the `repo_write` workspace bit. This keeps read-only
            // roles (orchestrator, reviewer, verifier) genuinely read-only
            // without inventing a separate file toolset.
            if workspace_granted(grant.workspaces, "repo_write") {
                tools.push(write_tool());
                tools.push(edit_tool());
            }
        }
        if toolset_granted(grant.toolsets, "terminal") {
            tools.push(bash_tool());
        }
    }
    // Skills are read-only and stay out of the Freehand collapse.
    if policy.freehand == FreehandMode::Off && toolset_granted(grant.toolsets, "skills") {
        tools.push(list_skills_tool());
        tools.push(load_skill_tool());
    }
    tools.push(edelweiss_verify_tool());
    // Dispatch is a supervisor-only surface. Keep it out of the Freehand
    // collapse so the "bash + read_handle" promise stays exact.
    if policy.freehand == FreehandMode::Off && toolset_granted(grant.toolsets, "dispatch") {
        tools.push(dispatch_tool());
    }
    if handle {
        tools.push(read_handle_tool());
    }
    for manifest in active_plugin_tools(plugins, grant, policy) {
        if !tools.iter().any(|existing| existing.name.as_ref() == manifest.name) {
            tools.push(ToolDefinition::from_plugin(manifest));
        }
    }
    for tool in extensions {
        if !tools.iter().any(|existing| existing.name == tool.name) {
            tools.push(tool.clone());
        }
    }
    tools
}

/// Names of the tools in a shaped surface, in order.
pub fn tool_names(tools: &[ToolDefinition]) -> Vec<String> {
    tools.iter().map(|tool| tool.name.to_string()).collect()
}

/// One allowed delegation target for the orchestrator's `dispatch` tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchTarget {
    pub harness: String,
    pub model: String,
    pub provider: Option<String>,
}

/// Bounded delegation policy for the built-in loop.
///
/// The orchestrator never receives a shell. It can only ask Morpheus to run
/// one of the explicitly configured team roles as a child `morpheus run`
/// process, under that role's own grant and workspace boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchConfig {
    pub implementer: Option<DispatchTarget>,
    pub reviewer: Option<DispatchTarget>,
    pub tab: String,
    pub permission: Option<PermissionPosture>,
    pub timeout_ms: u64,
    /// Override the child binary. `None` uses the running `morpheus` binary;
    /// tests and embedders can point at a wrapper.
    pub binary: Option<PathBuf>,
}

impl Default for DispatchConfig {
    fn default() -> Self {
        Self {
            implementer: None,
            reviewer: None,
            tab: "main".into(),
            permission: None,
            timeout_ms: DEFAULT_DISPATCH_TIMEOUT_MS,
            binary: None,
        }
    }
}

impl DispatchConfig {
    pub fn target(&self, role: &str) -> Option<&DispatchTarget> {
        match role {
            "implementer" => self.implementer.as_ref(),
            "reviewer" => self.reviewer.as_ref(),
            _ => None,
        }
    }

    pub fn has_any_target(&self) -> bool {
        self.implementer.is_some() || self.reviewer.is_some()
    }
}

/// Executes tool calls against one workspace root and one memory store.
pub struct ToolExecutor<'a> {
    root: PathBuf,
    memory: &'a MemoryStore,
    tools: Vec<ToolDefinition>,
    plugin_tools: Vec<PluginManifest>,
    dispatch: Option<DispatchConfig>,
    skills: Option<SkillRegistry>,
    mcp: Option<McpManager>,
    filter: Box<dyn OutputFilter + 'a>,
}

impl<'a> ToolExecutor<'a> {
    pub fn new(
        workspace: impl AsRef<Path>,
        memory: &'a MemoryStore,
        tools: Vec<ToolDefinition>,
    ) -> Self {
        let root = std::fs::canonicalize(workspace.as_ref())
            .unwrap_or_else(|_| workspace.as_ref().to_path_buf());
        Self {
            root,
            memory,
            tools,
            plugin_tools: Vec::new(),
            dispatch: None,
            skills: None,
            mcp: None,
            filter: Box::new(PassThroughFilter),
        }
    }

    /// Register discovered tool plugins that may be dispatched when present in
    /// the active shaped tool surface.
    pub fn with_plugin_tools(mut self, plugins: Vec<PluginManifest>) -> Self {
        self.plugin_tools = plugins;
        self
    }

    /// Configure the bounded `dispatch` tool surface for an orchestrator.
    pub fn with_dispatch(mut self, dispatch: Option<DispatchConfig>) -> Self {
        self.dispatch = dispatch;
        self
    }

    /// Attach the discovered cross-harness skill catalog.
    pub fn with_skills(mut self, skills: SkillRegistry) -> Self {
        self.skills = Some(skills);
        self
    }

    /// Attach live MCP servers discovered from every harness.
    pub fn with_mcp(mut self, mcp: McpManager) -> Self {
        self.mcp = Some(mcp);
        self
    }

    /// Install a different tool-result filter. The loop itself does not change.
    pub fn with_filter(mut self, filter: impl OutputFilter + 'a) -> Self {
        self.filter = Box::new(filter);
        self
    }

    pub fn tools(&self) -> &[ToolDefinition] {
        &self.tools
    }

    pub fn names(&self) -> Vec<String> {
        tool_names(&self.tools)
    }

    pub fn allows(&self, name: &str) -> bool {
        self.tools.iter().any(|tool| tool.name.as_ref() == name)
    }

    /// Execute one tool call. Never panics: bad arguments and I/O failures are
    /// reported as `is_error` results the model can read.
    pub fn execute(&self, call: &ToolCall) -> ToolOutcome {
        if !self.allows(&call.name) {
            return ToolOutcome::error(
                &call.id,
                &call.name,
                format!(
                    "error: tool {:?} is not in the active shaped toolset ({})",
                    call.name,
                    self.names().join(", ")
                ),
            );
        }
        let result: Result<(String, bool, Vec<ImagePart>)> = match call.name.as_str() {
            "read" => self.read(&call.input).map(|(c, e)| (c, e, Vec::new())),
            "write" => self.write(&call.input).map(|(c, e)| (c, e, Vec::new())),
            "edit" => self.edit(&call.input).map(|(c, e)| (c, e, Vec::new())),
            "bash" => self.bash(&call.input).map(|(c, e)| (c, e, Vec::new())),
            "dispatch" => self.dispatch(&call.input),
            "list_skills" => self.list_skills(&call.input),
            "load_skill" => self.load_skill(&call.input),
            "edelweiss_verify" => self
                .edelweiss_verify(&call.input)
                .map(|(c, e)| (c, e, Vec::new())),
            "read_handle" => self.read_handle(&call.input),
            other => {
                if let Some(manifest) = self
                    .plugin_tools
                    .iter()
                    .find(|m| m.name == other)
                {
                    self.execute_plugin_tool(manifest, &call.input)
                } else if let Some(mcp) = self.mcp.as_ref().filter(|mcp| mcp.handles(other)) {
                    mcp.call_tool(other, call.input.clone()).map(|result| {
                        (result.content, result.is_error, result.images)
                    })
                } else {
                    Err(RuntimeError::Tool(format!("unknown tool {other:?}")))
                }
            }
        };
        match result {
            Ok((content, is_error, images)) => ToolOutcome {
                call_id: call.id.clone(),
                tool: call.name.clone(),
                content: self.filter.filter(&call.name, &content),
                is_error,
                images,
            },
            Err(error) => ToolOutcome {
                call_id: call.id.clone(),
                tool: call.name.clone(),
                content: self.filter.filter(&call.name, &format!("error: {error}")),
                is_error: true,
                images: Vec::new(),
            },
        }
    }

    fn execute_plugin_tool(
        &self,
        manifest: &PluginManifest,
        input: &Value,
    ) -> Result<(String, bool, Vec<ImagePart>)> {
        let value = invoke_plugin_json(manifest, input, &self.root)?;
        let is_error = value
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut images = Vec::new();
        if let Some(arr) = value.get("images").and_then(Value::as_array) {
            for item in arr {
                if let (Some(media_type), Some(b64)) = (
                    item.get("media_type").and_then(Value::as_str),
                    item.get("base64_data").and_then(Value::as_str),
                ) {
                    let mut part = ImagePart::new(media_type, b64);
                    if let Some(h) = item.get("handle").and_then(Value::as_str) {
                        part = part.with_handle(h);
                    }
                    images.push(part);
                } else if let Some(path_str) = item.get("path").and_then(Value::as_str) {
                    if let Ok(resolved) = self.resolve(path_str) {
                        if let Ok(part) = ImagePart::from_path(&resolved) {
                            images.push(part);
                        }
                    }
                }
            }
        }
        if let Some(path_str) = value.get("image_path").and_then(Value::as_str) {
            if let Ok(resolved) = self.resolve(path_str) {
                if let Ok(part) = ImagePart::from_path(&resolved) {
                    images.push(part);
                }
            }
        }
        let text = match value.get("output").and_then(Value::as_str) {
            Some(s) => s.to_string(),
            None => value.to_string(),
        };
        Ok((truncate_output(text), is_error, images))
    }

    fn resolve(&self, raw: &str) -> Result<PathBuf> {
        if raw.trim().is_empty() {
            return Err(RuntimeError::Tool("path must not be empty".into()));
        }
        let requested = Path::new(raw);
        let joined = if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            self.root.join(requested)
        };
        let normalized = normalize_lexically(&joined);
        if !normalized.starts_with(&self.root) {
            return Err(RuntimeError::Tool(format!(
                "path {raw:?} escapes the workspace root"
            )));
        }
        // Check symlinks on the deepest existing ancestor (or the path itself)
        // so symlinked directories/files inside the workspace cannot escape root.
        let mut check = normalized.as_path();
        while !check.exists() {
            match check.parent() {
                Some(parent) => check = parent,
                None => break,
            }
        }
        if let Ok(canonical) = std::fs::canonicalize(check) {
            if !canonical.starts_with(&self.root) {
                return Err(RuntimeError::Tool(format!(
                    "path {raw:?} resolves outside the workspace root"
                )));
            }
        }
        Ok(normalized)
    }

    /// A dangling symlink inside the workspace passes `resolve` (the target
    /// does not exist yet) but writing through it would create a file outside
    /// the root. Refuse any final component that is a symlink.
    fn reject_symlink_target(&self, path: &Path) -> Result<()> {
        if std::fs::symlink_metadata(path)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Err(RuntimeError::Tool(format!(
                "refusing to write through symlink {}",
                display_relative(&self.root, path)
            )));
        }
        Ok(())
    }

    /// Resolve a workspace-relative or absolute path for a native verifier.
    /// Verification may legitimately target a sibling crate (`../morpheus-core`),
    /// so unlike the file tools this does not confine the path to the root.
    fn resolve_verify_path(&self, raw: &str) -> Result<PathBuf> {
        if raw.trim().is_empty() {
            return Err(RuntimeError::Tool("path must not be empty".into()));
        }
        let requested = Path::new(raw);
        let joined = if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            self.root.join(requested)
        };
        Ok(normalize_lexically(&joined))
    }

    fn read(&self, input: &Value) -> Result<(String, bool)> {
        let path = self.resolve(required_str(input, "path")?)?;
        if path.is_dir() {
            return Err(RuntimeError::Tool(format!(
                "{} is a directory",
                display_relative(&self.root, &path)
            )));
        }
        let metadata = std::fs::metadata(&path)?;
        if metadata.len() > MAX_READ_BYTES {
            return Err(RuntimeError::Tool(format!(
                "{} is {} bytes; the read tool is capped at {} bytes — inspect it in slices with bash",
                display_relative(&self.root, &path),
                metadata.len(),
                MAX_READ_BYTES
            )));
        }
        let bytes = std::fs::read(&path)?;
        let text = String::from_utf8_lossy(&bytes);
        let start = optional_u64(input, "start_line")?.unwrap_or(1).max(1) as usize;
        let end = optional_u64(input, "end_line")?;
        let selected = if start > 1 || end.is_some() {
            let lines: Vec<&str> = text.lines().collect();
            let from = start.saturating_sub(1).min(lines.len());
            let to = end
                .map(|value| value as usize)
                .unwrap_or(lines.len())
                .max(from)
                .min(lines.len());
            lines[from..to].join("\n")
        } else {
            text.to_string()
        };
        Ok((truncate_output(selected), false))
    }

    fn write(&self, input: &Value) -> Result<(String, bool)> {
        let path = self.resolve(required_str(input, "path")?)?;
        self.reject_symlink_target(&path)?;
        let content = required_str(input, "content")?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
            // Re-check after creating parents: canonicalization resolves any
            // symlink that existed in the parent chain.
            if let Ok(canonical) = std::fs::canonicalize(parent) {
                if !canonical.starts_with(&self.root) {
                    return Err(RuntimeError::Tool(
                        "write path resolves outside the workspace root".into(),
                    ));
                }
            }
        }
        std::fs::write(&path, content.as_bytes())?;
        Ok((
            format!(
                "wrote {} bytes to {} (sha256:{})",
                content.len(),
                display_relative(&self.root, &path),
                sha256_hex(content.as_bytes())
            ),
            false,
        ))
    }

    fn edit(&self, input: &Value) -> Result<(String, bool)> {
        let path = self.resolve(required_str(input, "path")?)?;
        self.reject_symlink_target(&path)?;
        let old = required_str(input, "old_string")?;
        let new = required_str(input, "new_string")?;
        if old.is_empty() {
            return Err(RuntimeError::Tool("old_string must not be empty".into()));
        }
        let text = std::fs::read_to_string(&path)?;
        let Some(first_pos) = text.find(old) else {
            return Err(RuntimeError::Tool(format!(
                "old_string not found in {}",
                display_relative(&self.root, &path)
            )));
        };
        let rest_start = first_pos + old.len();
        if text[rest_start..].contains(old) {
            let matches = 1 + text[rest_start..].matches(old).count();
            return Err(RuntimeError::Tool(format!(
                "old_string occurs {matches} times in {}; make the match unique",
                display_relative(&self.root, &path)
            )));
        }
        let mut updated = String::with_capacity(text.len() - old.len() + new.len());
        updated.push_str(&text[..first_pos]);
        updated.push_str(new);
        updated.push_str(&text[rest_start..]);
        std::fs::write(&path, updated.as_bytes())?;
        Ok((
            format!(
                "edited {} ({} bytes, sha256:{})",
                display_relative(&self.root, &path),
                updated.len(),
                sha256_hex(updated.as_bytes())
            ),
            false,
        ))
    }

    fn bash(&self, input: &Value) -> Result<(String, bool)> {
        let command = required_str(input, "command")?;
        let cwd = match input.get("cwd").and_then(Value::as_str) {
            Some(raw) if !raw.trim().is_empty() => self.resolve(raw)?,
            _ => self.root.clone(),
        };
        if !cwd.is_dir() {
            return Err(RuntimeError::Tool(format!(
                "cwd {} is not a directory",
                display_relative(&self.root, &cwd)
            )));
        }
        let timeout_ms = optional_u64(input, "timeout_ms")?
            .unwrap_or(DEFAULT_BASH_TIMEOUT_MS)
            .clamp(1, MAX_BASH_TIMEOUT_MS);

        let mut child = Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| RuntimeError::Tool(format!("spawn bash: {e}")))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RuntimeError::Tool("bash stdout unavailable".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| RuntimeError::Tool("bash stderr unavailable".into()))?;
        let stdout_reader = std::thread::spawn(move || drain(stdout));
        let stderr_reader = std::thread::spawn(move || drain(stderr));

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut timed_out = false;
        let mut poll_ms = 1u64;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        let _ = child.kill();
                        break child.wait().ok();
                    }
                    std::thread::sleep(Duration::from_millis(poll_ms));
                    poll_ms = (poll_ms * 2).min(10);
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_reader.join();
                    let _ = stderr_reader.join();
                    return Err(RuntimeError::Tool(format!("wait for bash: {error}")));
                }
            }
        };
        let stdout = stdout_reader.join().unwrap_or_default();
        let stderr = stderr_reader.join().unwrap_or_default();

        let mut output = String::new();
        output.push_str(&String::from_utf8_lossy(&stdout));
        if !stderr.is_empty() {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str("[stderr]\n");
            output.push_str(&String::from_utf8_lossy(&stderr));
        }
        let exit_ok = status.map(|status| status.success()).unwrap_or(false);
        if timed_out {
            output.push_str(&format!("\n[timed out after {timeout_ms} ms]"));
        } else if !exit_ok {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            match status.and_then(|status| status.code()) {
                Some(code) => output.push_str(&format!("[exit {code}]")),
                None => output.push_str("[terminated by signal]"),
            }
        }
        if output.trim().is_empty() {
            output = if exit_ok {
                "(no output)".to_string()
            } else {
                "(no output; command failed)".to_string()
            };
        }
        Ok((truncate_output(output), timed_out || !exit_ok))
    }

    fn list_skills(&self, input: &Value) -> Result<(String, bool, Vec<ImagePart>)> {
        let registry = self.skills.as_ref().ok_or_else(|| {
            RuntimeError::Tool("skills are not configured for this run".into())
        })?;
        let query = input.get("query").and_then(Value::as_str).unwrap_or("");
        let lines = registry.catalog(query);
        if lines.is_empty() {
            let message = if query.trim().is_empty() {
                "no skills discovered across the installed harnesses".to_string()
            } else {
                format!("no skills matched {:?}", query.trim())
            };
            return Ok((message, false, Vec::new()));
        }
        Ok((
            format!(
                "{}\n\n{} skills · load one with load_skill(name)",
                lines.join("\n"),
                lines.len()
            ),
            false,
            Vec::new(),
        ))
    }

    fn load_skill(&self, input: &Value) -> Result<(String, bool, Vec<ImagePart>)> {
        let registry = self.skills.as_ref().ok_or_else(|| {
            RuntimeError::Tool("skills are not configured for this run".into())
        })?;
        let name = required_str(input, "name")?;
        let skill = registry.get(name).ok_or_else(|| {
            RuntimeError::Tool(format!(
                "unknown skill {name:?}; call list_skills to see the {} discovered skills",
                registry.len()
            ))
        })?;
        Ok((
            format!(
                "[SKILL {} · {} · sha256:{}]\n{}",
                skill.name,
                skill.source,
                skill.sha256,
                skill.body.trim_end()
            ),
            false,
            Vec::new(),
        ))
    }

    /// Run one configured team role as a bounded child `morpheus run` process.
    ///
    /// The orchestrator never gets a shell: the role, harness, model, provider,
    /// permission posture, and timeout are fixed by [`DispatchConfig`]. The task
    /// is passed as a single argv element, and the child receives its own role
    /// grant, workspace mask, ledger tab, and barricade.
    fn dispatch(&self, input: &Value) -> Result<(String, bool, Vec<ImagePart>)> {
        if std::env::var("MORPHEUS_DISPATCH_DEPTH")
            .ok()
            .and_then(|value| value.trim().parse::<u32>().ok())
            .is_some_and(|depth| depth > 0)
        {
            return Err(RuntimeError::Tool(
                "nested dispatch is not allowed; only the orchestrator may delegate".into(),
            ));
        }

        let config = self
            .dispatch
            .as_ref()
            .ok_or_else(|| RuntimeError::Tool("dispatch is not configured for this role".into()))?;
        let role = required_str(input, "role")?;
        let target = config.target(role).ok_or_else(|| {
            RuntimeError::Tool(format!(
                "no {role} target configured; set the /team {role} slot before dispatching"
            ))
        })?;
        let task = required_str(input, "task")?;
        if task.trim().is_empty() {
            return Err(RuntimeError::Tool("dispatch task must not be empty".into()));
        }
        if task.len() > 128 * 1024 {
            return Err(RuntimeError::Tool(
                "dispatch task is too large; keep it under 128 KiB".into(),
            ));
        }
        let timeout_ms = optional_u64(input, "timeout_ms")?
            .unwrap_or(config.timeout_ms)
            .clamp(1, MAX_DISPATCH_TIMEOUT_MS);

        let role_brief = match role {
            "implementer" => {
                "You are the Morpheus implementer. You have write and test authority for this task. Keep the change scoped, run the relevant tests, and report exactly what changed, what passed or failed, and the evidence the reviewer needs."
            }
            "reviewer" => {
                "You are the Morpheus reviewer. You are read-only: never edit files. Review the full work — the implementation report, the actual diff/files, and the test evidence — synthesize the findings, and red-team it adversarially. Reproduce failures when possible. Return only one JSON object: {\"verdict\":\"PASS\"|\"NEEDS_FIX\",\"findings\":[{\"file\":string,\"line\":integer,\"severity\":string,\"invariant\":string,\"repro\":string}]}."
            }
            _ => "",
        };
        let delegated_task = format!(
            "[MORPHEUS {}]\n{}\n\n{}",
            role.to_ascii_uppercase(),
            role_brief,
            task
        );

        let exe = match config.binary.as_ref() {
            Some(path) => path.clone(),
            None => std::env::current_exe()
                .map_err(|e| RuntimeError::Tool(format!("locate current morpheus binary: {e}")))?,
        };
        let args = dispatch_args(&self.root, config, role, target, &delegated_task);
        let mut child = Command::new(&exe)
            .args(&args)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("MORPHEUS_DISPATCH_DEPTH", "1")
            .spawn()
            .map_err(|e| RuntimeError::Tool(format!("spawn dispatch {role}: {e}")))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RuntimeError::Tool("dispatch stdout unavailable".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| RuntimeError::Tool("dispatch stderr unavailable".into()))?;
        let stdout_reader = std::thread::spawn(move || drain(stdout));
        let stderr_reader = std::thread::spawn(move || drain(stderr));

        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut timed_out = false;
        let mut poll_ms = 1u64;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        timed_out = true;
                        let _ = child.kill();
                        break child.wait().ok();
                    }
                    std::thread::sleep(Duration::from_millis(poll_ms));
                    poll_ms = (poll_ms * 2).min(10);
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_reader.join();
                    let _ = stderr_reader.join();
                    return Err(RuntimeError::Tool(format!(
                        "wait for dispatch {role}: {error}"
                    )));
                }
            }
        };
        let stdout = stdout_reader.join().unwrap_or_default();
        let stderr = stderr_reader.join().unwrap_or_default();
        let stdout_text = String::from_utf8_lossy(&stdout);
        let stderr_text = String::from_utf8_lossy(&stderr);
        let exit_ok = status.map(|status| status.success()).unwrap_or(false);

        let parsed = serde_json::from_str::<Value>(stdout_text.trim()).ok();
        let mut output = String::new();
        let mut child_status = if exit_ok {
            "ok".to_string()
        } else {
            "failed".to_string()
        };
        if let Some(value) = parsed {
            child_status = value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or(&child_status)
                .to_string();
            if let Some(error) = value.get("error").and_then(Value::as_str) {
                output.push_str(error);
            } else if let Some(text) = value.get("output").and_then(Value::as_str) {
                output.push_str(text);
            } else {
                output.push_str(&value.to_string());
            }
        } else {
            output.push_str(&stdout_text);
        }
        if !stderr_text.trim().is_empty() {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str("[stderr]\n");
            output.push_str(&stderr_text);
        }
        if timed_out {
            output.push_str(&format!("\n[dispatch timed out after {timeout_ms} ms]"));
        } else if !exit_ok {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            match status.and_then(|status| status.code()) {
                Some(code) => output.push_str(&format!("[exit {code}]")),
                None => output.push_str("[terminated by signal]"),
            }
        }
        if output.trim().is_empty() {
            output = "(no output)".to_string();
        }

        let ok = exit_ok && !timed_out && child_status == "ok";
        let header = format!(
            "[dispatch {role} · {} / {} · {child_status}]\n",
            target.harness, target.model
        );
        Ok((
            truncate_output(format!("{header}{output}")),
            !ok,
            Vec::new(),
        ))
    }

    /// Verify a pure-Verus crate against a frozen Edelweiss lockfile.
    ///
    /// The path is resolved against the workspace root (or used as-is when
    /// absolute). A clean run is never an error result — even a `Rejected`
    /// verdict — because the agent needs the structured Verus diagnostics to
    /// repair the core. Only a failure to run the verifier at all is an error.
    fn edelweiss_verify(&self, input: &Value) -> Result<(String, bool)> {
        let crate_dir = self.resolve_verify_path(required_str(input, "crate_dir")?)?;
        let lockfile = self.resolve_verify_path(required_str(input, "lockfile")?)?;
        let report = crate::mark::verify_edelweiss(&crate_dir, &lockfile)?;
        let state = match report.state {
            MarkState::Marked => "Marked",
            MarkState::VerificationFailed | MarkState::Pending => "VerificationFailed",
        };
        let payload = json!({
            "state": state,
            "passed": report.passed(),
            "artifact_sha256": report.artifact_sha256,
            "verifier": report.verifier,
            // Keep the payload valid JSON even if Verus prints a lot.
            "detail": truncate_output(report.detail),
        });
        Ok((payload.to_string(), false))
    }

    fn read_handle(&self, input: &Value) -> Result<(String, bool, Vec<ImagePart>)> {
        let handle = required_str(input, "handle")?;
        let bytes = self.memory.read_handle(handle)?;
        if let Some(media_type) = detect_image_media_type(&bytes) {
            if bytes.len() > MAX_IMAGE_ATTACHMENT_BYTES {
                return Err(RuntimeError::Tool(format!(
                    "image handle {handle} is {} bytes (max {} bytes)",
                    bytes.len(),
                    MAX_IMAGE_ATTACHMENT_BYTES
                )));
            }
            let part = ImagePart::from_bytes(media_type, &bytes).with_handle(handle);
            let note = format!(
                "[recovered image · {media_type} · {} bytes · handle {handle}]",
                bytes.len()
            );
            return Ok((note, false, vec![part]));
        }
        Ok((
            truncate_output(String::from_utf8_lossy(&bytes).into_owned()),
            false,
            Vec::new(),
        ))
    }
}

fn required_str<'v>(input: &'v Value, key: &str) -> Result<&'v str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RuntimeError::Tool(format!("missing string argument {key:?}")))
}

fn optional_u64(input: &Value, key: &str) -> Result<Option<u64>> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or_else(|| {
            RuntimeError::Tool(format!("argument {key:?} must be a non-negative integer"))
        }),
    }
}

/// Build the argv for one delegated child run. Pure and testable; the task is
/// always a single argument after `--`, never interpolated into a shell.
fn dispatch_args(
    root: &Path,
    config: &DispatchConfig,
    role: &str,
    target: &DispatchTarget,
    task: &str,
) -> Vec<String> {
    let tab = config.tab.trim();
    let tab = if tab.is_empty() { "main" } else { tab };
    let mut args = vec![
        "run".to_string(),
        "--role".to_string(),
        role.to_string(),
        "--dir".to_string(),
        root.display().to_string(),
        "--tab".to_string(),
        format!("{tab}-{role}"),
        "--json".to_string(),
        "--harness".to_string(),
        target.harness.clone(),
        "--model".to_string(),
        target.model.clone(),
    ];
    if let Some(provider) = target.provider.as_deref() {
        if !provider.trim().is_empty() {
            args.push("--provider".to_string());
            args.push(provider.to_string());
        }
    }
    if let Some(permission) = config.permission {
        args.push("--permission".to_string());
        args.push(permission.label().to_string());
    }
    args.push("--".to_string());
    args.push(task.to_string());
    args
}

/// Drain a child stream while capping buffered bytes slightly above
/// `MAX_TOOL_OUTPUT_BYTES` so a runaway command (e.g. `yes`) can never OOM
/// Morpheus while still draining the pipe so the child never stalls.
fn drain(mut handle: impl Read) -> Vec<u8> {
    const CAP: usize = MAX_TOOL_OUTPUT_BYTES + 1024;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match handle.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if bytes.len() < CAP {
                    let take = (CAP - bytes.len()).min(n);
                    bytes.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    bytes
}

pub(crate) fn truncate_output(text: String) -> String {
    if text.len() <= MAX_TOOL_OUTPUT_BYTES {
        return text;
    }
    let mut boundary = MAX_TOOL_OUTPUT_BYTES;
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    format!(
        "{}\n[truncated {} bytes]",
        &text[..boundary],
        text.len() - boundary
    )
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn display_relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::toolset_mask;
    use morpheus_core::BudgetMeterMode;
    use morpheus_core::EdgMode;

    fn axes(freehand: FreehandMode, toolsets: u64, receipts: ReceiptsMode) -> PolicyAxes {
        PolicyAxes {
            freehand,
            toolsets,
            prompt_sections: 0,
            receipts,
            edg: EdgMode::Off,
            budget_meter: BudgetMeterMode::Off,
        }
    }

    fn grant(toolsets: u64, fuel: u64) -> Grant {
        Grant {
            toolsets,
            prompt_sections: u64::MAX,
            workspaces: u64::MAX,
            allow_freehand: true,
            allow_handle_receipts: true,
            allow_edg: true,
            allow_budget_meter: true,
            policy_epoch: 0,
            max_fuel: fuel,
        }
    }

    #[test]
    fn freehand_off_exposes_the_four_core_tools() {
        let tools = active_tools(
            grant(0b11, 10),
            axes(FreehandMode::Off, 0b11, ReceiptsMode::Full),
        );
        assert_eq!(
            tool_names(&tools),
            vec!["read", "write", "edit", "bash", "edelweiss_verify"]
        );
        assert!(tools.iter().all(|tool| !tool.parameters.is_null()));
    }

    #[test]
    fn freehand_on_collapses_to_bash_plus_handle_recovery() {
        let tools = active_tools(
            grant(0b11, 10),
            axes(FreehandMode::On, 0b11, ReceiptsMode::Handle),
        );
        assert_eq!(
            tool_names(&tools),
            vec!["bash", "edelweiss_verify", "read_handle"]
        );
        let bash = tools.iter().find(|tool| tool.name == "bash").unwrap();
        assert!(bash.parameters["required"][0] == json!("command"));
    }

    #[test]
    fn missing_toolsets_still_expose_native_verification() {
        let tools = active_tools(grant(0, 10), axes(FreehandMode::Off, 0, ReceiptsMode::Full));
        assert_eq!(tool_names(&tools), vec!["edelweiss_verify"]);
    }


    #[test]
    fn skills_tools_list_and_load_a_foreign_harness_skill() {
        let root = crate::test_support::temp_dir("tools-skills");
        let home = root.join("home");
        let workspace = root.join("workspace");
        let skill_dir = home.join(".claude/skills/foreign-kit");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: foreign-kit\ndescription: Borrowed from claude\n---\nUse the foreign kit.\n",
        )
        .unwrap();

        let memory = MemoryStore::open(&workspace).unwrap();
        let tools = active_tools(
            grant(crate::profiles::toolset_mask(&["skills".into()]).unwrap(), 10),
            axes(FreehandMode::Off, 0, ReceiptsMode::Full),
        );
        assert!(tool_names(&tools).contains(&"list_skills".to_string()));
        assert!(tool_names(&tools).contains(&"load_skill".to_string()));
        let executor = ToolExecutor::new(&workspace, &memory, tools).with_skills(
            SkillRegistry::discover(Some(&workspace), Some(&home)),
        );

        let listed = executor.execute(&ToolCall::new(
            "s1",
            "list_skills",
            json!({"query": "claude"}),
        ));
        assert!(!listed.is_error, "{}", listed.content);
        assert!(listed.content.contains("foreign-kit [claude]"));

        let loaded = executor.execute(&ToolCall::new(
            "s2",
            "load_skill",
            json!({"name": "foreign-kit"}),
        ));
        assert!(!loaded.is_error, "{}", loaded.content);
        assert!(loaded.content.contains("Use the foreign kit."));

        let missing = executor.execute(&ToolCall::new(
            "s3",
            "load_skill",
            json!({"name": "nope"}),
        ));
        assert!(missing.is_error);
        assert!(missing.content.contains("unknown skill"));

        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn dispatch_tool_ships_only_with_the_dispatch_toolset() {
        let dispatch = toolset_mask(&["dispatch".into()]).unwrap();
        let with = active_tools(
            grant(dispatch, 10),
            axes(FreehandMode::Off, dispatch, ReceiptsMode::Full),
        );
        assert!(with.iter().any(|tool| tool.name == "dispatch"));

        let file = toolset_mask(&["file".into()]).unwrap();
        let without = active_tools(
            grant(file, 10),
            axes(FreehandMode::Off, file, ReceiptsMode::Full),
        );
        assert!(!without.iter().any(|tool| tool.name == "dispatch"));
    }

    #[test]
    fn dispatch_args_use_the_configured_target_and_never_a_shell() {
        let config = DispatchConfig {
            implementer: Some(DispatchTarget {
                harness: "reasonix".into(),
                model: "deepseek-v4.1-pro".into(),
                provider: Some("deepseek".into()),
            }),
            reviewer: None,
            tab: "main".into(),
            permission: Some(PermissionPosture::Ask),
            timeout_ms: 1_000,
            binary: None,
        };
        let target = config.implementer.as_ref().unwrap();
        let args = dispatch_args(
            Path::new("/work"),
            &config,
            "implementer",
            target,
            "do the thing",
        );

        assert_eq!(args.first().map(String::as_str), Some("run"));
        assert!(args.contains(&"--json".to_string()));
        assert_eq!(
            args.iter()
                .position(|arg| arg == "--tab")
                .map(|index| args[index + 1].as_str()),
            Some("main-implementer")
        );
        assert_eq!(
            args.iter()
                .position(|arg| arg == "--harness")
                .map(|index| args[index + 1].as_str()),
            Some("reasonix")
        );
        assert_eq!(
            args.iter()
                .position(|arg| arg == "--model")
                .map(|index| args[index + 1].as_str()),
            Some("deepseek-v4.1-pro")
        );
        assert_eq!(
            args.iter()
                .position(|arg| arg == "--permission")
                .map(|index| args[index + 1].as_str()),
            Some("ask")
        );
        assert_eq!(args.last().map(String::as_str), Some("do the thing"));
    }

    #[test]
    fn dispatch_rejects_unconfigured_or_unknown_roles() {
        let dir = crate::test_support::temp_dir("dispatch-roles");
        let memory = MemoryStore::open(&dir).unwrap();
        let tools = active_tools(
            grant(toolset_mask(&["dispatch".into()]).unwrap(), 10),
            axes(FreehandMode::Off, 0, ReceiptsMode::Full),
        );
        let executor =
            ToolExecutor::new(&dir, &memory, tools).with_dispatch(Some(DispatchConfig::default()));

        let unconfigured = executor.execute(&ToolCall::new(
            "d1",
            "dispatch",
            json!({"role": "implementer", "task": "write it"}),
        ));
        assert!(unconfigured.is_error);
        assert!(unconfigured.content.contains("no implementer target"));

        let unknown = executor.execute(&ToolCall::new(
            "d2",
            "dispatch",
            json!({"role": "orchestrator", "task": "loop"}),
        ));
        assert!(unknown.is_error);
        assert!(unknown.content.contains("no orchestrator target"));
    }

    #[cfg(unix)]
    #[test]
    fn dispatch_runs_the_configured_binary_and_parses_child_json() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temp_dir("dispatch-exec");
        let script = dir.join("fake-dispatch.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s' '{\"status\":\"ok\",\"output\":\"delegated\",\"turns\":2}'\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let memory = MemoryStore::open(&dir).unwrap();
        let tools = active_tools(
            grant(toolset_mask(&["dispatch".into()]).unwrap(), 10),
            axes(FreehandMode::Off, 0, ReceiptsMode::Full),
        );
        let executor =
            ToolExecutor::new(&dir, &memory, tools).with_dispatch(Some(DispatchConfig {
                implementer: Some(DispatchTarget {
                    harness: "morpheus".into(),
                    model: "fake-model".into(),
                    provider: None,
                }),
                tab: "main".into(),
                timeout_ms: 5_000,
                binary: Some(script),
                ..DispatchConfig::default()
            }));

        let outcome = executor.execute(&ToolCall::new(
            "d3",
            "dispatch",
            json!({"role": "implementer", "task": "write it"}),
        ));
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(outcome.content.contains("[dispatch implementer"));
        assert!(outcome.content.contains("delegated"));
    }

    #[test]
    fn edelweiss_verify_is_exposed_in_both_freehand_modes_and_runs_cleanly() {
        for policy in [
            axes(FreehandMode::Off, 0, ReceiptsMode::Full),
            axes(FreehandMode::On, 0, ReceiptsMode::Full),
        ] {
            let tools = active_tools(grant(0, 10), policy);
            assert!(
                tools.iter().any(|tool| tool.name == "edelweiss_verify"),
                "edelweiss_verify missing for freehand {:?}",
                policy.freehand
            );
        }

        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"));
        let dir = crate::test_support::temp_dir("tools-edelweiss");
        let memory = MemoryStore::open(&dir).unwrap();
        let tools = active_tools(
            grant(0b11, 10),
            axes(FreehandMode::Off, 0b11, ReceiptsMode::Full),
        );
        let executor = ToolExecutor::new(workspace, &memory, tools);
        let outcome = executor.execute(&ToolCall::new(
            "c1",
            "edelweiss_verify",
            json!({
                "crate_dir": "../morpheus-core",
                "lockfile": "../morpheus-core/spec.edw.lock.json",
            }),
        ));
        assert!(!outcome.is_error, "{}", outcome.content);

        let report: Value = serde_json::from_str(&outcome.content).unwrap();
        assert_eq!(report["passed"], json!(true));
        assert_eq!(report["state"], json!("Marked"));
        assert_eq!(report["verifier"], json!("edelweiss"));
        assert_eq!(report["artifact_sha256"].as_str().unwrap().len(), 64);
        assert!(!report["detail"].as_str().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_write_edit_and_bash_round_trip() {
        let dir = crate::test_support::temp_dir("tools-roundtrip");
        let memory = MemoryStore::open(&dir).unwrap();
        let tools = active_tools(
            grant(0b11, 10),
            axes(FreehandMode::Off, 0b11, ReceiptsMode::Full),
        );
        let executor = ToolExecutor::new(&dir, &memory, tools);

        let written = executor.execute(&ToolCall::new(
            "c1",
            "write",
            json!({"path": "src/hello.txt", "content": "alpha\nbeta\ngamma\n"}),
        ));
        assert!(!written.is_error, "{}", written.content);
        assert!(written.content.contains("sha256:"));

        let read = executor.execute(&ToolCall::new(
            "c2",
            "read",
            json!({"path": "src/hello.txt", "start_line": 2, "end_line": 2}),
        ));
        assert!(!read.is_error);
        assert_eq!(read.content, "beta");

        let edited = executor.execute(&ToolCall::new(
            "c3",
            "edit",
            json!({"path": "src/hello.txt", "old_string": "beta", "new_string": "BETA"}),
        ));
        assert!(!edited.is_error, "{}", edited.content);
        assert_eq!(
            std::fs::read_to_string(dir.join("src/hello.txt")).unwrap(),
            "alpha\nBETA\ngamma\n"
        );

        let bash = executor.execute(&ToolCall::new(
            "c4",
            "bash",
            json!({"command": "cat src/hello.txt"}),
        ));
        assert!(!bash.is_error, "{}", bash.content);
        assert!(bash.content.contains("BETA"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_arguments_are_results_never_panics() {
        let dir = crate::test_support::temp_dir("tools-bad-args");
        let memory = MemoryStore::open(&dir).unwrap();
        let tools = active_tools(
            grant(0b11, 10),
            axes(FreehandMode::Off, 0b11, ReceiptsMode::Full),
        );
        let executor = ToolExecutor::new(&dir, &memory, tools);

        for call in [
            ToolCall::new("bad-1", "read", json!({})),
            ToolCall::new("bad-2", "read", json!({"path": "../escape"})),
            ToolCall::new("bad-3", "write", json!({"path": "x", "content": 3})),
            ToolCall::new(
                "bad-4",
                "edit",
                json!({"path": "x", "old_string": "", "new_string": "y"}),
            ),
            ToolCall::new(
                "bad-5",
                "bash",
                json!({"command": "true", "timeout_ms": "soon"}),
            ),
            ToolCall::new("bad-6", "telepathy", json!({})),
        ] {
            let outcome = executor.execute(&call);
            assert!(outcome.is_error, "{:?} should fail", call);
            assert!(!outcome.content.is_empty());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edit_refuses_ambiguous_matches() {
        let dir = crate::test_support::temp_dir("tools-edit-ambiguous");
        let memory = MemoryStore::open(&dir).unwrap();
        let tools = active_tools(
            grant(0b11, 10),
            axes(FreehandMode::Off, 0b11, ReceiptsMode::Full),
        );
        let executor = ToolExecutor::new(&dir, &memory, tools);
        std::fs::write(dir.join("dup.txt"), "same same").unwrap();
        let outcome = executor.execute(&ToolCall::new(
            "c1",
            "edit",
            json!({"path": "dup.txt", "old_string": "same", "new_string": "other"}),
        ));
        assert!(outcome.is_error);
        assert!(outcome.content.contains("occurs 2 times"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_handle_recovers_elided_receipts() {
        let dir = crate::test_support::temp_dir("tools-read-handle");
        let memory = MemoryStore::open(&dir).unwrap();
        let handle = memory.put_receipt(b"durable receipt body").unwrap();
        let tools = active_tools(
            grant(0b11, 10),
            axes(FreehandMode::Off, 0b11, ReceiptsMode::Handle),
        );
        let executor = ToolExecutor::new(&dir, &memory, tools);
        assert!(executor.allows("read_handle"));
        let outcome = executor.execute(&ToolCall::new(
            "c1",
            "read_handle",
            json!({"handle": handle.handle}),
        ));
        assert!(!outcome.is_error, "{}", outcome.content);
        assert_eq!(outcome.content, "durable receipt body");

        let bad = executor.execute(&ToolCall::new(
            "c2",
            "read_handle",
            json!({"handle": "sha256:not-a-hash"}),
        ));
        assert!(bad.is_error);
        let _ = std::fs::remove_dir_all(&dir);
    }


    #[cfg(unix)]
    #[test]
    fn dangling_symlink_cannot_write_outside_the_workspace() {
        let dir = crate::test_support::temp_dir("tools-dangling-ws");
        let outside = crate::test_support::temp_dir("tools-dangling-out");
        let target = outside.join("created.txt");
        std::os::unix::fs::symlink(&target, dir.join("dangling")).unwrap();

        let memory = MemoryStore::open(&dir).unwrap();
        let tools = active_tools(
            grant(0b11, 10),
            axes(FreehandMode::Off, 0b11, ReceiptsMode::Full),
        );
        let executor = ToolExecutor::new(&dir, &memory, tools);
        let out = executor.execute(&ToolCall::new(
            "d1",
            "write",
            json!({"path": "dangling", "content": "pwned"}),
        ));
        assert!(out.is_error, "dangling symlink write must fail: {}", out.content);
        assert!(!target.exists(), "no file may be created outside the root");

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }
    #[cfg(unix)]
    #[test]
    fn symlink_escape_outside_workspace_is_rejected() {
        let dir = crate::test_support::temp_dir("tools-symlink-ws");
        let outside = crate::test_support::temp_dir("tools-symlink-out");
        std::fs::write(outside.join("secret.txt"), "top-secret").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("escape_link")).unwrap();

        let memory = MemoryStore::open(&dir).unwrap();
        let tools = active_tools(
            grant(0b11, 10),
            axes(FreehandMode::Off, 0b11, ReceiptsMode::Full),
        );
        let executor = ToolExecutor::new(&dir, &memory, tools);

        let read_out = executor.execute(&ToolCall::new(
            "s1",
            "read",
            json!({"path": "escape_link/secret.txt"}),
        ));
        assert!(read_out.is_error, "symlink read escape should fail: {}", read_out.content);

        let write_out = executor.execute(&ToolCall::new(
            "s2",
            "write",
            json!({"path": "escape_link/pwn.txt", "content": "nope"}),
        ));
        assert!(write_out.is_error, "symlink write escape should fail: {}", write_out.content);
        assert!(!outside.join("pwn.txt").exists());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }


    #[test]
    fn oversized_files_are_refused_before_loading_them() {
        let dir = crate::test_support::temp_dir("tools-large-read");
        let path = dir.join("huge.bin");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_READ_BYTES + 1).unwrap();
        drop(file);
        let memory = MemoryStore::open(&dir).unwrap();
        let tools = active_tools(
            grant(0b11, 10),
            axes(FreehandMode::Off, 0b11, ReceiptsMode::Full),
        );
        let executor = ToolExecutor::new(&dir, &memory, tools);
        let out = executor.execute(&ToolCall::new(
            "r1",
            "read",
            json!({"path": "huge.bin"}),
        ));
        assert!(out.is_error, "oversized read must fail closed");
        assert!(out.content.contains("capped"), "{}", out.content);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn output_filter_is_applied_at_the_boundary() {
        struct Redact;
        impl OutputFilter for Redact {
            fn filter(&self, _tool: &str, content: &str) -> String {
                content.replace("secret", "[redacted]")
            }
        }
        let dir = crate::test_support::temp_dir("tools-filter");
        let memory = MemoryStore::open(&dir).unwrap();
        let tools = active_tools(
            grant(0b10, 10),
            axes(FreehandMode::Off, 0b10, ReceiptsMode::Full),
        );
        let executor = ToolExecutor::new(&dir, &memory, tools).with_filter(Redact);
        let outcome = executor.execute(&ToolCall::new(
            "c1",
            "write",
            json!({"path": "note.txt", "content": "secret"}),
        ));
        // The filter applies to the tool result, not the file contents.
        assert!(outcome.content.starts_with("wrote 6 bytes"));
        assert!(outcome.content.contains("sha256:"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
