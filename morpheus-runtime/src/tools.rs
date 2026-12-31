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
use crate::hooks::{HookEvent, HookRegistry, PostToolUseInput, PreToolDecision, PreToolUseInput};
use crate::mcp::McpManager;
use crate::memory::MemoryStore;
use crate::plugins::{active_plugin_tools, invoke_plugin_json, PluginManifest};
use crate::profiles::{TOOLSETS, WORKSPACES};
use crate::providers::{detect_image_media_type, ImagePart, MAX_IMAGE_ATTACHMENT_BYTES};
use crate::sandbox::{wrap_bash_command, SandboxMode, SandboxPolicy};
use crate::sessions::{inherited_session_root, SessionLineageRecord};
use crate::skills::SkillRegistry;
use morpheus_core::{FreehandMode, Grant, MarkState, PolicyAxes, ReceiptsMode};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Read;
use std::net::{IpAddr, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Default silence threshold (30 s) before emitting a quiet-child `Waiting`
/// heartbeat while the delegated process is still alive.
pub const DEFAULT_QUIET_WATCHDOG_MS: u64 = 30_000;
/// Minimum allowed `MORPHEUS_QUIET_WATCHDOG_MS` override (clamped to prevent
/// log floods while keeping tests fast and deterministic).
pub const MIN_QUIET_WATCHDOG_MS: u64 = 50;

fn quiet_watchdog_threshold_from(raw: Option<&str>) -> Duration {
    let ms = raw
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|val| val.max(MIN_QUIET_WATCHDOG_MS))
        .unwrap_or(DEFAULT_QUIET_WATCHDOG_MS);
    Duration::from_millis(ms)
}

/// Silence threshold for the dispatch quiet-child watchdog.
///
/// Defaults to 30 seconds; overridable via `MORPHEUS_QUIET_WATCHDOG_MS`
/// (clamped `>= 50` ms).
pub fn quiet_watchdog_threshold() -> Duration {
    quiet_watchdog_threshold_from(std::env::var("MORPHEUS_QUIET_WATCHDOG_MS").ok().as_deref())
}

fn format_quiet_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs == 0 {
        format!("{}ms", duration.as_millis())
    } else if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{}s", secs / 60, secs % 60)
    }
}

/// A `bash` call with no explicit timeout uses this value.
pub const DEFAULT_BASH_TIMEOUT_MS: u64 = 30_000;
/// Hard cap on an explicit `bash` timeout.
pub const MAX_BASH_TIMEOUT_MS: u64 = 600_000;
/// A `dispatch` call with no explicit timeout runs until it finishes.
/// Long-running agent work is not a forced-break problem; an operator can
/// still cancel the turn, and an explicit `timeout_ms` remains available as a
/// safety cap.
pub const DEFAULT_DISPATCH_TIMEOUT_MS: u64 = 0;
/// Hard cap on an explicit `dispatch` timeout (24 h).
pub const MAX_DISPATCH_TIMEOUT_MS: u64 = 86_400_000;
/// Cap on a single tool result kept in the conversation. Larger results are
/// either elided to a handle by the loop or truncated here.
pub const MAX_TOOL_OUTPUT_BYTES: usize = 256 * 1024;
/// Hard cap on a single file `read`; larger files must be inspected in slices
/// (for example with `bash`), so a multi-GB artifact cannot exhaust RAM.
pub const MAX_READ_BYTES: u64 = 32 * 1024 * 1024;
/// A `webfetch` call with no explicit timeout uses this value.
pub const DEFAULT_WEBFETCH_TIMEOUT_MS: u64 = 10_000;
/// Hard cap on an explicit `webfetch` timeout.
pub const MAX_WEBFETCH_TIMEOUT_MS: u64 = 30_000;
/// Maximum number of 3xx redirects a single `webfetch` follows. Every hop is
/// revalidated, so this also bounds the SSRF surface.
pub const MAX_WEBFETCH_REDIRECTS: usize = 3;
/// Cap on a fetched body. Matches the normal tool-result cap so a large page
/// can never bloat the conversation.
pub const MAX_WEBFETCH_BYTES: usize = MAX_TOOL_OUTPUT_BYTES;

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
    pub fn builtin(name: &'static str, description: &'static str, parameters: Value) -> Self {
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
                .as_ref()
                .map(crate::mcp::sanitize_mcp_input_schema)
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
                "parameters": crate::mcp::sanitize_mcp_input_schema(&self.parameters),
            }
        })
    }

    /// Anthropic Messages `tools` entry.
    pub fn to_anthropic(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "input_schema": crate::mcp::sanitize_mcp_input_schema(&self.parameters),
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

    pub(crate) fn error(call_id: &str, tool: &str, message: impl Into<String>) -> Self {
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

/// Narrow a grant to the built-in loop's enforced read-only surface.
///
/// `terminal`, `dispatch`, and `mcp` are removed (they can mutate or spawn a
/// writer), and every workspace except `repo_read` is cleared. `file` stays so
/// `read`/`search` work; `write`/`edit` are already gated on `repo_write`,
/// which is now absent. This is the mask the child actually runs under, not a
/// prompt hint.
pub fn read_only_grant(mut grant: Grant) -> Grant {
    for name in ["terminal", "dispatch", "mcp"] {
        if let Some(index) = TOOLSETS.iter().position(|candidate| *candidate == name) {
            grant.toolsets &= !(1u64 << index);
        }
    }
    for name in ["repo_write", "tests", "docs", "artifacts", "remote"] {
        if let Some(index) = WORKSPACES.iter().position(|candidate| *candidate == name) {
            grant.workspaces &= !(1u64 << index);
        }
    }
    grant
}

/// One selectable option in an [`AskUserQuestion`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskUserOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub recommended: bool,
}

/// One structured question presented to the operator via `ask_user`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskUserQuestion {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub question: String,
    pub options: Vec<AskUserOption>,
    #[serde(default)]
    pub multi_select: bool,
}

/// Structured prompt payload handed to an [`AskUserHandler`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskUserRequest {
    pub questions: Vec<AskUserQuestion>,
}

/// Structured response returned from an [`AskUserHandler`] (or headless fallback).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskUserAnswer {
    pub answers: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub headless_fallback: bool,
}

/// Interactive handler invoked by the `ask_user` tool (for example, a TUI card).
pub type AskUserHandler = Arc<dyn Fn(AskUserRequest) -> AskUserAnswer + Send + Sync>;

/// Concise strict JSON schema for the opt-in `ask_user` tool.
pub fn ask_user_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "ask_user",
        "Ask the operator 1-4 structured multiple-choice questions when an ambiguous decision needs human input. Each question has 2-6 options (mark one recommended=true when applicable); the user can also enter a custom answer.",
        json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 4,
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": {"type": "string", "description": "Short unique key for this question (defaults to q1..q4)."},
                            "header": {"type": "string", "description": "Short 1-3 word tab badge."},
                            "question": {"type": "string", "description": "Clear question text."},
                            "multi_select": {"type": "boolean", "description": "Allow selecting multiple options (default false)."},
                            "options": {
                                "type": "array",
                                "minItems": 2,
                                "maxItems": 6,
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "label": {"type": "string"},
                                        "description": {"type": "string"},
                                        "recommended": {"type": "boolean"}
                                    },
                                    "required": ["label"],
                                    "additionalProperties": false
                                }
                            }
                        },
                        "required": ["question", "options"],
                        "additionalProperties": false
                    }
                }
            },
            "required": ["questions"],
            "additionalProperties": false
        }),
    )
}

const MAX_ASK_LABEL_CHARS: usize = 256;
const MAX_ASK_QUESTION_CHARS: usize = 1024;
const MAX_ASK_ANSWER_CHARS: usize = 1024;

fn sanitize_ask_user_text(raw: &str, max_chars: usize) -> String {
    crate::advisor::sanitize_single_line(raw, max_chars)
}

fn sanitize_ask_user_answer(mut answer: AskUserAnswer) -> AskUserAnswer {
    let mut cleaned = HashMap::with_capacity(answer.answers.len());
    for (k, vals) in answer.answers {
        let clean_key = sanitize_ask_user_text(&k, MAX_ASK_LABEL_CHARS);
        if clean_key.is_empty() {
            continue;
        }
        let clean_vals: Vec<String> = vals
            .into_iter()
            .map(|v| sanitize_ask_user_text(&v, MAX_ASK_ANSWER_CHARS))
            .collect();
        cleaned.insert(clean_key, clean_vals);
    }
    answer.answers = cleaned;
    answer
}

fn parse_ask_user_request(input: &Value) -> Result<AskUserRequest> {
    let Some(obj) = input.as_object() else {
        return Err(RuntimeError::Tool(
            "ask_user input must be a JSON object".into(),
        ));
    };
    let Some(raw_questions) = obj.get("questions").and_then(Value::as_array) else {
        return Err(RuntimeError::Tool(
            "ask_user requires a `questions` array (1..=4 items)".into(),
        ));
    };
    if raw_questions.is_empty() || raw_questions.len() > 4 {
        return Err(RuntimeError::Tool(format!(
            "ask_user `questions` must contain 1..=4 items, got {}",
            raw_questions.len()
        )));
    }
    let mut questions = Vec::with_capacity(raw_questions.len());
    let mut used_ids: Vec<String> = Vec::with_capacity(raw_questions.len());
    for (idx, item) in raw_questions.iter().enumerate() {
        let Some(qobj) = item.as_object() else {
            return Err(RuntimeError::Tool(format!(
                "ask_user questions[{idx}] must be an object"
            )));
        };
        let raw_question = qobj
            .get("question")
            .and_then(Value::as_str)
            .map(|s| sanitize_ask_user_text(s, MAX_ASK_QUESTION_CHARS))
            .unwrap_or_default();
        if raw_question.is_empty() {
            return Err(RuntimeError::Tool(format!(
                "ask_user questions[{idx}].question must be a non-empty string"
            )));
        }
        let base_id = qobj
            .get("id")
            .and_then(Value::as_str)
            .map(|s| sanitize_ask_user_text(s, MAX_ASK_LABEL_CHARS))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("q{}", idx + 1));
        let mut id = base_id.clone();
        if used_ids.contains(&id) {
            let mut suffix = idx + 1;
            loop {
                let candidate = format!("{base_id}_{suffix}");
                if !used_ids.contains(&candidate) {
                    id = candidate;
                    break;
                }
                suffix = suffix.saturating_add(1);
            }
        }
        used_ids.push(id.clone());
        let header = qobj
            .get("header")
            .and_then(Value::as_str)
            .map(|s| sanitize_ask_user_text(s, MAX_ASK_LABEL_CHARS))
            .filter(|s| !s.is_empty());
        let multi_select = qobj
            .get("multi_select")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let Some(raw_options) = qobj.get("options").and_then(Value::as_array) else {
            return Err(RuntimeError::Tool(format!(
                "ask_user questions[{idx}] requires an `options` array (2..=6 items)"
            )));
        };
        if raw_options.len() < 2 || raw_options.len() > 6 {
            return Err(RuntimeError::Tool(format!(
                "ask_user questions[{idx}].options must contain 2..=6 items, got {}",
                raw_options.len()
            )));
        }
        let mut options = Vec::with_capacity(raw_options.len());
        for (oidx, oitem) in raw_options.iter().enumerate() {
            let Some(oobj) = oitem.as_object() else {
                return Err(RuntimeError::Tool(format!(
                    "ask_user questions[{idx}].options[{oidx}] must be an object"
                )));
            };
            let label = oobj
                .get("label")
                .and_then(Value::as_str)
                .map(|s| sanitize_ask_user_text(s, MAX_ASK_LABEL_CHARS))
                .unwrap_or_default();
            if label.is_empty() {
                return Err(RuntimeError::Tool(format!(
                    "ask_user questions[{idx}].options[{oidx}].label must be a non-empty string"
                )));
            }
            let description = oobj
                .get("description")
                .and_then(Value::as_str)
                .map(|s| sanitize_ask_user_text(s, MAX_ASK_LABEL_CHARS))
                .filter(|s| !s.is_empty());
            let recommended = oobj
                .get("recommended")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            options.push(AskUserOption {
                label,
                description,
                recommended,
            });
        }
        questions.push(AskUserQuestion {
            id,
            header,
            question: raw_question,
            options,
            multi_select,
        });
    }
    Ok(AskUserRequest { questions })
}

fn parse_lsp_position_spec(spec: &str) -> Result<(&str, u32, u32)> {
    let trimmed = spec.trim().trim_start_matches('/');
    let Some((path_and_line, col_raw)) = trimmed.rsplit_once(':') else {
        return Err(RuntimeError::Tool(format!(
            "invalid LSP position `{spec}` (expected `<path>:<line>:<col>`, 1-based)"
        )));
    };
    let Some((rel_path, line_raw)) = path_and_line.rsplit_once(':') else {
        return Err(RuntimeError::Tool(format!(
            "invalid LSP position `{spec}` (expected `<path>:<line>:<col>`, 1-based)"
        )));
    };
    let line: u32 = line_raw.parse().map_err(|_| {
        RuntimeError::Tool(format!(
            "invalid 1-based line number `{line_raw}` in `{spec}`"
        ))
    })?;
    let col: u32 = col_raw.parse().map_err(|_| {
        RuntimeError::Tool(format!(
            "invalid 1-based column number `{col_raw}` in `{spec}`"
        ))
    })?;
    if rel_path.trim().is_empty() || line == 0 || col == 0 {
        return Err(RuntimeError::Tool(format!(
            "invalid LSP position `{spec}` (path must be non-empty and line/col must be >= 1)"
        )));
    }
    Ok((rel_path.trim(), line, col))
}

fn read_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "read",
        "Read a UTF-8 text file, list a directory inside the workspace, or read virtual URIs (`atlas://`, `atlas://impact/<target>`, `atlas://file/<path>`, `atlas://symbol/<query>`, `lsp://symbols/<path>`, `lsp://references/<path>:<line>:<col>`, `conflict://`, `issue://<num|owner/repo#num>`, `pr://<num|owner/repo#num>`, `session://`, `session://<ref>`, `session://<ref>/turns/<A>-<B>`). Optional 1-based start_line/end_line select a range; optional hashlines=true prefixes lines with LINE#HASH| anchors.",
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Workspace-relative file/directory path, or virtual URI (`atlas://...`, `lsp://...`, `conflict://`, `issue://...`, `pr://...`, `session://...`)."},
                "start_line": {"type": "integer", "minimum": 1},
                "end_line": {"type": "integer", "minimum": 1},
                "hashlines": {"type": "boolean", "description": "When true, prefix each line with deterministic LINE#HASH| anchors for hash-anchored edits."}
            },
            "required": ["path"],
            "additionalProperties": false
        }),
    )
}

fn search_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "search",
        "Search UTF-8 workspace files in-process (zero shell fork, respects .gitignore, skips binaries and build dirs), or recall/scan past sessions via `path=\"session://\"` or `path=\"session://<ref>\"`. Provide `pattern` for matches (substring or regex=true, optional context=0..=5 and hashlines=true), or omit `pattern` to list paths/sessions.",
        json!({
            "type": "object",
            "properties": {
                "pattern": {"type": "string", "description": "Substring or regex (when regex=true) to search for inside files or `session://` recall. Omit to list matching file paths."},
                "path": {"type": "string", "description": "Optional workspace-relative directory/file, or `session://` / `session://<ref>` virtual URI (defaults to workspace root)."},
                "glob": {"type": "string", "description": "Optional filename or relative path glob filter (e.g. '*.rs', 'src/**/*.ts')."},
                "case_insensitive": {"type": "boolean", "description": "Case-insensitive matching (default false)."},
                "regex": {"type": "boolean", "description": "Interpret pattern as a linear-time NFA regular expression (default false)."},
                "context": {"type": "integer", "minimum": 0, "maximum": 5, "description": "Lines of surrounding context around each match (0..=5, default 0)."},
                "hashlines": {"type": "boolean", "description": "When true, format matches as path:LINE#HASH|text so you can edit directly from search."},
                "max_results": {"type": "integer", "minimum": 1, "maximum": 500, "description": "Maximum matches or paths to return (default 80)."}
            },
            "additionalProperties": false
        }),
    )
}

fn write_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "write",
        "Write a UTF-8 text file inside the workspace (creating parent directories), or resolve a merge conflict via `conflict://<N>` using `@ours`, `@theirs`, `@base`, or custom merged text. Returns the SHA-256 of the written bytes.",
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Workspace-relative file path or `conflict://<N>` virtual URI."},
                "content": {"type": "string", "description": "Complete file contents, or `@ours`/`@theirs`/`@base`/custom merged text for `conflict://<N>`."}
            },
            "required": ["path", "content"],
            "additionalProperties": false
        }),
    )
}

fn edit_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "edit",
        "Atomically edit a workspace file using exact text (old_string/new_string), hash-anchored lines (anchor/end_anchor/op/content or after/before), batch `edits`, or atomic workspace LSP symbol rename via `path=\"lsp://rename/<path>:<line>:<col>\"` with `new_string`. Fails without modifying files if any match, anchor, or rename target is stale, ambiguous, overlapping, or outside workspace.",
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "Workspace-relative file path, or `lsp://rename/<path>:<line>:<col>` for atomic LSP workspace rename."},
                "old_string": {"type": "string", "description": "Exact text to replace (single-edit mode); must occur exactly once."},
                "new_string": {"type": "string", "description": "Replacement text (exact-text mode, or alias for content in hash-anchored mode)."},
                "anchor": {"type": "string", "description": "Start LINE#HASH anchor (e.g. '12#VK') for hash-anchored replace, insert_after, insert_before, or delete."},
                "end_anchor": {"type": "string", "description": "Optional inclusive ending LINE#HASH anchor for multi-line replace or delete."},
                "op": {"type": "string", "enum": ["replace", "insert_after", "insert_before", "delete"], "description": "Hash-anchored operation (defaults to 'replace')."},
                "content": {"type": "string", "description": "Replacement or inserted text for hash-anchored edits."},
                "after": {"type": "string", "description": "Shorthand LINE#HASH anchor for insert_after."},
                "before": {"type": "string", "description": "Shorthand LINE#HASH anchor for insert_before."},
                "edits": {
                    "type": "array",
                    "minItems": 1,
                    "description": "Batch of disjoint edits (either all {old_string, new_string} or all hash-anchored items) validated atomically against the original file.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "old_string": {"type": "string"},
                            "new_string": {"type": "string"},
                            "anchor": {"type": "string"},
                            "end_anchor": {"type": "string"},
                            "op": {"type": "string", "enum": ["replace", "insert_after", "insert_before", "delete"]},
                            "content": {"type": "string"},
                            "after": {"type": "string"},
                            "before": {"type": "string"}
                        },
                        "additionalProperties": false
                    }
                }
            },
            "required": ["path"],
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
                    "minimum": 0,
                    "maximum": MAX_DISPATCH_TIMEOUT_MS,
                    "description": "Omit for the configured default (normally unbounded). Set a positive cap only when requested. Zero means no deadline."
                }
            },
            "required": ["role", "task"],
            "additionalProperties": false
        }),
    )
}

fn webfetch_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "webfetch",
        "Fetch an absolute http(s) URL and return its text. HTML is reduced to plain text; image/* and application/octet-stream bodies are refused. Bodies are hard-capped at 256 KiB and loopback/private hosts are blocked.",
        json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "Absolute http:// or https:// URL to fetch."
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_WEBFETCH_TIMEOUT_MS,
                    "description": "Optional wall-clock timeout; defaults to 10000 ms."
                }
            },
            "required": ["url"],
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

pub fn mcp_search_tools_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "mcp_search_tools",
        "Search deferred MCP server tools by keyword or server name. Returns matching tool names, descriptions, and compact input schemas so you can invoke them with mcp_call.",
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search keywords (e.g. 'github issue', 'calendar', 'search'). Empty string lists top tools."
                },
                "server": {
                    "type": "string",
                    "description": "Optional MCP server name to restrict search to."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum matches to return (1-25, default 10)."
                }
            },
            "required": ["query"],
            "additionalProperties": false
        }),
    )
}

pub fn mcp_call_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "mcp_call",
        "Invoke a deferred MCP tool discovered via mcp_search_tools by server name, tool name, and arguments object.",
        json!({
            "type": "object",
            "properties": {
                "server": {
                    "type": "string",
                    "description": "MCP server name exactly as shown in <mcp_servers> or mcp_search_tools."
                },
                "tool": {
                    "type": "string",
                    "description": "Native MCP tool name on that server."
                },
                "arguments": {
                    "type": "object",
                    "description": "JSON arguments matching the tool's input_schema (defaults to {})."
                }
            },
            "required": ["server", "tool"],
            "additionalProperties": false
        }),
    )
}

fn load_skill_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "load_skill",
        "Load a skill discovered by list_skills, read a bundled file inside the skill directory with file='<rel_path>', or execute a compiled DAG skill in-process with run=true and optional args.",
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Skill name exactly as reported by list_skills."
                },
                "file": {
                    "type": "string",
                    "description": "Optional relative path to a bundled resource file inside the skill root (e.g. 'references/guide.md', 'scripts/check.sh'). Strictly confined to the skill directory."
                },
                "run": {
                    "type": "boolean",
                    "description": "When true on a compiled DAG skill, execute it deterministically in-process instead of returning prose."
                },
                "args": {
                    "type": "object",
                    "description": "Optional key/value string inputs for a compiled DAG skill when run=true.",
                    "additionalProperties": { "type": "string" }
                }
            },
            "required": ["name"],
            "additionalProperties": false
        }),
    )
}

/// Evaluate a skill's `allowed-tools` frontmatter declaration against a
/// Morpheus runtime tool name.
///
/// Supports comma- and space-separated lists, parameterized declarations like
/// `Bash(git *)`, `*` wildcards, and cross-harness tool aliases (e.g.
/// `Read` -> `read`, `Grep`/`Glob` -> `search`, `Edit`/`MultiEdit` -> `edit`,
/// `Write` -> `write`, `Bash`/`Shell` -> `bash`, `WebFetch` -> `webfetch`).
/// Callers MUST only use this to strictly narrow an already-granted toolset.
pub fn skill_allows_tool(allowed_tools: &str, tool_name: &str) -> bool {
    let entries = split_allowed_tools_spec(allowed_tools);
    if entries.is_empty() {
        return true;
    }
    let tool_lc = tool_name.trim().to_ascii_lowercase();
    if tool_lc.is_empty() {
        return false;
    }
    entries.into_iter().any(|entry| {
        let base = entry
            .split_once('(')
            .map(|(head, _)| head)
            .unwrap_or(&entry)
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_ascii_lowercase();
        if base.is_empty() {
            return false;
        }
        if base == "*" || base == tool_lc {
            return true;
        }
        if base.contains('*') && wildcard_matches(&base, &tool_lc) {
            return true;
        }
        if base == "mcp"
            && (tool_lc == "mcp_search_tools"
                || tool_lc == "mcp_call"
                || tool_lc.starts_with("mcp__"))
        {
            return true;
        }
        if let Some(mapped) = map_skill_tool_alias(&base) {
            if mapped == tool_lc {
                return true;
            }
        }
        false
    })
}

fn split_allowed_tools_spec(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut paren_depth = 0usize;
    for ch in raw.chars() {
        match ch {
            '(' => {
                paren_depth += 1;
                current.push(ch);
            }
            ')' => {
                paren_depth = paren_depth.saturating_sub(1);
                current.push(ch);
            }
            ',' | '\n' | '\r' | '\t' | ' ' if paren_depth == 0 => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_string());
    }
    out
}

fn map_skill_tool_alias(token: &str) -> Option<&'static str> {
    match token {
        "read" | "read_file" | "view" | "view_file" => Some("read"),
        "search" | "grep" | "glob" | "find" | "rg" | "grep_search" | "find_by_name" => {
            Some("search")
        }
        "write" | "write_file" | "create_file" | "write_to_file" => Some("write"),
        "edit"
        | "edit_file"
        | "multiedit"
        | "multi_edit"
        | "patch"
        | "apply_patch"
        | "replace_file_content" => Some("edit"),
        "bash" | "shell" | "exec" | "terminal" | "run_command" => Some("bash"),
        "webfetch" | "web_fetch" | "fetch" | "read_url_content" => Some("webfetch"),
        "dispatch" | "agent" | "task" | "subagent" => Some("dispatch"),
        "list_skills" => Some("list_skills"),
        "load_skill" | "skill" => Some("load_skill"),
        "read_handle" => Some("read_handle"),
        "edelweiss_verify" => Some("edelweiss_verify"),
        "mcp_search_tools" => Some("mcp_search_tools"),
        "mcp_call" => Some("mcp_call"),
        _ => None,
    }
}

fn wildcard_matches(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let mut rest = text;
    if !parts[0].is_empty() {
        let Some(after) = rest.strip_prefix(parts[0]) else {
            return false;
        };
        rest = after;
    }
    let last = *parts.last().unwrap_or(&"");
    let middle = &parts[1..parts.len() - 1];
    for part in middle {
        if part.is_empty() {
            continue;
        }
        let Some(pos) = rest.find(part) else {
            return false;
        };
        rest = &rest[pos + part.len()..];
    }
    if !last.is_empty() {
        return rest.ends_with(last);
    }
    true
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
        "Recover an elided receipt blob or evicted image by its sha256: handle. Supports optional selective text retrieval via start_line/end_line (1-based inclusive) and pattern/max_matches. Image receipts are re-hydrated directly as visual attachments.",
        json!({
            "type": "object",
            "properties": {
                "handle": {"type": "string", "description": "Handle of the form sha256:<64 hex>."},
                "start_line": {"type": "integer", "minimum": 1, "description": "Optional 1-based inclusive starting line for text receipts."},
                "end_line": {"type": "integer", "minimum": 1, "description": "Optional 1-based inclusive ending line for text receipts."},
                "pattern": {"type": "string", "description": "Optional substring filter applied within the selected line range for text receipts."},
                "max_matches": {"type": "integer", "minimum": 1, "maximum": 200, "description": "Maximum matching lines returned when pattern is set (default 50, clamped 1..=200)."}
            },
            "required": ["handle"],
            "additionalProperties": false
        }),
    )
}

/// Default maximum matching lines returned by [`slice_receipt_text`] when a
/// `pattern` filter is provided.
pub const DEFAULT_RECEIPT_SLICE_MAX_MATCHES: usize = 50;
/// Hard ceiling on `max_matches` for [`slice_receipt_text`].
pub const MAX_RECEIPT_SLICE_MATCHES: usize = 200;

/// Options controlling selective line-range and substring retrieval from a
/// stored text receipt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReceiptSliceOptions<'a> {
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
    pub pattern: Option<&'a str>,
    pub max_matches: Option<usize>,
}

impl ReceiptSliceOptions<'_> {
    /// True when at least one selective slicing option was explicitly supplied.
    pub fn is_selective(&self) -> bool {
        self.start_line.is_some()
            || self.end_line.is_some()
            || self.pattern.is_some()
            || self.max_matches.is_some()
    }
}

/// Bounded text slice and metadata returned by [`slice_receipt_text`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptSlice {
    pub text: String,
    pub total_lines: usize,
    pub total_bytes: usize,
    /// First 1-based line number returned, or `None` when empty.
    pub returned_start_line: Option<usize>,
    /// Last 1-based line number returned, or `None` when empty.
    pub returned_end_line: Option<usize>,
    /// Number of lines included in `text`.
    pub returned_lines: usize,
    /// Total matching lines inside the requested line window (`None` when `pattern` is unset).
    pub matched_lines: Option<usize>,
    /// Effective `max_matches` cap when `pattern` is set (`None` otherwise).
    pub max_matches: Option<usize>,
    /// True when output was clipped by `max_matches` or the byte output bound.
    pub truncated: bool,
}

/// Selectively slice a text receipt by optional 1-based inclusive line range
/// (`start_line`..=`end_line`) and optional substring `pattern` + `max_matches`
/// (default 50, clamped `1..=200`).
pub fn slice_receipt_text(text: &str, opts: &ReceiptSliceOptions<'_>) -> Result<ReceiptSlice> {
    let mut slice = slice_receipt_text_raw(text, opts)?;
    if slice.text.len() > MAX_TOOL_OUTPUT_BYTES {
        slice.text = truncate_output_to(slice.text, MAX_TOOL_OUTPUT_BYTES);
        slice.truncated = true;
    }
    Ok(slice)
}

fn slice_receipt_text_raw(text: &str, opts: &ReceiptSliceOptions<'_>) -> Result<ReceiptSlice> {
    if opts.start_line == Some(0) {
        return Err(RuntimeError::Tool("start_line must be >= 1".into()));
    }
    if opts.end_line == Some(0) {
        return Err(RuntimeError::Tool("end_line must be >= 1".into()));
    }
    let effective_start = opts.start_line.unwrap_or(1);
    if let Some(end_line) = opts.end_line {
        if end_line < effective_start {
            return Err(RuntimeError::Tool(format!(
                "end_line ({end_line}) must be >= start_line ({effective_start})"
            )));
        }
    }
    if let Some(pattern) = opts.pattern {
        if pattern.is_empty() {
            return Err(RuntimeError::Tool("pattern must not be empty".into()));
        }
    }

    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    let total_bytes = text.len();
    let from_idx = effective_start.saturating_sub(1).min(total_lines);
    let to_idx = opts
        .end_line
        .unwrap_or(total_lines)
        .min(total_lines)
        .max(from_idx);

    if let Some(pattern) = opts.pattern {
        let cap = opts
            .max_matches
            .unwrap_or(DEFAULT_RECEIPT_SLICE_MAX_MATCHES)
            .clamp(1, MAX_RECEIPT_SLICE_MATCHES);
        let mut total_matches = 0usize;
        let mut selected: Vec<(usize, &str)> = Vec::new();
        for (offset, line) in lines[from_idx..to_idx].iter().enumerate() {
            if line.contains(pattern) {
                total_matches += 1;
                if selected.len() < cap {
                    selected.push((from_idx + offset + 1, *line));
                }
            }
        }
        let returned_start_line = selected.first().map(|(n, _)| *n);
        let returned_end_line = selected.last().map(|(n, _)| *n);
        let returned_lines = selected.len();
        let joined = selected
            .iter()
            .map(|(n, line)| format!("{n}: {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(ReceiptSlice {
            text: joined,
            total_lines,
            total_bytes,
            returned_start_line,
            returned_end_line,
            returned_lines,
            matched_lines: Some(total_matches),
            max_matches: Some(cap),
            truncated: total_matches > cap,
        })
    } else {
        let slice = &lines[from_idx..to_idx];
        let returned_lines = slice.len();
        let (returned_start_line, returned_end_line) = if returned_lines > 0 {
            (Some(from_idx + 1), Some(to_idx))
        } else {
            (None, None)
        };
        let joined = slice.join("\n");
        Ok(ReceiptSlice {
            text: joined,
            total_lines,
            total_bytes,
            returned_start_line,
            returned_end_line,
            returned_lines,
            matched_lines: None,
            max_matches: None,
            truncated: false,
        })
    }
}

/// Direct in-process agent-to-agent messaging tool for delegated built-in
/// workers. Only exposed when `is_inside_dispatch() && freehand == Off`.
pub fn agent_message_tool() -> ToolDefinition {
    ToolDefinition::builtin(
        "agent_message",
        "Communicate directly with authorized peer agents in the same run or profile without orchestrator relay. Actions: peers (list authorized peers), send (deliver a structured message; bodies over 2048 bytes offload to a sha256 receipt handle), inbox (inspect received messages).",
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["peers", "send", "inbox"],
                    "description": "Operation to perform."
                },
                "to_agent": {
                    "type": "string",
                    "description": "Recipient agent ID from action='peers' (required for action='send')."
                },
                "kind": {
                    "type": "string",
                    "enum": [
                        "question",
                        "finding",
                        "correction",
                        "artifact_reference",
                        "dependency_notification",
                        "review_request",
                        "assistance_request"
                    ],
                    "description": "Structured message kind (required for action='send')."
                },
                "summary": {
                    "type": "string",
                    "description": "Concise single-line summary of the message (required for action='send')."
                },
                "body": {
                    "type": "string",
                    "description": "Optional detailed payload; bodies over 2048 bytes are stored as sha256 receipts."
                },
                "artifact_refs": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional list of file paths, artifact IDs, or sha256 receipt handles."
                },
                "reply_to": {
                    "type": "string",
                    "description": "Optional message ID this message replies to."
                },
                "unread_only": {
                    "type": "boolean",
                    "description": "For action='inbox', return only undelivered messages when true."
                }
            },
            "required": ["action"],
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
            tools.push(search_tool());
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
        // Network reads are a strict read capability: the `web` toolset plus
        // the `remote` workspace bit. Deliberately absent under Freehand.
        if toolset_granted(grant.toolsets, "web") && workspace_granted(grant.workspaces, "remote") {
            tools.push(webfetch_tool());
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
        if !tools
            .iter()
            .any(|existing| existing.name.as_ref() == manifest.name)
        {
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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchTarget {
    pub harness: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
}

/// One observable event from a delegated sub-agent.
///
/// A plan step uses its stable step id; the built-in `dispatch` tool uses the
/// role name. The front end can therefore show one tab per sub-agent without
/// coupling to the runner that produced it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DispatchEvent {
    /// The child reached its run loop. This does not imply model progress.
    Connected { id: String },
    Started {
        id: String,
        role: String,
        harness: String,
        model: String,
        task: String,
    },
    /// A tool call began (`is_error == None`) or finished.
    Tool {
        id: String,
        tool: String,
        summary: String,
        is_error: Option<bool>,
    },
    /// A streamed assistant delta. Emitted by built-in children.
    Text { id: String, text: String },
    /// The child process is still alive but has been quiet past the watchdog
    /// threshold. Informational only; never alters running/terminal state.
    Waiting { id: String, reason: String },
    Finished {
        id: String,
        status: String,
        output: String,
        is_error: bool,
        duration_ms: u64,
    },
}

/// Explicit steering delivery state (Master Plan §5.4).
///
/// A queued instruction must never be falsely represented as applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteeringState {
    Queued,
    Delivered,
    Applied,
    Rejected,
    Expired,
    Unsupported,
}

/// Universal typed agent event payload (Master Plan §5.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEventKind {
    Scheduled {
        role: String,
    },
    Spawned {
        role: String,
        harness: String,
        model: String,
        task: String,
    },
    Connected,
    TurnStarted,
    AssistantDelta {
        text: String,
    },
    ToolStarted {
        tool: String,
        summary: String,
    },
    ToolProgress {
        tool: String,
        detail: String,
    },
    ToolCompleted {
        tool: String,
        summary: String,
        is_error: bool,
    },
    ArtifactCreated {
        artifact_id: String,
        kind: String,
    },
    PermissionRequested {
        summary: String,
    },
    Waiting {
        reason: String,
    },
    UsageUpdated {
        input_tokens: u64,
        output_tokens: u64,
    },
    MessageReceived {
        from_agent: String,
        summary: String,
    },
    SteeringUpdated {
        state: SteeringState,
        instruction: String,
    },
    Retrying {
        attempt: u32,
        reason: String,
    },
    Completed {
        status: String,
        output: String,
        duration_ms: u64,
    },
    Failed {
        status: String,
        output: String,
        duration_ms: u64,
    },
    Cancelled {
        duration_ms: u64,
    },
}

/// Universal typed event envelope associating every event with its unique
/// agent, run, task, and monotonic sequence number (Master Plan §5.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentEvent {
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub sequence: u64,
    pub timestamp_unix_ms: u64,
    pub kind: AgentEventKind,
}

impl AgentEvent {
    /// Lift a [`DispatchEvent`] into the universal [`AgentEvent`] envelope.
    pub fn from_dispatch(
        run_id: Option<String>,
        task_id: Option<String>,
        sequence: u64,
        event: &DispatchEvent,
    ) -> Self {
        let (agent_id, kind) = match event {
            DispatchEvent::Connected { id } => (id.clone(), AgentEventKind::Connected),
            DispatchEvent::Started {
                id,
                role,
                harness,
                model,
                task,
            } => (
                id.clone(),
                AgentEventKind::Spawned {
                    role: role.clone(),
                    harness: harness.clone(),
                    model: model.clone(),
                    task: task.clone(),
                },
            ),
            DispatchEvent::Tool {
                id,
                tool,
                summary,
                is_error,
            } => (
                id.clone(),
                match is_error {
                    None => AgentEventKind::ToolStarted {
                        tool: tool.clone(),
                        summary: summary.clone(),
                    },
                    Some(err) => AgentEventKind::ToolCompleted {
                        tool: tool.clone(),
                        summary: summary.clone(),
                        is_error: *err,
                    },
                },
            ),
            DispatchEvent::Text { id, text } => (
                id.clone(),
                AgentEventKind::AssistantDelta { text: text.clone() },
            ),
            DispatchEvent::Waiting { id, reason } => (
                id.clone(),
                AgentEventKind::Waiting {
                    reason: reason.clone(),
                },
            ),
            DispatchEvent::Finished {
                id,
                status,
                output,
                is_error,
                duration_ms,
            } => (
                id.clone(),
                if status == "cancelled" {
                    AgentEventKind::Cancelled {
                        duration_ms: *duration_ms,
                    }
                } else if *is_error {
                    AgentEventKind::Failed {
                        status: status.clone(),
                        output: output.clone(),
                        duration_ms: *duration_ms,
                    }
                } else {
                    AgentEventKind::Completed {
                        status: status.clone(),
                        output: output.clone(),
                        duration_ms: *duration_ms,
                    }
                },
            ),
        };
        Self {
            agent_id,
            run_id,
            task_id,
            sequence,
            timestamp_unix_ms: crate::now_unix_ms(),
            kind,
        }
    }
}

/// Sink for live sub-agent events. Implementations must not block: the built-in
/// loop calls this from the child worker thread.
pub type DispatchMonitor = Arc<dyn Fn(DispatchEvent) + Send + Sync>;

/// Shared steering mailboxes, keyed by sub-agent id.
///
/// An in-process child drains its mailbox at each tool boundary. Monitored built-in subprocesses also read live steers.
/// External harnesses consume pending messages only on redispatch.
pub type AgentSteerMap = Arc<Mutex<HashMap<String, Arc<Mutex<Vec<String>>>>>>;

/// Bounded delegation policy for the built-in loop.
///
/// The orchestrator never receives a shell. It can only ask Morpheus to run
/// one of the explicitly configured team roles as a child `morpheus run`
/// process, under that role's own grant and workspace boundary.
#[derive(Clone)]
pub struct DispatchConfig {
    pub implementer: Option<DispatchTarget>,
    pub reviewer: Option<DispatchTarget>,
    pub tab: String,
    pub permission: Option<PermissionPosture>,
    pub timeout_ms: u64,
    /// Add `--read-only` to every child `morpheus run`. The executor sets this
    /// on the clone used for a pure-reader wave only.
    pub read_only: bool,
    /// Override the child binary. `None` uses the running `morpheus` binary;
    /// tests and embedders can point at a wrapper.
    pub binary: Option<PathBuf>,
    /// Optional live event sink for a sub-agent monitor. Excluded from policy
    /// equality: two configs that dispatch identically are equal even when one
    /// has an observer attached.
    pub monitor: Option<DispatchMonitor>,
    /// Optional operator steering mailboxes, keyed by sub-agent id.
    pub steers: Option<AgentSteerMap>,
}

impl std::fmt::Debug for DispatchConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DispatchConfig")
            .field("implementer", &self.implementer)
            .field("reviewer", &self.reviewer)
            .field("tab", &self.tab)
            .field("permission", &self.permission)
            .field("timeout_ms", &self.timeout_ms)
            .field("read_only", &self.read_only)
            .field("binary", &self.binary)
            .field("monitor", &self.monitor.is_some())
            .field("steers", &self.steers.is_some())
            .finish()
    }
}

impl PartialEq for DispatchConfig {
    fn eq(&self, other: &Self) -> bool {
        self.implementer == other.implementer
            && self.reviewer == other.reviewer
            && self.tab == other.tab
            && self.permission == other.permission
            && self.timeout_ms == other.timeout_ms
            && self.read_only == other.read_only
            && self.binary == other.binary
    }
}

impl Eq for DispatchConfig {}

impl Default for DispatchConfig {
    fn default() -> Self {
        Self {
            implementer: None,
            reviewer: None,
            tab: "main".into(),
            permission: None,
            timeout_ms: DEFAULT_DISPATCH_TIMEOUT_MS,
            read_only: false,
            binary: None,
            monitor: None,
            steers: None,
        }
    }
}

impl DispatchConfig {
    /// Emit one event when a monitor is attached. Never blocks the child on a
    /// missing observer.
    pub fn emit(&self, event: DispatchEvent) {
        // Record only allowlisted lifecycle fields. `task`, `summary` and
        // `output` can contain conversation/tool content and are never stored.
        match &event {
            DispatchEvent::Connected { id } => crate::diagnostics::record(
                crate::diagnostics::DiagnosticEventKind::Dispatch,
                Some("dispatch"),
                format!("worker {id} connected"),
            ),
            DispatchEvent::Started {
                id,
                role,
                harness,
                model,
                ..
            } => crate::diagnostics::record(
                crate::diagnostics::DiagnosticEventKind::WorkerStart,
                Some("dispatch"),
                format!("worker {id} starting role={role} harness={harness} model={model}"),
            ),
            DispatchEvent::Tool {
                id, tool, is_error, ..
            } => crate::diagnostics::record(
                if is_error.is_none() {
                    crate::diagnostics::DiagnosticEventKind::ToolCall
                } else {
                    crate::diagnostics::DiagnosticEventKind::ToolResult
                },
                Some("dispatch"),
                format!("worker {id} tool {tool} error={is_error:?}"),
            ),
            DispatchEvent::Waiting { id, reason } => crate::diagnostics::record(
                crate::diagnostics::DiagnosticEventKind::Dispatch,
                Some("dispatch"),
                format!("worker {id} waiting: {reason}"),
            ),
            DispatchEvent::Finished {
                id,
                status,
                is_error,
                duration_ms,
                ..
            } => crate::diagnostics::record(
                crate::diagnostics::DiagnosticEventKind::WorkerFinish,
                Some("dispatch"),
                format!("worker {id} finished status={status} error={is_error} {duration_ms}ms"),
            ),
            DispatchEvent::Text { .. } => {}
        }
        if let Some(monitor) = self.monitor.as_ref() {
            monitor(event);
        }
    }

    /// Drain the steering mailbox for one sub-agent id. Empty when none was
    /// attached or the operator has not steered it since the last dispatch.
    pub fn take_steers(&self, id: &str) -> Vec<String> {
        let Some(map) = self.steers.as_ref() else {
            return Vec::new();
        };
        let Ok(mut map) = map.lock() else {
            return Vec::new();
        };
        let Some(mailbox) = map.get_mut(id) else {
            return Vec::new();
        };
        let Ok(mut pending) = mailbox.lock() else {
            return Vec::new();
        };
        std::mem::take(&mut *pending)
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

/// Result of an in-process native `morpheus` delegated role execution.
#[derive(Debug, Clone)]
pub struct InProcessDispatchResult {
    pub status: String,
    pub output: String,
    pub is_error: bool,
}

/// Callback that executes a delegated `morpheus` role in-process without
/// spawning a child CLI binary, sharing the parent's warm HTTP and MCP pools.
pub type InProcessDispatcher<'a> =
    dyn Fn(&str, &DispatchTarget, &str, u64) -> Result<InProcessDispatchResult> + Send + Sync + 'a;

type MonitoredDispatcher<'a> = dyn Fn(
        &DispatchConfig,
        &SessionLineageRecord,
        &DispatchTarget,
        &str,
        u64,
    ) -> Result<InProcessDispatchResult>
    + Send
    + Sync
    + 'a;

std::thread_local! {
    static IN_PROCESS_DISPATCH_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// RAII guard marking the current thread as executing inside an in-process
/// delegated role so nested `dispatch` calls are strictly refused.
pub struct InProcessDispatchGuard {
    prev: u32,
}

impl Drop for InProcessDispatchGuard {
    fn drop(&mut self) {
        IN_PROCESS_DISPATCH_DEPTH.with(|cell| cell.set(self.prev));
    }
}

/// Current in-process dispatch nesting depth on this thread.
pub fn in_process_dispatch_depth() -> u32 {
    IN_PROCESS_DISPATCH_DEPTH.with(std::cell::Cell::get)
}

/// Mark the current thread as running inside an in-process delegated role.
pub fn enter_in_process_dispatch() -> InProcessDispatchGuard {
    let prev = IN_PROCESS_DISPATCH_DEPTH.with(|cell| {
        let cur = cell.get();
        cell.set(cur.saturating_add(1));
        cur
    });
    InProcessDispatchGuard { prev }
}

pub(crate) fn is_inside_dispatch() -> bool {
    let env_depth = std::env::var("MORPHEUS_DISPATCH_DEPTH")
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let local_depth = IN_PROCESS_DISPATCH_DEPTH.with(std::cell::Cell::get);
    env_depth > 0 || local_depth > 0
}

/// Executes tool calls against one workspace root and one memory store.
pub struct ToolExecutor<'a> {
    root: PathBuf,
    memory: &'a MemoryStore,
    tools: Arc<Vec<ToolDefinition>>,
    plugin_tools: Vec<PluginManifest>,
    dispatch: Option<DispatchConfig>,
    dispatch_host: Option<&'a str>,
    in_process_dispatch: Option<Box<MonitoredDispatcher<'a>>>,
    /// Skills are discovered on first use: a turn that never reads one pays
    /// nothing for scanning every harness root.
    skills: Option<Box<dyn Fn() -> SkillRegistry + Send + Sync + 'a>>,
    mcp: Option<McpManager>,
    mcp_read_only: bool,
    filter: Option<Box<dyn OutputFilter + 'a>>,
    /// Cooperative cancellation inherited from the turn that owns this
    /// executor. A running `bash` tool polls it and kills its child; a
    /// delegated subprocess observes it through the dispatch wait loop.
    cancel: Option<Arc<AtomicBool>>,
    /// Bound delegated agent identity (the child's own `engine.tab()`), used
    /// by `agent_message` so workers can never spoof sender identity.
    agent_id: Option<String>,
    /// True only when `in_process_dispatch` receives `&DispatchConfig` and can
    /// honor `config.read_only`. Public `with_in_process_dispatch` closures do
    /// not receive `DispatchConfig` and therefore cannot enforce `read_only`.
    in_process_supports_read_only: bool,
    /// OS-level sandbox posture applied to built-in `bash` tool calls.
    sandbox_mode: SandboxMode,
    /// Optional explicit sandbox policy; defaults to `SandboxPolicy::for_workspace(&self.root)`
    /// when `sandbox_mode != SandboxMode::Off`.
    sandbox_policy: Option<SandboxPolicy>,
    /// Optional compiled lifecycle hook registry for `PreToolUse` / `PostToolUse`.
    hooks: Option<Arc<HookRegistry>>,
    /// When true, `read` and `search` default to emitting `LINE#HASH|` anchors.
    hashlines: bool,
    /// When true, remote virtual URIs (`issue://`, `pr://`) are permitted.
    allow_remote: bool,
    /// Optional interactive handler for `ask_user` questions (TUI card).
    ask_user_handler: Option<AskUserHandler>,
    /// True when the executor is running in enforced read-only mode.
    read_only: bool,
    /// Optional lazy post-edit stdio LSP diagnostics manager (opt-in; `None` by default).
    lsp: Option<Arc<crate::lsp::LazyLspManager>>,
    /// Optional HOME override for `session://` virtual URI discovery (test isolation).
    session_home: Option<PathBuf>,
}

impl<'a> ToolExecutor<'a> {
    pub fn new(
        workspace: impl AsRef<Path>,
        memory: &'a MemoryStore,
        tools: Vec<ToolDefinition>,
    ) -> Self {
        Self::with_shared_tools(workspace, memory, Arc::new(tools))
    }

    /// The gate, provider and executor can share one immutable tool surface.
    pub(crate) fn with_shared_tools(
        workspace: impl AsRef<Path>,
        memory: &'a MemoryStore,
        tools: Arc<Vec<ToolDefinition>>,
    ) -> Self {
        let root = std::fs::canonicalize(workspace.as_ref())
            .unwrap_or_else(|_| workspace.as_ref().to_path_buf());
        Self {
            root,
            memory,
            tools,
            plugin_tools: Vec::new(),
            dispatch: None,
            dispatch_host: None,
            in_process_dispatch: None,
            skills: None,
            mcp: None,
            mcp_read_only: false,
            filter: None,
            cancel: None,
            agent_id: None,
            in_process_supports_read_only: false,
            sandbox_mode: SandboxMode::Off,
            sandbox_policy: None,
            hooks: None,
            hashlines: false,
            allow_remote: false,
            ask_user_handler: None,
            read_only: false,
            lsp: None,
            session_home: None,
        }
    }

    /// Register discovered tool plugins that may be dispatched when present in
    /// the active shaped tool surface.
    pub fn with_plugin_tools(mut self, plugins: Vec<PluginManifest>) -> Self {
        self.plugin_tools = plugins;
        self
    }

    /// Inherit the owning turn's cancellation flag. Tools that can block
    /// (`bash`, delegated subprocesses) poll it; the loop itself also aborts at
    /// the next boundary.
    pub fn with_cancel(mut self, cancel: Option<Arc<AtomicBool>>) -> Self {
        self.cancel = cancel;
        self
    }

    /// Configure the bounded `dispatch` tool surface for an orchestrator.
    pub fn with_dispatch(mut self, dispatch: Option<DispatchConfig>) -> Self {
        self.dispatch = dispatch;
        self
    }

    pub(crate) fn with_dispatch_host(mut self, host: &'a str) -> Self {
        self.dispatch_host = Some(host);
        self
    }

    /// Override the HOME directory used by `session://` virtual URIs (for
    /// hermetic tests and isolated profiles).
    pub fn with_session_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.session_home = Some(home.into());
        self
    }

    /// Install an in-process dispatcher for native `morpheus` delegated roles
    /// (zero subprocess spawn; external harnesses and explicit `binary` overrides
    /// still use the subprocess path).
    pub fn with_in_process_dispatch(
        self,
        dispatcher: impl Fn(&str, &DispatchTarget, &str, u64) -> Result<InProcessDispatchResult>
            + Send
            + Sync
            + 'a,
    ) -> Self {
        let mut this = self.with_monitored_dispatch(move |_, lineage, target, task, timeout| {
            dispatcher(
                lineage.role.as_deref().unwrap_or_default(),
                target,
                task,
                timeout,
            )
        });
        this.in_process_supports_read_only = false;
        this
    }

    pub(crate) fn with_monitored_dispatch(
        mut self,
        dispatcher: impl Fn(
                &DispatchConfig,
                &SessionLineageRecord,
                &DispatchTarget,
                &str,
                u64,
            ) -> Result<InProcessDispatchResult>
            + Send
            + Sync
            + 'a,
    ) -> Self {
        self.in_process_dispatch = Some(Box::new(dispatcher));
        self.in_process_supports_read_only = true;
        self
    }

    /// Attach an already-discovered cross-harness skill catalog.
    pub fn with_skills(mut self, skills: SkillRegistry) -> Self {
        self.skills = Some(Box::new(move || skills.clone()));
        self
    }

    /// Attach a loader that discovers skills on first use.
    pub fn with_skills_lazy(mut self, load: impl Fn() -> SkillRegistry + Send + Sync + 'a) -> Self {
        self.skills = Some(Box::new(load));
        self
    }

    /// Attach live MCP servers discovered from every harness.
    pub fn with_mcp(mut self, mcp: McpManager) -> Self {
        self.mcp = Some(mcp);
        self
    }

    /// Enforce read-only (`readOnlyHint`) gating on lazy `mcp_search_tools`
    /// and `mcp_call` invocations.
    pub fn with_mcp_read_only(mut self, read_only: bool) -> Self {
        self.mcp_read_only = read_only;
        self
    }

    /// Install a different tool-result filter. The loop itself does not change.
    pub fn with_filter(mut self, filter: impl OutputFilter + 'a) -> Self {
        self.filter = Some(Box::new(filter));
        self
    }

    /// Bind the delegated worker's own agent identity (`engine.tab()`) for
    /// in-process `agent_message` calls.
    pub fn with_agent_id(mut self, agent_id: impl Into<String>) -> Self {
        self.agent_id = Some(agent_id.into());
        self
    }

    /// Configure the OS-level sandbox posture for built-in `bash` execution.
    pub fn with_sandbox_mode(mut self, mode: SandboxMode) -> Self {
        self.sandbox_mode = mode;
        self
    }

    /// Override the OS sandbox policy (mount paths, network toggle, command allow-rules).
    pub fn with_sandbox_policy(mut self, policy: SandboxPolicy) -> Self {
        self.sandbox_policy = Some(policy);
        self
    }

    /// Attach a lifecycle hook registry for `PreToolUse` and `PostToolUse` interception.
    pub fn with_hooks(mut self, hooks: Arc<HookRegistry>) -> Self {
        self.hooks = Some(hooks);
        self
    }

    /// Enable or disable default `LINE#HASH|` formatting for `read` and `search`.
    pub fn with_hashlines(mut self, enabled: bool) -> Self {
        self.hashlines = enabled;
        self
    }

    /// Enable or disable remote virtual URIs (`issue://`, `pr://`) gated on the
    /// `remote` workspace grant.
    pub fn with_allow_remote(mut self, enabled: bool) -> Self {
        self.allow_remote = enabled;
        self
    }

    /// Attach an interactive `ask_user` handler (e.g. TUI modal card).
    pub fn with_ask_user_handler(mut self, handler: AskUserHandler) -> Self {
        self.ask_user_handler = Some(handler);
        self
    }

    /// Enforce read-only mode on the executor (refusing interactive `ask_user`).
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Attach an opt-in lazy post-edit stdio LSP diagnostics manager.
    pub fn with_lsp(mut self, lsp: Arc<crate::lsp::LazyLspManager>) -> Self {
        self.lsp = Some(lsp);
        self
    }

    fn append_lsp_diagnostics(
        &self,
        path: &Path,
        rel: &str,
        content: &str,
        mut receipt: String,
    ) -> String {
        if let Some(lsp) = self.lsp.as_ref() {
            if lsp.is_enabled() {
                let diags = lsp.diagnostics_after_write(path, content);
                if !diags.is_empty() {
                    receipt.push('\n');
                    receipt.push_str(&crate::lsp::format_lsp_diagnostics(rel, &diags));
                }
            }
        }
        receipt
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

    /// True when `call` is purely read-only and safe to execute concurrently
    /// alongside adjacent read-only calls in the same model turn.
    pub fn is_parallel_safe(&self, call: &ToolCall) -> bool {
        matches!(
            call.name.as_str(),
            "read" | "search" | "list_skills" | "read_handle" | "webfetch" | "mcp_search_tools"
        ) || (call.name == "load_skill"
            && !call
                .input
                .get("run")
                .and_then(Value::as_bool)
                .unwrap_or(false))
            || (call.name == "dispatch"
                && call.input.get("role").and_then(Value::as_str) == Some("reviewer"))
    }

    /// A scheduling hint only. Execution still enforces the grant and
    /// resolves the path again. Custom filters can do arbitrary work.
    pub(crate) fn is_small_read(&self, call: &ToolCall) -> bool {
        if call.name != "read"
            || self.filter.is_some()
            || self.hooks.as_ref().is_some_and(|h| {
                h.has_hooks_for(HookEvent::PreToolUse) || h.has_hooks_for(HookEvent::PostToolUse)
            })
            || !self.allows("read")
        {
            return false;
        }
        let Some(path) = call.input.get("path").and_then(Value::as_str) else {
            return false;
        };
        self.resolve(path)
            .ok()
            .and_then(|p| p.metadata().ok())
            .is_some_and(|m| m.is_file() && m.len() <= 8 * 1024)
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
        // PreToolUse lifecycle hook: zero subprocesses when no hook matches.
        let effective_input: Cow<'_, Value> = if let Some(hooks) = self
            .hooks
            .as_ref()
            .filter(|h| h.has_hooks_for(HookEvent::PreToolUse))
        {
            let pre = hooks.run_pre_tool_use(
                &self.root,
                &PreToolUseInput {
                    call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    tool_input: call.input.clone(),
                },
            );
            match pre.decision {
                PreToolDecision::Deny => {
                    let detail = pre
                        .reason
                        .unwrap_or_else(|| "blocked by PreToolUse hook".into());
                    return ToolOutcome::error(
                        &call.id,
                        &call.name,
                        format!(
                            "error: tool {:?} denied by PreToolUse hook: {detail}",
                            call.name
                        ),
                    );
                }
                PreToolDecision::Ask | PreToolDecision::ForceAsk => {
                    let detail = pre
                        .reason
                        .unwrap_or_else(|| "interactive approval required".into());
                    return ToolOutcome::error(
                        &call.id,
                        &call.name,
                        format!(
                            "error: tool {:?} requires confirmation ({}): {detail}",
                            call.name, pre.decision
                        ),
                    );
                }
                PreToolDecision::Allow => {
                    if pre.overwritten {
                        Cow::Owned(pre.effective_input)
                    } else {
                        Cow::Borrowed(&call.input)
                    }
                }
            }
        } else {
            Cow::Borrowed(&call.input)
        };
        let input_ref = effective_input.as_ref();

        let result: Result<(String, bool, Vec<ImagePart>)> = match call.name.as_str() {
            "read" => self.read(input_ref).map(|(c, e)| (c, e, Vec::new())),
            "search" => self.search(input_ref).map(|(c, e)| (c, e, Vec::new())),
            "write" => self.write(input_ref).map(|(c, e)| (c, e, Vec::new())),
            "edit" => self.edit(input_ref).map(|(c, e)| (c, e, Vec::new())),
            "bash" => self.bash(input_ref).map(|(c, e)| (c, e, Vec::new())),
            "dispatch" => self.dispatch(input_ref),
            "list_skills" => self.list_skills(input_ref),
            "load_skill" => self.load_skill(input_ref),
            "mcp_search_tools" => self.mcp_search_tools(input_ref),
            "mcp_call" => self.mcp_call(input_ref),
            "edelweiss_verify" => self
                .edelweiss_verify(input_ref)
                .map(|(c, e)| (c, e, Vec::new())),
            "read_handle" => self.read_handle(input_ref),
            "agent_message" => self
                .agent_message(input_ref)
                .map(|(c, e)| (c, e, Vec::new())),
            "webfetch" => self.webfetch(input_ref).map(|(c, e)| (c, e, Vec::new())),
            "ask_user" => self.ask_user(input_ref).map(|(c, e)| (c, e, Vec::new())),
            other => {
                if let Some(manifest) = self.plugin_tools.iter().find(|m| m.name == other) {
                    self.execute_plugin_tool(manifest, input_ref)
                } else if let Some(mcp) = self.mcp.as_ref().filter(|mcp| mcp.handles(other)) {
                    mcp.call_tool(other, input_ref.clone())
                        .map(|result| (result.content, result.is_error, result.images))
                } else {
                    Err(RuntimeError::Tool(format!("unknown tool {other:?}")))
                }
            }
        };
        let (content, mut is_error, images) =
            result.unwrap_or_else(|error| (format!("error: {error}"), true, Vec::new()));
        let mut content = match &self.filter {
            Some(filter) => filter.filter(&call.name, &content),
            None => content,
        };
        // PostToolUse lifecycle hook: zero subprocesses when no hook matches.
        if let Some(hooks) = self
            .hooks
            .as_ref()
            .filter(|h| h.has_hooks_for(HookEvent::PostToolUse))
        {
            let post = hooks.run_post_tool_use(
                &self.root,
                &PostToolUseInput {
                    call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    tool_input: input_ref.clone(),
                    tool_result: content.clone(),
                    is_error,
                },
            );
            if let Some(rewritten) = post.overwrite_result {
                content = rewritten;
            }
            if let Some(flag) = post.is_error {
                is_error = flag;
            }
        }
        ToolOutcome {
            call_id: call.id.clone(),
            tool: call.name.clone(),
            content,
            is_error,
            images,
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

    fn ask_user(&self, input: &Value) -> Result<(String, bool)> {
        if self.read_only {
            return Err(RuntimeError::Tool(
                "ask_user is disabled in read-only mode".into(),
            ));
        }
        if !self.allows("ask_user") {
            return Err(RuntimeError::Tool(
                "ask_user is not in the active granted tool list".into(),
            ));
        }
        let req = parse_ask_user_request(input)?;
        let raw_answer = if let Some(handler) = &self.ask_user_handler {
            handler(req)
        } else {
            let mut answers = HashMap::with_capacity(req.questions.len());
            for q in &req.questions {
                let chosen = q
                    .options
                    .iter()
                    .find(|opt| opt.recommended)
                    .or_else(|| q.options.first())
                    .map(|opt| vec![opt.label.clone()])
                    .unwrap_or_default();
                answers.insert(q.id.clone(), chosen);
            }
            AskUserAnswer {
                answers,
                cancelled: false,
                headless_fallback: true,
            }
        };
        let answer = sanitize_ask_user_answer(raw_answer);
        let encoded = serde_json::to_string(&answer)
            .map_err(|e| RuntimeError::Tool(format!("serialize ask_user answer: {e}")))?;
        Ok((encoded, false))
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

    /// Resolve a path for read-only inspection (`read` tool).
    ///
    /// Workspace paths follow [`Self::resolve`]. If a path lies outside the
    /// workspace root and skills are attached, files strictly inside a
    /// discovered skill's canonical directory are also readable so the model
    /// can open bundled global skill docs without widening write containment.
    fn resolve_read(&self, raw: &str) -> Result<PathBuf> {
        match self.resolve(raw) {
            Ok(path) => Ok(path),
            Err(workspace_err) => {
                let Some(load) = self.skills.as_ref() else {
                    return Err(workspace_err);
                };
                let requested = Path::new(raw);
                if !requested.is_absolute() {
                    return Err(workspace_err);
                }
                let Ok(canonical) = std::fs::canonicalize(requested) else {
                    return Err(workspace_err);
                };
                let registry = load();
                let allowed = registry
                    .skill_root_dirs()
                    .iter()
                    .any(|skill_root| canonical.starts_with(skill_root))
                    || registry.skills().iter().any(|skill| {
                        if skill.is_flat_file() || skill.is_external_symlink {
                            std::fs::canonicalize(&skill.path).is_ok_and(|p| p == canonical)
                        } else {
                            !skill.root_dir.as_os_str().is_empty()
                                && std::fs::canonicalize(&skill.root_dir)
                                    .is_ok_and(|skill_root| canonical.starts_with(&skill_root))
                        }
                    });
                if allowed {
                    Ok(canonical)
                } else {
                    Err(workspace_err)
                }
            }
        }
    }

    fn read(&self, input: &Value) -> Result<(String, bool)> {
        let raw_path = required_str(input, "path")?;
        if let Some(rest) = raw_path.strip_prefix("atlas://") {
            return self.read_atlas_uri(rest);
        }
        if let Some(rest) = raw_path.strip_prefix("lsp://") {
            return self.read_lsp_uri(rest);
        }
        if let Some(rest) = raw_path.strip_prefix("session://") {
            return self.read_session_uri(rest);
        }
        if let Some(rest) = raw_path.strip_prefix("memory://") {
            return self.read_memory_uri(rest);
        }
        if let Some(rest) = raw_path.strip_prefix("conflict://") {
            return self.read_conflict_uri(rest);
        }
        if let Some(rest) = raw_path.strip_prefix("issue://") {
            return self.read_github_uri(false, rest);
        }
        if let Some(rest) = raw_path.strip_prefix("pr://") {
            return self.read_github_uri(true, rest);
        }
        if raw_path.contains("://") {
            return Err(RuntimeError::Tool(format!(
                "unsupported URI scheme in path: {}",
                crate::advisor::sanitize_single_line(raw_path, 128)
            )));
        }
        let path = self.resolve_read(raw_path)?;
        let metadata = std::fs::metadata(&path)?;
        let start = optional_u64(input, "start_line")?.unwrap_or(1).max(1) as usize;
        let end = optional_u64(input, "end_line")?;
        if metadata.is_dir() {
            return self.read_directory(&path, start, end.map(|v| v as usize));
        }
        if metadata.len() > MAX_READ_BYTES {
            return Err(RuntimeError::Tool(format!(
                "{} is {} bytes; the read tool is capped at {} bytes — inspect it in slices with bash",
                display_relative(&self.root, &path),
                metadata.len(),
                MAX_READ_BYTES
            )));
        }
        let bytes = std::fs::read(&path)?;
        let text = String::from_utf8(bytes)
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned());
        let use_hashlines = optional_bool(input, "hashlines")?.unwrap_or(self.hashlines);
        let selected = if use_hashlines {
            crate::hashline::format_hashlines(&text, start, end.map(|v| v as usize))
        } else if start > 1 || end.is_some() {
            let lines: Vec<&str> = text.lines().collect();
            let from = start.saturating_sub(1).min(lines.len());
            let to = end
                .map(|value| value as usize)
                .unwrap_or(lines.len())
                .max(from)
                .min(lines.len());
            lines[from..to].join("\n")
        } else {
            text
        };
        Ok((truncate_output(selected), false))
    }

    fn read_directory(
        &self,
        dir: &Path,
        start_line: usize,
        end_line: Option<usize>,
    ) -> Result<(String, bool)> {
        const MAX_DIR_ENTRIES: usize = 200;

        let mut rules = load_gitignore_rules(&self.root, "");
        if let Ok(rel_dir) = dir.strip_prefix(&self.root) {
            let mut cur = self.root.clone();
            let mut rel_acc = String::new();
            for comp in rel_dir.components() {
                if let Component::Normal(os) = comp {
                    cur.push(os);
                    if !rel_acc.is_empty() {
                        rel_acc.push('/');
                    }
                    rel_acc.push_str(&os.to_string_lossy());
                    rules.extend(load_gitignore_rules(&cur, &rel_acc));
                }
            }
        } else {
            rules.extend(load_gitignore_rules(dir, ""));
        }

        let dir_canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        let containment_root = if dir_canonical.starts_with(&self.root) {
            &self.root
        } else {
            &dir_canonical
        };

        let mut dirs: Vec<String> = Vec::new();
        let mut files: Vec<(String, u64)> = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let Ok(entry) = entry else {
                continue;
            };
            let entry_path = entry.path();
            let Ok(sym_meta) = std::fs::symlink_metadata(&entry_path) else {
                continue;
            };
            let (is_dir, file_len) = if sym_meta.file_type().is_symlink() {
                let Ok(canonical) = std::fs::canonicalize(&entry_path) else {
                    continue;
                };
                if !canonical.starts_with(containment_root) {
                    continue;
                }
                let Ok(target_meta) = std::fs::metadata(&canonical) else {
                    continue;
                };
                (target_meta.is_dir(), target_meta.len())
            } else {
                (sym_meta.is_dir(), sym_meta.len())
            };
            let Some(name) = entry_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if is_dir && is_default_ignored_dir(name) {
                continue;
            }
            let rel = normalize_rel_slashes(&self.root, &entry_path);
            if is_ignored_by_rules(&rules, &rel, is_dir) {
                continue;
            }
            if is_dir {
                dirs.push(format!("{name}/"));
            } else {
                files.push((name.to_string(), file_len));
            }
        }
        dirs.sort();
        files.sort_by(|a, b| a.0.cmp(&b.0));

        let mut entries: Vec<String> = Vec::with_capacity(dirs.len() + files.len());
        entries.extend(dirs);
        for (name, len) in files {
            entries.push(format!("{name} ({})", format_compact_bytes(len)));
        }

        let from = start_line.max(1).saturating_sub(1).min(entries.len());
        let to = end_line
            .unwrap_or(entries.len())
            .max(from)
            .min(entries.len());
        let slice = &entries[from..to];
        let shown = slice.len().min(MAX_DIR_ENTRIES);
        let mut out = slice[..shown].join("\n");
        if slice.len() > shown {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!(
                "... ({} more entries omitted)",
                slice.len() - shown
            ));
        }
        Ok((truncate_output(out), false))
    }

    fn search(&self, input: &Value) -> Result<(String, bool)> {
        const MAX_SEARCH_FILES: usize = 20_000;
        const MAX_SEARCH_FILE_BYTES: u64 = 2 * 1024 * 1024;
        const MAX_MATCH_LINE_CHARS: usize = 300;

        let raw_path = input
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(".");
        if let Some(rest) = raw_path.strip_prefix("session://") {
            return self.search_session_uri(rest, input);
        }
        if let Some(rest) = raw_path.strip_prefix("memory://") {
            return self.search_memory_uri(rest, input);
        }
        let target = self.resolve(raw_path)?;
        if !target.exists() {
            return Err(RuntimeError::Tool(format!(
                "search path does not exist: {}",
                display_relative(&self.root, &target)
            )));
        }

        let pattern = match input.get("pattern") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
            Some(Value::String(_)) => None,
            Some(_) => {
                return Err(RuntimeError::Tool("`pattern` must be a string".into()));
            }
        };
        let glob_filter = match input.get("glob") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim()),
            Some(Value::String(_)) => None,
            Some(_) => {
                return Err(RuntimeError::Tool("`glob` must be a string".into()));
            }
        };
        let case_insensitive = optional_bool(input, "case_insensitive")?.unwrap_or(false);
        let use_regex = optional_bool(input, "regex")?.unwrap_or(false);
        let context = optional_u64(input, "context")?.unwrap_or(0).min(5) as usize;
        let use_hashlines = optional_bool(input, "hashlines")?.unwrap_or(self.hashlines);
        let max_results = optional_u64(input, "max_results")?
            .unwrap_or(80)
            .clamp(1, 500) as usize;

        let mut files: Vec<(String, PathBuf)> = Vec::new();
        if target.is_file() {
            let rel = normalize_rel_slashes(&self.root, &target);
            if glob_filter.is_none_or(|g| matches_search_glob(g, &rel)) {
                files.push((rel, target));
            }
        } else {
            let mut root_rules = load_gitignore_rules(&self.root, "");
            if target != self.root {
                let rel_target = normalize_rel_slashes(&self.root, &target);
                root_rules.extend(load_gitignore_rules(&target, &rel_target));
            }
            collect_search_files(
                &self.root,
                &target,
                &root_rules,
                glob_filter,
                MAX_SEARCH_FILES,
                &mut files,
            );
            files.sort_by(|a, b| a.0.cmp(&b.0));
        }

        // File-list / glob mode when no content pattern is given.
        let Some(needle_raw) = pattern else {
            let total = files.len();
            let shown = total.min(max_results);
            let mut out = files
                .iter()
                .take(shown)
                .map(|(rel, _)| rel.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if total > shown {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&format!("... ({} more files omitted)", total - shown));
            }
            return Ok((truncate_output(out), false));
        };

        let compiled_regex = if use_regex {
            // Validate the raw pattern before wrapping in `(?i:...)` so
            // unbalanced parens like `foo)bar` fail cleanly.
            let raw_re = crate::hooks::Regex::new(needle_raw).map_err(|err| {
                RuntimeError::Tool(format!("invalid regex {needle_raw:?}: {err}"))
            })?;
            if case_insensitive {
                let effective = format!("(?i:{needle_raw})");
                Some(crate::hooks::Regex::new(&effective).map_err(|err| {
                    RuntimeError::Tool(format!("invalid regex {needle_raw:?}: {err}"))
                })?)
            } else {
                Some(raw_re)
            }
        } else {
            None
        };

        let needle_lower = if !use_regex && case_insensitive {
            Some(needle_raw.to_lowercase())
        } else {
            None
        };

        let regex_ref = compiled_regex.as_ref();
        let needle_lower_ref = needle_lower.as_deref();

        let format_line = |rel: &str, line_no: usize, raw_line: &str, is_match: bool| -> String {
            let clean = raw_line.trim_end_matches('\r');
            let snippet = truncate_chars(clean, MAX_MATCH_LINE_CHARS);
            let sep = if is_match { ':' } else { '-' };
            if use_hashlines {
                let h = crate::hashline::compute_line_hash(clean);
                format!(
                    "{rel}{sep}{line_no}#{}{}|{snippet}",
                    h[0] as char, h[1] as char
                )
            } else {
                format!("{rel}{sep}{line_no}{sep}{snippet}")
            }
        };

        let scan_file = |(rel, path): &(String, PathBuf),
                         match_limit: usize,
                         scratch: &mut Option<crate::hooks::RegexScratch>|
         -> (Vec<(usize, Vec<String>)>, bool) {
            let Ok(meta) = std::fs::metadata(path) else {
                return (Vec::new(), false);
            };
            if !meta.is_file() || meta.len() > MAX_SEARCH_FILE_BYTES {
                return (Vec::new(), false);
            }
            let Ok(bytes) = std::fs::read(path) else {
                return (Vec::new(), false);
            };
            let probe = &bytes[..bytes.len().min(8192)];
            if probe.contains(&0) {
                return (Vec::new(), false);
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                return (Vec::new(), false);
            };
            let line_matches =
                |line: &str, scratch: &mut Option<crate::hooks::RegexScratch>| -> bool {
                    if let Some(re) = regex_ref {
                        if let Some(sc) = scratch.as_mut() {
                            re.is_match_with_scratch(line, sc)
                        } else {
                            re.is_match(line)
                        }
                    } else if let Some(lower) = needle_lower_ref {
                        line.to_lowercase().contains(lower)
                    } else {
                        line.contains(needle_raw)
                    }
                };

            if context == 0 {
                let mut hits = Vec::new();
                let mut file_truncated = false;
                for (idx, line) in text.lines().enumerate() {
                    if line_matches(line, scratch) {
                        if hits.len() >= match_limit {
                            file_truncated = true;
                            break;
                        }
                        hits.push((1usize, vec![format_line(rel, idx + 1, line, true)]));
                    }
                }
                return (hits, file_truncated);
            }

            let lines: Vec<&str> = text.lines().collect();
            if lines.is_empty() {
                return (Vec::new(), false);
            }
            let mut matched_indices: Vec<usize> = Vec::new();
            let mut file_truncated = false;
            for (idx, line) in lines.iter().enumerate() {
                if line_matches(line, scratch) {
                    if matched_indices.len() >= match_limit {
                        file_truncated = true;
                        break;
                    }
                    matched_indices.push(idx);
                }
            }
            if matched_indices.is_empty() {
                return (Vec::new(), file_truncated);
            }

            let mut hunks: Vec<(usize, usize, usize)> = Vec::new();
            for &idx in &matched_indices {
                let lo = idx.saturating_sub(context);
                let hi = idx.saturating_add(context).min(lines.len() - 1);
                if let Some(last) = hunks.last_mut() {
                    if lo <= last.1.saturating_add(1) {
                        last.1 = last.1.max(hi);
                        last.2 += 1;
                        continue;
                    }
                }
                hunks.push((lo, hi, 1));
            }

            let mut out = Vec::with_capacity(hunks.len());
            for (hunk_idx, (lo, hi, match_count)) in hunks.into_iter().enumerate() {
                let mut rendered = Vec::with_capacity(hi - lo + 2);
                if hunk_idx > 0 {
                    rendered.push("--".to_string());
                }
                for (i, line) in lines.iter().enumerate().take(hi + 1).skip(lo) {
                    let is_match = matched_indices.binary_search(&i).is_ok();
                    rendered.push(format_line(rel, i + 1, line, is_match));
                }
                out.push((match_count, rendered));
            }
            (out, file_truncated)
        };

        let mut all_lines: Vec<String> = Vec::new();
        let mut match_total = 0usize;
        let mut truncated = false;

        if files.len() >= 32 {
            let workers = std::thread::available_parallelism()
                .map(|n| n.get().clamp(2, 4))
                .unwrap_or(2);
            let chunk_size = files.len().div_ceil(workers);
            type ChunkFileResult = (usize, Vec<(usize, Vec<String>)>, bool);
            let per_chunk: Vec<Vec<ChunkFileResult>> = std::thread::scope(|scope| {
                let mut handles = Vec::new();
                for (chunk_idx, chunk) in files.chunks(chunk_size).enumerate() {
                    let base_idx = chunk_idx * chunk_size;
                    handles.push(scope.spawn(move || {
                        let mut scratch = regex_ref.map(|r| r.new_scratch());
                        let mut local = Vec::new();
                        let mut local_matches = 0usize;
                        for (offset, entry) in chunk.iter().enumerate() {
                            let rem = max_results.saturating_sub(local_matches);
                            let (hits, file_trunc) = scan_file(entry, rem, &mut scratch);
                            let count: usize = hits.iter().map(|(c, _)| *c).sum();
                            if count > 0 || file_trunc {
                                local_matches += count;
                                local.push((base_idx + offset, hits, file_trunc));
                            }
                            if file_trunc {
                                break;
                            }
                        }
                        local
                    }));
                }
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_default())
                    .collect()
            });
            let mut merge_scratch = regex_ref.map(|r| r.new_scratch());
            for chunk_hits in per_chunk {
                for (entry_idx, file_hits, file_trunc) in chunk_hits {
                    let file_count: usize = file_hits.iter().map(|(c, _)| *c).sum();
                    if match_total >= max_results {
                        if file_count > 0 || file_trunc {
                            truncated = true;
                            break;
                        }
                        continue;
                    }
                    let remaining = max_results - match_total;
                    if file_count > remaining {
                        let (bounded_hits, _) =
                            scan_file(&files[entry_idx], remaining, &mut merge_scratch);
                        for (count, lines_out) in bounded_hits {
                            match_total += count;
                            all_lines.extend(lines_out);
                        }
                        truncated = true;
                        break;
                    }
                    for (count, lines_out) in file_hits {
                        match_total += count;
                        all_lines.extend(lines_out);
                    }
                    if file_trunc {
                        truncated = true;
                        break;
                    }
                }
                if truncated {
                    break;
                }
            }
        } else {
            let mut scratch = regex_ref.map(|r| r.new_scratch());
            for entry in &files {
                let remaining = max_results.saturating_sub(match_total);
                let (file_hits, file_trunc) = scan_file(entry, remaining, &mut scratch);
                for (count, lines_out) in file_hits {
                    match_total += count;
                    all_lines.extend(lines_out);
                }
                if file_trunc {
                    truncated = true;
                    break;
                }
            }
        }

        let mut out = all_lines.join("\n");
        if truncated {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!(
                "... (truncated at {max_results} matches across {} files)",
                files.len()
            ));
        }
        Ok((truncate_output(out), false))
    }

    fn write(&self, input: &Value) -> Result<(String, bool)> {
        if self.read_only {
            return Err(RuntimeError::Tool(
                "write is disabled in read-only mode".into(),
            ));
        }
        let raw_path = required_str(input, "path")?;
        let content = required_str(input, "content")?;
        if let Some(rest) = raw_path.strip_prefix("conflict://") {
            return self.write_conflict_uri(rest, content);
        }
        if raw_path.contains("://") {
            return Err(RuntimeError::Tool(format!(
                "unsupported URI scheme in write path: {}",
                crate::advisor::sanitize_single_line(raw_path, 128)
            )));
        }
        let path = self.resolve(raw_path)?;
        self.reject_symlink_target(&path)?;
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
        let rel = display_relative(&self.root, &path);
        let receipt = format!(
            "wrote {} bytes to {} (sha256:{})",
            content.len(),
            rel,
            sha256_hex(content.as_bytes())
        );
        Ok((
            self.append_lsp_diagnostics(&path, &rel, content, receipt),
            false,
        ))
    }

    fn scan_conflicts(&self) -> Result<Vec<ConflictHunk>> {
        let mut candidates: Vec<(String, PathBuf)> = Vec::new();
        let mut from_git_index = false;
        // Prefer git's unmerged index list when inside a git repo, with
        // hardened flags, stripped sensitive env, process-group isolation,
        // and a bounded 5 s wall-clock timeout.
        let mut cmd = std::process::Command::new("git");
        cmd.args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.quotepath=false",
        ])
        .arg("-C")
        .arg(&self.root)
        .args(["diff", "--name-only", "--diff-filter=U", "--relative", "-z"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
        crate::hooks::strip_sensitive_env(&mut cmd);
        crate::hooks::spawn_in_own_process_group(&mut cmd);
        if let Ok(mut child) = cmd.spawn() {
            let stdout_handle = child.stdout.take().map(|mut out| {
                std::thread::spawn(move || {
                    let mut buf = Vec::new();
                    let _ = out.read_to_end(&mut buf);
                    buf
                })
            });
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut exited = None;
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        exited = Some(status);
                        break;
                    }
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    _ => {
                        let _ = crate::hooks::kill_process_tree(&mut child);
                        break;
                    }
                }
            }
            let stdout_bytes = stdout_handle
                .and_then(|h| h.join().ok())
                .unwrap_or_default();
            if exited.is_some_and(|st| st.success()) {
                for raw_entry in stdout_bytes.split(|&b| b == 0) {
                    if raw_entry.is_empty() {
                        continue;
                    }
                    let rel = String::from_utf8_lossy(raw_entry);
                    let rel = rel.as_ref();
                    if rel.is_empty() {
                        continue;
                    }
                    if let Ok(path) = self.resolve(rel) {
                        if self.reject_symlink_target(&path).is_ok() && path.is_file() {
                            candidates.push((rel.replace('\\', "/"), path));
                        }
                    }
                }
                candidates.sort_by(|a, b| a.0.cmp(&b.0));
                candidates.dedup_by(|a, b| a.0 == b.0);
                if !candidates.is_empty() {
                    from_git_index = true;
                }
            }
        }
        // Fallback: scan non-ignored workspace text files when git reports no unmerged paths.
        if candidates.is_empty() {
            const MAX_CONFLICT_SCAN_FILES: usize = 5_000;
            let root_rules = load_gitignore_rules(&self.root, "");
            collect_search_files(
                &self.root,
                &self.root,
                &root_rules,
                None,
                MAX_CONFLICT_SCAN_FILES,
                &mut candidates,
            );
            candidates.sort_by(|a, b| a.0.cmp(&b.0));
        }

        let mut hunks = Vec::new();
        for (rel, path) in candidates {
            if self.reject_symlink_target(&path).is_err() {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() || meta.len() > MAX_READ_BYTES {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            if bytes.contains(&0) || (!from_git_index && !bytes.windows(7).any(|w| w == b"<<<<<<<"))
            {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&bytes) else {
                continue;
            };
            parse_conflict_hunks(&rel, &path, text, from_git_index, &mut hunks)?;
        }
        Ok(hunks)
    }

    fn read_conflict_uri(&self, rest: &str) -> Result<(String, bool)> {
        let trimmed = rest.trim().trim_matches('/');
        let conflicts = self.scan_conflicts()?;
        if trimmed.is_empty() {
            if conflicts.is_empty() {
                return Ok(("No merge conflicts found.".to_string(), false));
            }
            let mut out = String::new();
            for (idx, hunk) in conflicts.iter().enumerate() {
                let n = idx + 1;
                let ours_lines = count_conflict_lines(&hunk.ours_raw);
                let theirs_lines = count_conflict_lines(&hunk.theirs_raw);
                let base_part = hunk
                    .base_raw
                    .as_deref()
                    .map(|b| format!(", base({} lines)", count_conflict_lines(b)))
                    .unwrap_or_default();
                let ours_lbl = if hunk.ours_label.is_empty() {
                    "ours"
                } else {
                    hunk.ours_label.as_str()
                };
                let theirs_lbl = if hunk.theirs_label.is_empty() {
                    "theirs"
                } else {
                    hunk.theirs_label.as_str()
                };
                out.push_str(&format!(
                    "conflict://{n}  {}:{}-{}  ours({ours_lines} lines, {ours_lbl}){base_part} vs theirs({theirs_lines} lines, {theirs_lbl})\n",
                    hunk.rel_path, hunk.start_line, hunk.end_line
                ));
            }
            return Ok((truncate_output(out.trim_end().to_string()), false));
        }

        let n: usize = trimmed.parse().map_err(|_| {
            RuntimeError::Tool(format!(
                "invalid conflict URI `conflict://{rest}`; expected `conflict://` or `conflict://<N>` (1-based)"
            ))
        })?;
        if n == 0 || n > conflicts.len() {
            return Err(RuntimeError::Tool(format!(
                "conflict://{n} not found ({} conflict(s) detected)",
                conflicts.len()
            )));
        }
        let hunk = &conflicts[n - 1];
        let mut out = format!(
            "conflict://{n} ({}:{}-{})\n",
            hunk.rel_path, hunk.start_line, hunk.end_line
        );
        out.push_str(&format!(
            "\n--- @ours{} ---\n{}",
            if hunk.ours_label.is_empty() {
                String::new()
            } else {
                format!(" ({})", hunk.ours_label)
            },
            hunk.ours_raw
        ));
        if !out.ends_with('\n') {
            out.push('\n');
        }
        if let Some(base_raw) = &hunk.base_raw {
            out.push_str(&format!(
                "\n--- @base{} ---\n{}",
                hunk.base_label
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|l| format!(" ({l})"))
                    .unwrap_or_default(),
                base_raw
            ));
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
        out.push_str(&format!(
            "\n--- @theirs{} ---\n{}",
            if hunk.theirs_label.is_empty() {
                String::new()
            } else {
                format!(" ({})", hunk.theirs_label)
            },
            hunk.theirs_raw
        ));
        Ok((
            truncate_output(out.trim_end_matches('\n').to_string()),
            false,
        ))
    }

    fn write_conflict_uri(&self, rest: &str, content: &str) -> Result<(String, bool)> {
        let trimmed = rest.trim().trim_matches('/');
        let n: usize = trimmed.parse().map_err(|_| {
            RuntimeError::Tool(format!(
                "invalid conflict URI `conflict://{rest}`; expected `conflict://<N>` (1-based)"
            ))
        })?;
        let conflicts = self.scan_conflicts()?;
        if n == 0 || n > conflicts.len() {
            return Err(RuntimeError::Tool(format!(
                "conflict://{n} not found ({} conflict(s) detected)",
                conflicts.len()
            )));
        }
        let hunk = &conflicts[n - 1];
        let path = self.resolve(&hunk.rel_path)?;
        self.reject_symlink_target(&path)?;
        if let Some(parent) = path.parent() {
            if let Ok(canonical) = std::fs::canonicalize(parent) {
                if !canonical.starts_with(&self.root) {
                    return Err(RuntimeError::Tool(
                        "conflict path resolves outside the workspace root".into(),
                    ));
                }
            }
        }
        let raw_text = std::fs::read_to_string(&path)?;
        if hunk.byte_end > raw_text.len() || hunk.byte_start > hunk.byte_end {
            return Err(RuntimeError::Tool(format!(
                "conflict://{n} is stale; re-read `conflict://` before resolving"
            )));
        }

        let (replacement, mode_label): (String, &str) = match content.trim() {
            "@ours" => (hunk.ours_raw.clone(), "@ours"),
            "@theirs" => (hunk.theirs_raw.clone(), "@theirs"),
            "@base" => match &hunk.base_raw {
                Some(base) => (base.clone(), "@base"),
                None => {
                    return Err(RuntimeError::Tool(format!(
                        "conflict://{n} has no diff3 @base section"
                    )));
                }
            },
            _ => {
                let eol = if hunk.uses_crlf { "\r\n" } else { "\n" };
                let normalized_lf = content.replace("\r\n", "\n");
                let mut custom = if hunk.uses_crlf {
                    normalized_lf.replace('\n', "\r\n")
                } else {
                    normalized_lf
                };
                if hunk.ends_with_newline && !custom.is_empty() && !custom.ends_with('\n') {
                    custom.push_str(eol);
                }
                (custom, "custom")
            }
        };

        let mut updated = String::with_capacity(
            raw_text.len() - (hunk.byte_end - hunk.byte_start) + replacement.len(),
        );
        updated.push_str(&raw_text[..hunk.byte_start]);
        updated.push_str(&replacement);
        updated.push_str(&raw_text[hunk.byte_end..]);

        // Atomic write via sibling temp file (create_new) + preserved permissions + rename.
        let existing_perms = std::fs::metadata(&path)?.permissions();
        let parent = path.parent().unwrap_or(&self.root);
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("conflict");
        let pid = std::process::id();
        let mut tmp_path = None;
        let mut tmp_file = None;
        for attempt in 0..8u32 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let candidate = parent.join(format!(
                ".{file_name}.morpheus-conflict-{pid}-{nanos}-{attempt}.tmp"
            ));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(file) => {
                    tmp_path = Some(candidate);
                    tmp_file = Some(file);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        let (tmp_path, mut tmp_file) = match (tmp_path, tmp_file) {
            (Some(p), Some(f)) => (p, f),
            _ => {
                return Err(RuntimeError::Tool(
                    "failed to allocate temporary file for conflict resolution".into(),
                ));
            }
        };
        let write_res = (|| -> std::io::Result<()> {
            use std::io::Write as _;
            tmp_file.write_all(updated.as_bytes())?;
            tmp_file.set_permissions(existing_perms)?;
            drop(tmp_file);
            Ok(())
        })();
        if let Err(err) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err.into());
        }
        self.reject_symlink_target(&path)?;
        if let Err(err) = std::fs::rename(&tmp_path, &path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err.into());
        }
        Ok((
            format!(
                "resolved conflict://{n} in {} ({}:{}-{}) using {mode_label} (sha256:{})",
                hunk.rel_path,
                hunk.rel_path,
                hunk.start_line,
                hunk.end_line,
                sha256_hex(updated.as_bytes())
            ),
            false,
        ))
    }

    fn read_session_uri(&self, rest: &str) -> Result<(String, bool)> {
        let (path_raw, params) = parse_session_uri_query(rest);
        let path_part = path_raw.trim().trim_matches('/');
        let scope_all =
            query_param(&params, "scope").is_some_and(|v| v.eq_ignore_ascii_case("all"));
        let state_dir = self.memory.root();
        let host = self.dispatch_host.unwrap_or("local");
        let home = self.session_home.as_deref();

        if path_part.is_empty() {
            let harness = query_param(&params, "harness");
            let since = match query_param(&params, "since").map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) => Some(
                    crate::sessions::parse_since_unix_ms(raw, crate::now_unix_ms()).ok_or_else(
                        || {
                            RuntimeError::Tool(format!(
                                "invalid `since` parameter `{raw}` (expected duration like 7d, 24h, 2w, 30m, 60s or YYYY-MM-DD)"
                            ))
                        },
                    )?,
                ),
                None => None,
            };
            let limit = query_param(&params, "limit")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(15);
            let include_children = query_param(&params, "children").is_some_and(is_uri_truthy);
            let scope = if scope_all {
                crate::session_recall::RecallScope::AllRepos
            } else {
                crate::session_recall::RecallScope::CurrentRepo(self.root.clone())
            };
            let summaries = crate::session_recall::list_sessions_summary(
                state_dir,
                host,
                home,
                &scope,
                harness,
                since,
                include_children,
                limit,
            )?;
            let text = crate::session_recall::format_sessions_summary(&summaries, scope_all);
            return Ok((truncate_output(text), false));
        }

        if let Some((session_ref, range_raw)) = path_part.rsplit_once("/turns/") {
            let (from_turn, to_turn) = parse_session_turn_range(range_raw)?;
            let include_tools = query_param(&params, "tools").is_some_and(is_uri_truthy);
            let include_thought = query_param(&params, "thought").is_some_and(is_uri_truthy);
            let max_chars = query_param(&params, "max_chars")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            let view = crate::session_recall::get_session_turns(
                state_dir,
                host,
                home,
                &self.root,
                scope_all,
                session_ref,
                from_turn,
                to_turn,
                include_tools,
                include_thought,
                max_chars,
            )?;
            return Ok((truncate_output(view.format_text()), false));
        }

        let session_ref = path_part.strip_suffix("/sketch").unwrap_or(path_part);
        let max_chars = query_param(&params, "max_chars")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let sketch = crate::session_recall::sketch_session(
            state_dir,
            host,
            home,
            &self.root,
            scope_all,
            session_ref,
            max_chars,
        )?;
        Ok((truncate_output(sketch.format_text()), false))
    }

    fn search_session_uri(&self, rest: &str, input: &Value) -> Result<(String, bool)> {
        let (path_raw, params) = parse_session_uri_query(rest);
        let path_part = path_raw.trim().trim_matches('/');
        let scope_all =
            query_param(&params, "scope").is_some_and(|v| v.eq_ignore_ascii_case("all"));
        let state_dir = self.memory.root();
        let host = self.dispatch_host.unwrap_or("local");
        let home = self.session_home.as_deref();

        let pattern = match input.get("pattern") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim()),
            Some(Value::String(_)) => None,
            Some(_) => {
                return Err(RuntimeError::Tool("`pattern` must be a string".into()));
            }
        };
        let input_max = optional_u64(input, "max_results")?.map(|v| v as usize);

        if path_part.is_empty() {
            let harness = query_param(&params, "harness").map(str::to_string);
            let since = match query_param(&params, "since").map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) => Some(
                    crate::sessions::parse_since_unix_ms(raw, crate::now_unix_ms()).ok_or_else(
                        || {
                            RuntimeError::Tool(format!(
                                "invalid `since` parameter `{raw}` (expected duration like 7d, 24h, 2w, 30m, 60s or YYYY-MM-DD)"
                            ))
                        },
                    )?,
                ),
                None => None,
            };
            let include_children = query_param(&params, "children").is_some_and(is_uri_truthy);
            let scope = if scope_all {
                crate::session_recall::RecallScope::AllRepos
            } else {
                crate::session_recall::RecallScope::CurrentRepo(self.root.clone())
            };
            let Some(query) = pattern else {
                let limit = query_param(&params, "limit")
                    .and_then(|v| v.parse::<usize>().ok())
                    .or(input_max)
                    .unwrap_or(15);
                let summaries = crate::session_recall::list_sessions_summary(
                    state_dir,
                    host,
                    home,
                    &scope,
                    harness.as_deref(),
                    since,
                    include_children,
                    limit,
                )?;
                let text = crate::session_recall::format_sessions_summary(&summaries, scope_all);
                return Ok((truncate_output(text), false));
            };
            let limit = query_param(&params, "limit")
                .and_then(|v| v.parse::<usize>().ok())
                .or(input_max)
                .unwrap_or(8);
            let oneline = query_param(&params, "oneline").is_some_and(is_uri_truthy);
            let use_in_memory = self.read_only && {
                let state_canon =
                    std::fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
                let root_canon =
                    std::fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
                state_canon == root_canon || state_canon.starts_with(&root_canon)
            };
            let opts = crate::session_recall::RecallOptions {
                query: query.to_string(),
                scope,
                harness,
                since_unix_ms: since,
                include_children,
                limit,
            };
            let resp = if use_in_memory {
                crate::session_recall::recall_sessions_in_memory(state_dir, host, home, &opts)?
            } else {
                crate::session_recall::recall_sessions(state_dir, host, home, &opts)?
            };
            let text = if oneline {
                resp.format_oneline()
            } else {
                resp.format_full()
            };
            return Ok((truncate_output(text), false));
        }

        let Some(query) = pattern else {
            return Err(RuntimeError::Tool(
                "scanning `session://<ref>` requires a non-empty `pattern`".into(),
            ));
        };
        let is_regex = query_param(&params, "regex").is_some_and(is_uri_truthy)
            || optional_bool(input, "regex")?.unwrap_or(false);
        let limit = query_param(&params, "limit")
            .and_then(|v| v.parse::<usize>().ok())
            .or(input_max)
            .unwrap_or(40);
        let result = crate::session_recall::scan_session(
            state_dir, host, home, &self.root, scope_all, path_part, query, is_regex, limit,
        )?;
        Ok((truncate_output(result.format_text()), false))
    }

    fn read_memory_uri(&self, rest: &str) -> Result<(String, bool)> {
        use morpheus_core::memory::{is_valid_at, ClaimStatus, MemoryAuthority};
        use std::fmt::Write as _;

        let (path_raw, params) = parse_session_uri_query(rest);
        let path_part = path_raw.trim().trim_matches('/');
        let ws_id = crate::memory_v2::resolve_workspace_identity(&self.root);

        if path_part.is_empty() || path_part.eq_ignore_ascii_case("status") {
            let compat = self.memory.store_compat_status()?;
            let cards = self.memory.list_cards().unwrap_or_default();
            let replayed = self.memory.replay_claims_log()?;
            let mut active = 0usize;
            let mut contested = 0usize;
            let mut superseded = 0usize;
            let mut forgotten = 0usize;
            let mut stale_anchors = 0usize;
            for claim in replayed.claims.values() {
                match claim.kernel.status {
                    ClaimStatus::Active => active += 1,
                    ClaimStatus::Contested => contested += 1,
                    ClaimStatus::Superseded { .. } => superseded += 1,
                    ClaimStatus::Forgotten { .. } => forgotten += 1,
                }
                if matches!(
                    claim.kernel.status,
                    ClaimStatus::Active | ClaimStatus::Contested
                ) && matches!(&claim.scope, crate::memory_v2::ClaimScope::Workspace(ws) if ws == &ws_id.workspace_id)
                {
                    stale_anchors +=
                        crate::memory_v2::check_anchors_staleness(&self.root, &claim.anchors).len();
                }
            }
            let op_peer = self
                .memory
                .read_operator_peer_card()
                .ok()
                .flatten()
                .is_some();
            let ws_peer = self
                .memory
                .read_workspace_peer_card(&self.root)
                .ok()
                .flatten()
                .is_some();
            let mut out = String::new();
            let _ = writeln!(out, "Memory Store Status (memory://status)");
            let _ = writeln!(
                out,
                "store_version: {} (min_reader_version: {}, manifest_present: {})",
                compat.header.store_version,
                compat.header.min_reader_version,
                compat.manifest_present
            );
            let _ = writeln!(out, "compat_mode: {:?}", compat.mode);
            let _ = writeln!(
                out,
                "workspace_id: {} (git={})",
                ws_id.workspace_id, ws_id.is_git
            );
            let _ = writeln!(out, "cards: {}", cards.len());
            let _ = writeln!(
                out,
                "claims: {} total ({} active, {} contested, {} superseded, {} forgotten)",
                replayed.claims.len(),
                active,
                contested,
                superseded,
                forgotten
            );
            let _ = writeln!(
                out,
                "peer_cards: operator={}, workspace={}",
                op_peer, ws_peer
            );
            let _ = writeln!(out, "stale_anchors: {}", stale_anchors);
            return Ok((truncate_output(out.trim_end().to_string()), false));
        }

        if path_part.eq_ignore_ascii_case("operator") || path_part.eq_ignore_ascii_case("profile") {
            let peer = self.memory.read_operator_peer_card().ok().flatten();
            let replayed = self.memory.replay_claims_log()?;
            let cards = self.memory.list_cards().unwrap_or_default();
            let mut out = String::from("Operator Profile (memory://operator)\n");
            if let Some(p) = peer {
                out.push_str("\n## Peer Card\n");
                out.push_str(p.body.trim());
                out.push('\n');
            } else {
                out.push_str("\n(no operator peer card yet; run `morpheus memory consolidate` or `/dream`)\n");
            }
            out.push_str("\n## Operator Claims & Notes\n");
            let mut count = 0usize;
            for claim in replayed.claims.values().rev() {
                if !matches!(
                    claim.kernel.status,
                    ClaimStatus::Active | ClaimStatus::Contested
                ) {
                    continue;
                }
                if matches!(claim.scope, crate::memory_v2::ClaimScope::Operator)
                    || (matches!(claim.scope, crate::memory_v2::ClaimScope::Global)
                        && claim.kernel.authority == MemoryAuthority::Operator)
                {
                    let status_badge = if matches!(claim.kernel.status, ClaimStatus::Contested) {
                        ",contested"
                    } else {
                        ""
                    };
                    let _ = writeln!(
                        out,
                        "- #{} [{:?}{status_badge}] {}",
                        claim.kernel.claim_id,
                        claim.kernel.authority,
                        crate::memory::single_line(&claim.summary, 200)
                    );
                    count += 1;
                    if count >= 20 {
                        break;
                    }
                }
            }
            for card in cards
                .iter()
                .filter(|c| crate::memory::sanitize_origin(&c.origin) == "operator")
                .take(15)
            {
                let _ = writeln!(
                    out,
                    "- [card:{}] {} — {}",
                    crate::memory::sanitize_origin(&card.origin),
                    crate::memory::single_line(&card.slug, 100),
                    crate::memory::single_line(&card.summary, 200)
                );
                count += 1;
            }
            if count == 0 {
                out.push_str("(none)\n");
            }
            return Ok((truncate_output(out.trim_end().to_string()), false));
        }

        if path_part.eq_ignore_ascii_case("workspace") {
            let peer = self
                .memory
                .read_workspace_peer_card(&self.root)
                .ok()
                .flatten();
            let replayed = self.memory.replay_claims_log()?;
            let mut out = format!(
                "Workspace Memory (memory://workspace · {})\n",
                ws_id.workspace_id
            );
            if let Some(p) = peer {
                out.push_str("\n## Peer Card\n");
                out.push_str(p.body.trim());
                out.push('\n');
            } else {
                out.push_str("\n(no workspace peer card yet; run `morpheus memory consolidate` or `/dream`)\n");
            }
            out.push_str("\n## Active Workspace Claims\n");
            let mut count = 0usize;
            for claim in replayed.claims.values().rev() {
                if !matches!(
                    claim.kernel.status,
                    ClaimStatus::Active | ClaimStatus::Contested
                ) {
                    continue;
                }
                if !matches!(&claim.scope, crate::memory_v2::ClaimScope::Workspace(ws) if ws == &ws_id.workspace_id)
                {
                    continue;
                }
                let staleness =
                    crate::memory_v2::check_anchors_staleness(&self.root, &claim.anchors);
                let stale_suffix = if staleness.is_empty() {
                    String::new()
                } else {
                    let badges: Vec<String> = staleness
                        .iter()
                        .map(|s| {
                            format!(
                                "[stale: {} {}]",
                                crate::memory::single_line(&s.rel_path, 120),
                                s.reason
                            )
                        })
                        .collect();
                    format!(" {}", badges.join(" "))
                };
                let status_badge = if matches!(claim.kernel.status, ClaimStatus::Contested) {
                    ",contested"
                } else {
                    ""
                };
                let _ = writeln!(
                    out,
                    "- #{} [{:?}{status_badge}] {}{}",
                    claim.kernel.claim_id,
                    claim.kernel.authority,
                    crate::memory::single_line(&claim.summary, 200),
                    stale_suffix
                );
                count += 1;
                if count >= 40 {
                    break;
                }
            }
            if count == 0 {
                out.push_str("(none)\n");
            }
            return Ok((truncate_output(out.trim_end().to_string()), false));
        }

        if let Some(rel_raw) = path_part.strip_prefix("file/") {
            let Some(rel) = crate::memory_v2::normalize_workspace_rel_path(&self.root, rel_raw)
            else {
                return Err(RuntimeError::Tool(
                    "memory://file/<rel_path> requires a valid workspace-relative path".into(),
                ));
            };
            let include_neighbors = query_param(&params, "neighbors").is_some_and(is_uri_truthy);
            let scope_all =
                query_param(&params, "scope").is_some_and(|v| v.eq_ignore_ascii_case("all"));
            let mut target_paths: Vec<String> = vec![rel.clone()];
            if include_neighbors {
                for n in crate::atlas::RepoAtlas::one_hop_neighbors(
                    &self.root,
                    std::slice::from_ref(&rel),
                    &[],
                ) {
                    if !target_paths.contains(&n) {
                        target_paths.push(n);
                    }
                }
            }

            let replayed = self.memory.replay_claims_log()?;
            let cards = self.memory.list_cards().unwrap_or_default();
            let mut out = format!(
                "File Memory (memory://file/{}{})\n",
                crate::memory::single_line(&rel, 200),
                if include_neighbors {
                    format!(" · {} paths with 1-hop neighbors", target_paths.len())
                } else {
                    String::new()
                }
            );
            let mut found = 0usize;
            for claim in replayed.claims.values().rev() {
                if !matches!(
                    claim.kernel.status,
                    ClaimStatus::Active | ClaimStatus::Contested
                ) {
                    continue;
                }
                if !scope_all
                    && matches!(&claim.scope, crate::memory_v2::ClaimScope::Workspace(ws) if ws != &ws_id.workspace_id)
                {
                    continue;
                }
                let matches_path = claim.anchors.iter().any(|a| {
                    target_paths
                        .iter()
                        .any(|tp| a.rel_path == *tp || a.rel_path.ends_with(&format!("/{tp}")))
                }) || target_paths
                    .iter()
                    .any(|tp| claim.summary.contains(tp) || claim.body.contains(tp));
                if !matches_path {
                    continue;
                }
                let staleness = if matches!(
                    &claim.scope,
                    crate::memory_v2::ClaimScope::Workspace(ws) if ws == &ws_id.workspace_id
                ) {
                    crate::memory_v2::check_anchors_staleness(&self.root, &claim.anchors)
                } else {
                    Vec::new()
                };
                let stale_suffix = if staleness.is_empty() {
                    String::new()
                } else {
                    let badges: Vec<String> = staleness
                        .iter()
                        .map(|s| {
                            format!(
                                "[stale: {} {}]",
                                crate::memory::single_line(&s.rel_path, 120),
                                s.reason
                            )
                        })
                        .collect();
                    format!(" {}", badges.join(" "))
                };
                let status_badge = if matches!(claim.kernel.status, ClaimStatus::Contested) {
                    ",contested"
                } else {
                    ""
                };
                let _ = writeln!(
                    out,
                    "- claim #{} [{:?}{status_badge}] {}{}",
                    claim.kernel.claim_id,
                    claim.kernel.authority,
                    crate::memory::single_line(&claim.summary, 200),
                    stale_suffix
                );
                found += 1;
            }
            for card in &cards {
                let matches_card = target_paths.iter().any(|tp| {
                    card.summary.contains(tp) || card.body.contains(tp) || card.scope.contains(tp)
                });
                if matches_card {
                    let _ = writeln!(
                        out,
                        "- card [{}] {} — {}",
                        crate::memory::sanitize_origin(&card.origin),
                        crate::memory::single_line(&card.slug, 100),
                        crate::memory::single_line(&card.summary, 200)
                    );
                    found += 1;
                }
            }
            if found == 0 {
                out.push_str("(no anchored claims or cards found)\n");
            }
            return Ok((truncate_output(out.trim_end().to_string()), false));
        }

        if path_part.eq_ignore_ascii_case("decisions") {
            let scope_all =
                query_param(&params, "scope").is_some_and(|v| v.eq_ignore_ascii_case("all"));
            let replayed = self.memory.replay_claims_log()?;
            let cards = self.memory.list_cards().unwrap_or_default();
            let mut out = String::from("Decisions & Architectural Claims (memory://decisions)\n");
            let mut found = 0usize;
            for claim in replayed.claims.values().rev() {
                if !matches!(
                    claim.kernel.status,
                    ClaimStatus::Active | ClaimStatus::Contested
                ) {
                    continue;
                }
                if !scope_all
                    && matches!(&claim.scope, crate::memory_v2::ClaimScope::Workspace(ws) if ws != &ws_id.workspace_id)
                {
                    continue;
                }
                let is_decision = matches!(
                    claim.kernel.authority,
                    MemoryAuthority::Operator | MemoryAuthority::Verified
                ) || claim.tags.iter().any(|t| {
                    matches!(
                        t.as_str(),
                        "decision" | "architecture" | "policy" | "operator-correction"
                    )
                });
                if !is_decision {
                    continue;
                }
                let status_badge = if matches!(claim.kernel.status, ClaimStatus::Contested) {
                    ",contested"
                } else {
                    ""
                };
                let _ = writeln!(
                    out,
                    "- #{} [{:?}{status_badge}] {}",
                    claim.kernel.claim_id,
                    claim.kernel.authority,
                    crate::memory::single_line(&claim.summary, 200)
                );
                found += 1;
                if found >= 40 {
                    break;
                }
            }
            for card in cards
                .iter()
                .filter(|c| {
                    let o = crate::memory::sanitize_origin(&c.origin);
                    o == "operator" || o == "verified"
                })
                .take(15)
            {
                let _ = writeln!(
                    out,
                    "- card [{}] {} — {}",
                    crate::memory::sanitize_origin(&card.origin),
                    crate::memory::single_line(&card.slug, 100),
                    crate::memory::single_line(&card.summary, 200)
                );
                found += 1;
            }
            if found == 0 {
                out.push_str("(none)\n");
            }
            return Ok((truncate_output(out.trim_end().to_string()), false));
        }

        if path_part.eq_ignore_ascii_case("history") {
            let scope_all =
                query_param(&params, "scope").is_some_and(|v| v.eq_ignore_ascii_case("all"));
            let as_of_ms = match query_param(&params, "as_of")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => Some(parse_memory_as_of_ms(raw)?),
                None => None,
            };
            let limit = query_param(&params, "limit")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(50)
                .clamp(1, 200);
            let replayed = self.memory.replay_claims_log()?;
            let mut out = match as_of_ms {
                Some(ts) => format!("Bi-Temporal Memory History (memory://history?as_of={ts})\n"),
                None => String::from("Bi-Temporal Memory History (memory://history)\n"),
            };
            let mut rows: Vec<&crate::memory_v2::MaterializedClaim> = replayed
                .claims
                .values()
                .filter(|c| {
                    (scope_all
                        || !matches!(
                            &c.scope,
                            crate::memory_v2::ClaimScope::Workspace(ws) if ws != &ws_id.workspace_id
                        ))
                        && as_of_ms.is_none_or(|ts| is_valid_at(c.kernel, ts))
                })
                .collect();
            rows.sort_by_key(|a| std::cmp::Reverse(a.kernel.valid_from_ms));
            rows.truncate(limit);
            if rows.is_empty() {
                out.push_str("(no claims in history window)\n");
            } else {
                for c in rows {
                    let until = c
                        .kernel
                        .valid_until_ms
                        .map(|u| u.to_string())
                        .unwrap_or_else(|| "open".into());
                    let _ = writeln!(
                        out,
                        "- #{} [{:?}] {:?} valid=[{}, {}) — {}",
                        c.kernel.claim_id,
                        c.kernel.authority,
                        c.kernel.status,
                        c.kernel.valid_from_ms,
                        until,
                        crate::memory::single_line(&c.summary, 200)
                    );
                }
            }
            return Ok((truncate_output(out.trim_end().to_string()), false));
        }

        Err(RuntimeError::Tool(format!(
            "unsupported memory:// URI `{path_part}` (supported: memory://status, memory://operator, memory://workspace, memory://file/<rel_path>, memory://decisions, memory://history)"
        )))
    }

    fn search_memory_uri(&self, rest: &str, input: &Value) -> Result<(String, bool)> {
        use std::fmt::Write as _;

        let (_path_raw, params) = parse_session_uri_query(rest);
        let pattern = match input.get("pattern") {
            None | Some(Value::Null) => "",
            Some(Value::String(s)) => s.trim(),
            Some(_) => {
                return Err(RuntimeError::Tool("`pattern` must be a string".into()));
            }
        };
        let input_max = optional_u64(input, "max_results")?.map(|v| v as usize);
        let limit = query_param(&params, "limit")
            .and_then(|v| v.parse::<usize>().ok())
            .or(input_max)
            .unwrap_or(10)
            .clamp(1, 50);
        let include_history = query_param(&params, "history").is_some_and(is_uri_truthy);
        let scope_all =
            query_param(&params, "scope").is_some_and(|v| v.eq_ignore_ascii_case("all"));
        let include_sessions = query_param(&params, "sessions").is_some_and(is_uri_truthy);
        let file_filter = query_param(&params, "file")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let as_of_ms = match query_param(&params, "as_of")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(parse_memory_as_of_ms(raw)?),
            None => None,
        };

        let opts = crate::memory_v2::HybridQueryOptions {
            as_of_ms,
            query_vec_i8: None,
            embedding_space_id: None,
            read_only: self.read_only,
            include_history,
            file_filter,
            scope_all_workspaces: scope_all,
            cards_only: false,
        };
        let hits = self
            .memory
            .hybrid_recall(&self.root, pattern, limit, &opts)?;

        let mut out = format!(
            "Memory Search (query={:?}, hits={}):\n",
            pattern,
            hits.len()
        );
        if hits.is_empty() {
            out.push_str("(no matching memory cards or claims)\n");
        } else {
            for hit in &hits {
                let id_label = match &hit.item_kind {
                    crate::memory_v2::RecallItemKind::Card { slug } => format!("card:{slug}"),
                    crate::memory_v2::RecallItemKind::Claim { claim_id } => {
                        format!("claim:#{claim_id}")
                    }
                };
                let stale_suffix = if hit.staleness.is_empty() {
                    String::new()
                } else {
                    let badges: Vec<String> = hit
                        .staleness
                        .iter()
                        .map(|s| {
                            format!(
                                "[stale: {} {}]",
                                crate::memory::single_line(&s.rel_path, 120),
                                s.reason
                            )
                        })
                        .collect();
                    format!(" {}", badges.join(" "))
                };
                let safe_origin = match hit.origin_label.as_str() {
                    "verified" | "distilled" | "operator" | "observed" | "derived"
                    | "operator,contested" | "verified,contested" | "observed,contested"
                    | "derived,contested" => hit.origin_label.clone(),
                    other => crate::memory::sanitize_origin(other),
                };
                let _ = writeln!(
                    out,
                    "- [{safe_origin}] ({id_label}, score={:.4}) {}{}",
                    hit.score,
                    crate::memory::single_line(&hit.summary, 200),
                    stale_suffix
                );
            }
        }

        if include_sessions && !pattern.is_empty() {
            let state_dir = self.memory.root();
            let host = self.dispatch_host.unwrap_or("local");
            let home = self.session_home.as_deref();
            let scope = if scope_all {
                crate::session_recall::RecallScope::AllRepos
            } else {
                crate::session_recall::RecallScope::CurrentRepo(self.root.clone())
            };
            let recall_opts = crate::session_recall::RecallOptions {
                query: pattern.to_string(),
                scope,
                harness: None,
                since_unix_ms: None,
                include_children: false,
                limit: limit.min(8),
            };
            let session_resp = if self.read_only {
                crate::session_recall::recall_sessions_in_memory(
                    state_dir,
                    host,
                    home,
                    &recall_opts,
                )
            } else {
                crate::session_recall::recall_sessions(state_dir, host, home, &recall_opts)
            };
            if let Ok(resp) = session_resp {
                out.push_str("\nSession Hits:\n");
                out.push_str(&resp.format_oneline());
                out.push('\n');
            }
        }

        Ok((truncate_output(out.trim_end().to_string()), false))
    }

    fn read_github_uri(&self, is_pr: bool, rest: &str) -> Result<(String, bool)> {
        if !self.allow_remote {
            let scheme = if is_pr { "pr://" } else { "issue://" };
            return Err(RuntimeError::Tool(format!(
                "virtual URI `{scheme}` refused: requires the `remote` workspace grant"
            )));
        }
        let scheme = if is_pr { "pr" } else { "issue" };
        let trimmed = rest.trim().trim_matches('/');
        if trimmed.is_empty() {
            return Err(RuntimeError::Tool(format!(
                "invalid `{scheme}://` URI: expected `{scheme}://<num>` or `{scheme}://<owner>/<repo>#<num>`"
            )));
        }
        let (repo, number) = if let Some((repo_part, num_part)) = trimmed.split_once('#') {
            let repo_clean = repo_part.trim();
            if !crate::issues::valid_repo(repo_clean) {
                return Err(RuntimeError::Tool(format!(
                    "invalid GitHub repository `{repo_clean}` in `{scheme}://{rest}`"
                )));
            }
            let num: u64 = num_part
                .trim()
                .parse()
                .ok()
                .filter(|&n| n > 0)
                .ok_or_else(|| {
                    RuntimeError::Tool(format!(
                        "invalid number `{num_part}` in `{scheme}://{rest}`"
                    ))
                })?;
            (repo_clean.to_string(), num)
        } else {
            let num: u64 = trimmed.parse().ok().filter(|&n| n > 0).ok_or_else(|| {
                RuntimeError::Tool(format!(
                    "invalid `{scheme}://{rest}` URI: expected `<num>` or `<owner>/<repo>#<num>`"
                ))
            })?;
            let repo = resolve_github_origin_repo(&self.root).ok_or_else(|| {
                RuntimeError::Tool(format!(
                    "could not infer GitHub owner/repo from `.git/config` origin; use `{scheme}://<owner>/<repo>#{num}`"
                ))
            })?;
            (repo, num)
        };

        let api_base = match std::env::var("MORPHEUS_GITHUB_API") {
            Ok(raw) if !raw.trim().is_empty() => validate_github_api_base(&raw)?,
            _ => "https://api.github.com".to_string(),
        };
        let token = crate::issues::resolve_token().ok().map(|t| t.value);
        let agent = github_http_agent();

        let main_url = if is_pr {
            format!("{api_base}/repos/{repo}/pulls/{number}")
        } else {
            format!("{api_base}/repos/{repo}/issues/{number}")
        };
        let main_json = github_get_json(&agent, &main_url, token.as_deref())?;

        let comments_url = format!("{api_base}/repos/{repo}/issues/{number}/comments?per_page=15");
        let comments_json = github_get_json(&agent, &comments_url, token.as_deref()).ok();

        let files_json = if is_pr {
            let files_url = format!("{api_base}/repos/{repo}/pulls/{number}/files?per_page=30");
            github_get_json(&agent, &files_url, token.as_deref()).ok()
        } else {
            None
        };

        let title = sanitize_remote_text(
            main_json
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("(untitled)"),
            300,
        );
        let state = sanitize_remote_text(
            main_json
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("unknown"),
            40,
        );
        let author = sanitize_remote_text(
            main_json
                .pointer("/user/login")
                .and_then(Value::as_str)
                .unwrap_or("unknown"),
            80,
        );
        let labels: Vec<String> = main_json
            .get("labels")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|l| l.get("name").and_then(Value::as_str))
                    .map(|s| sanitize_remote_text(s, 60))
                    .filter(|s| !s.is_empty())
                    .take(15)
                    .collect()
            })
            .unwrap_or_default();
        let body = sanitize_remote_text(
            main_json.get("body").and_then(Value::as_str).unwrap_or(""),
            8_192,
        );

        let kind_label = if is_pr { "PR" } else { "Issue" };
        let mut out =
            format!("[{kind_label} {repo}#{number}] {title}\nState: {state} | Author: @{author}");
        if !labels.is_empty() {
            out.push_str(&format!(" | Labels: {}", labels.join(", ")));
        }
        out.push('\n');

        if is_pr {
            let head = main_json
                .pointer("/head/ref")
                .and_then(Value::as_str)
                .map(|s| sanitize_remote_text(s, 120))
                .unwrap_or_default();
            let base = main_json
                .pointer("/base/ref")
                .and_then(Value::as_str)
                .map(|s| sanitize_remote_text(s, 120))
                .unwrap_or_default();
            let merged = main_json
                .get("merged")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let draft = main_json
                .get("draft")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !head.is_empty() || !base.is_empty() {
                out.push_str(&format!("Branch: {head} -> {base}"));
                if merged {
                    out.push_str(" (merged)");
                } else if draft {
                    out.push_str(" (draft)");
                }
                out.push('\n');
            }
            if let Some(files) = files_json.as_ref().and_then(Value::as_array) {
                if !files.is_empty() {
                    out.push_str(&format!("\nFiles changed ({}):\n", files.len()));
                    for f in files.iter().take(30) {
                        let fname = sanitize_remote_text(
                            f.get("filename").and_then(Value::as_str).unwrap_or(""),
                            200,
                        );
                        let status = sanitize_remote_text(
                            f.get("status")
                                .and_then(Value::as_str)
                                .unwrap_or("modified"),
                            32,
                        );
                        let adds = f.get("additions").and_then(Value::as_u64).unwrap_or(0);
                        let dels = f.get("deletions").and_then(Value::as_u64).unwrap_or(0);
                        out.push_str(&format!("- {fname} ({status}, +{adds}/-{dels})\n"));
                    }
                }
            }
        }

        out.push_str("\n--- Body (untrusted remote content) ---\n");
        if body.trim().is_empty() {
            out.push_str("(empty)\n");
        } else {
            out.push_str(body.trim_end());
            out.push('\n');
        }

        if let Some(comments) = comments_json.as_ref().and_then(Value::as_array) {
            if !comments.is_empty() {
                out.push_str(&format!(
                    "\n--- Comments ({}) ---\n",
                    comments.len().min(15)
                ));
                for c in comments.iter().take(15) {
                    let c_author = sanitize_remote_text(
                        c.pointer("/user/login")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown"),
                        80,
                    );
                    let c_body = sanitize_remote_text(
                        c.get("body").and_then(Value::as_str).unwrap_or(""),
                        1_500,
                    );
                    out.push_str(&format!("@{c_author}: {}\n", c_body.trim()));
                }
            }
        }

        Ok((truncate_output(out.trim_end().to_string()), false))
    }

    fn read_atlas_uri(&self, rest: &str) -> Result<(String, bool)> {
        let (path_raw, params) = parse_session_uri_query(rest);
        let path_part = path_raw.trim().trim_matches('/');
        let budget = query_param(&params, "budget").and_then(|v| v.parse::<usize>().ok());
        let atlas = crate::atlas::RepoAtlas::build(&self.root);
        let text = if path_part.is_empty() {
            atlas.render_overview(budget)
        } else if let Some(target) = path_part.strip_prefix("impact/") {
            atlas.render_impact(target.trim())
        } else if let Some(rel) = path_part.strip_prefix("file/") {
            let resolved = self.resolve(rel.trim())?;
            let rel_disp = display_relative(&self.root, &resolved);
            atlas.render_file_outline(&rel_disp)
        } else if let Some(query) = path_part.strip_prefix("symbol/") {
            atlas.render_symbol_search(query.trim())
        } else {
            return Err(RuntimeError::Tool(format!(
                "unknown atlas:// URI `atlas://{path_part}` (supported: `atlas://`, `atlas://impact/<target>`, `atlas://file/<path>`, `atlas://symbol/<query>`)"
            )));
        };
        Ok((truncate_output(text), false))
    }

    fn read_lsp_uri(&self, rest: &str) -> Result<(String, bool)> {
        let (path_raw, _params) = parse_session_uri_query(rest);
        let trimmed = path_raw.trim().trim_start_matches('/');
        if let Some(rel) = trimmed.strip_prefix("symbols/") {
            let resolved = self.resolve(rel.trim())?;
            let rel_disp = display_relative(&self.root, &resolved);
            if let Some(lsp) = self.lsp.as_ref().filter(|l| l.is_enabled()) {
                match lsp.document_symbols(&resolved) {
                    Ok(syms) => {
                        return Ok((
                            truncate_output(crate::lsp::format_lsp_symbols(&rel_disp, &syms)),
                            false,
                        ));
                    }
                    Err(err) => {
                        let outline = crate::atlas::RepoAtlas::build(&self.root)
                            .render_file_outline(&rel_disp);
                        return Ok((
                            truncate_output(format!("[lsp fallback: {err}]\n{outline}")),
                            false,
                        ));
                    }
                }
            }
            let outline = crate::atlas::RepoAtlas::build(&self.root).render_file_outline(&rel_disp);
            return Ok((
                truncate_output(format!(
                    "[lsp disabled: showing Repo Atlas structural outline; enable /lsp on for semantic symbols]\n{outline}"
                )),
                false,
            ));
        }
        if let Some(spec) = trimmed
            .strip_prefix("references/")
            .or_else(|| trimmed.strip_prefix("refs/"))
            .or_else(|| trimmed.strip_prefix("def/"))
        {
            let (rel_path, line, col) = parse_lsp_position_spec(spec)?;
            let resolved = self.resolve(rel_path)?;
            let rel_disp = display_relative(&self.root, &resolved);
            let Some(lsp) = self.lsp.as_ref().filter(|l| l.is_enabled()) else {
                return Err(RuntimeError::Tool(
                    "LSP is disabled; enable `/lsp on` for semantic references or query `atlas://symbol/<name>`".into(),
                ));
            };
            let locs = lsp
                .references(&resolved, line, col, true)
                .map_err(RuntimeError::Tool)?;
            let header = format!("LSP references for {rel_disp}:{line}:{col}");
            return Ok((
                truncate_output(crate::lsp::format_lsp_locations(&header, &locs)),
                false,
            ));
        }
        Err(RuntimeError::Tool(format!(
            "unknown lsp:// URI `lsp://{trimmed}` (supported: `lsp://symbols/<path>`, `lsp://references/<path>:<line>:<col>`)"
        )))
    }

    fn edit_lsp_rename_uri(&self, rest: &str, input: &Value) -> Result<(String, bool)> {
        if self.read_only {
            return Err(RuntimeError::Tool(
                "lsp://rename is disabled in read-only mode".into(),
            ));
        }
        let (path_raw, _params) = parse_session_uri_query(rest);
        let (rel_path, line, col) = parse_lsp_position_spec(path_raw.trim())?;
        let new_name = input
            .get("new_string")
            .or_else(|| input.get("content"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                RuntimeError::Tool(
                    "`lsp://rename` requires `new_string` with the new identifier".into(),
                )
            })?;
        let resolved = self.resolve(rel_path)?;
        self.reject_symlink_target(&resolved)?;
        let Some(lsp) = self.lsp.as_ref().filter(|l| l.is_enabled()) else {
            return Err(RuntimeError::Tool(
                "LSP is disabled; enable `/lsp on` to use atomic `lsp://rename`".into(),
            ));
        };
        let res = lsp
            .rename_symbol(&resolved, line, col, new_name)
            .map_err(RuntimeError::Tool)?;
        let clean_files: Vec<String> = res
            .files_modified
            .iter()
            .map(|f| crate::advisor::sanitize_single_line(f, 256))
            .collect();
        Ok((
            format!(
                "renamed symbol via LSP to `{}` across {} file(s) ({} edit(s)): {}",
                new_name.trim(),
                res.files_modified.len(),
                res.edits_applied,
                clean_files.join(", ")
            ),
            false,
        ))
    }

    fn edit(&self, input: &Value) -> Result<(String, bool)> {
        if self.read_only {
            return Err(RuntimeError::Tool(
                "edit is disabled in read-only mode".into(),
            ));
        }
        let raw_path = required_str(input, "path")?;
        if let Some(rest) = raw_path.strip_prefix("lsp://rename/") {
            return self.edit_lsp_rename_uri(rest, input);
        }
        if raw_path.contains("://") {
            return Err(RuntimeError::Tool(format!(
                "unsupported URI scheme in edit path: {}",
                crate::advisor::sanitize_single_line(raw_path, 128)
            )));
        }
        let path = self.resolve(raw_path)?;
        self.reject_symlink_target(&path)?;
        let rel = display_relative(&self.root, &path);

        enum ParsedEditBatch<'v> {
            Exact(Vec<(&'v str, &'v str)>),
            Hashline(Vec<crate::hashline::HashlineOp>),
        }

        let batch = if let Some(edits_val) = input.get("edits") {
            let arr = edits_val
                .as_array()
                .ok_or_else(|| RuntimeError::Tool("`edits` must be an array".into()))?;
            if arr.is_empty() {
                return Err(RuntimeError::Tool("`edits` must not be empty".into()));
            }
            if arr.len() > 128 {
                return Err(RuntimeError::Tool(
                    "`edits` exceeds maximum of 128 items per call".into(),
                ));
            }
            let mut saw_exact = false;
            let mut saw_hashline = false;
            for (idx, item) in arr.iter().enumerate() {
                let is_exact = item.get("old_string").is_some_and(|v| !v.is_null());
                let is_hash = has_hashline_edit_fields(item);
                if is_exact && is_hash {
                    return Err(RuntimeError::Tool(format!(
                        "edits[{idx}] cannot mix old_string and hashline anchor fields"
                    )));
                }
                saw_exact |= is_exact;
                saw_hashline |= is_hash;
            }
            if saw_exact && saw_hashline {
                return Err(RuntimeError::Tool(
                    "`edits` cannot mix old_string replacements with hashline edits in the same call"
                        .into(),
                ));
            }
            if saw_hashline {
                let mut ops = Vec::with_capacity(arr.len());
                for (idx, item) in arr.iter().enumerate() {
                    ops.push(parse_hashline_edit_item(item, Some(idx))?);
                }
                ParsedEditBatch::Hashline(ops)
            } else {
                let mut out = Vec::with_capacity(arr.len());
                for (idx, item) in arr.iter().enumerate() {
                    let old = item
                        .get("old_string")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            RuntimeError::Tool(format!("edits[{idx}].old_string must be a string"))
                        })?;
                    let new = item
                        .get("new_string")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            RuntimeError::Tool(format!("edits[{idx}].new_string must be a string"))
                        })?;
                    if old.is_empty() {
                        return Err(RuntimeError::Tool(format!(
                            "edits[{idx}].old_string must not be empty"
                        )));
                    }
                    out.push((old, new));
                }
                ParsedEditBatch::Exact(out)
            }
        } else if has_hashline_edit_fields(input) {
            if input.get("old_string").is_some_and(|v| !v.is_null()) {
                return Err(RuntimeError::Tool(
                    "edit cannot mix old_string and hashline anchor fields".into(),
                ));
            }
            ParsedEditBatch::Hashline(vec![parse_hashline_edit_item(input, None)?])
        } else {
            let old = required_str(input, "old_string")?;
            let new = required_str(input, "new_string")?;
            if old.is_empty() {
                return Err(RuntimeError::Tool("old_string must not be empty".into()));
            }
            ParsedEditBatch::Exact(vec![(old, new)])
        };

        let text = std::fs::read_to_string(&path)?;
        match batch {
            ParsedEditBatch::Hashline(ops) => {
                let res = crate::hashline::apply_hashline_edits(&text, &ops)?;
                std::fs::write(&path, res.updated_text.as_bytes())?;
                let header = if res.applied_ops == 1 {
                    format!(
                        "edited {rel} ({} bytes, sha256:{})",
                        res.updated_text.len(),
                        sha256_hex(res.updated_text.as_bytes())
                    )
                } else {
                    format!(
                        "edited {rel} ({} hashline edits, {} bytes, sha256:{})",
                        res.applied_ops,
                        res.updated_text.len(),
                        sha256_hex(res.updated_text.as_bytes())
                    )
                };
                let summary = if res.updated_preview.is_empty() {
                    header
                } else {
                    format!("{header}\n{}", res.updated_preview)
                };
                Ok((
                    self.append_lsp_diagnostics(&path, &rel, &res.updated_text, summary),
                    false,
                ))
            }
            ParsedEditBatch::Exact(pairs) => {
                // Locate every edit against the original text first so any missing,
                // ambiguous, or overlapping edit fails atomically with zero writes.
                let mut spans: Vec<(usize, usize, &str, usize)> = Vec::with_capacity(pairs.len());
                for (idx, &(old, new)) in pairs.iter().enumerate() {
                    let Some(first_pos) = text.find(old) else {
                        return Err(RuntimeError::Tool(format!(
                            "edit #{}: old_string not found in {rel}",
                            idx + 1
                        )));
                    };
                    let end_pos = first_pos + old.len();
                    if text[end_pos..].contains(old) {
                        let matches = 1 + text[end_pos..].matches(old).count();
                        return Err(RuntimeError::Tool(format!(
                            "edit #{}: old_string occurs {matches} times in {rel}; make the match unique",
                            idx + 1
                        )));
                    }
                    spans.push((first_pos, end_pos, new, idx + 1));
                }

                spans.sort_by_key(|&(start, end, _, _)| (start, end));
                for pair in spans.windows(2) {
                    if pair[0].1 > pair[1].0 {
                        return Err(RuntimeError::Tool(format!(
                            "edits #{} and #{} overlap in {rel}; combine overlapping edits into one",
                            pair[0].3, pair[1].3
                        )));
                    }
                }

                let mut updated = String::with_capacity(text.len());
                let mut cursor = 0usize;
                for &(start, end, replacement, _) in &spans {
                    updated.push_str(&text[cursor..start]);
                    updated.push_str(replacement);
                    cursor = end;
                }
                updated.push_str(&text[cursor..]);
                std::fs::write(&path, updated.as_bytes())?;
                let summary = if spans.len() == 1 {
                    format!(
                        "edited {rel} ({} bytes, sha256:{})",
                        updated.len(),
                        sha256_hex(updated.as_bytes())
                    )
                } else {
                    format!(
                        "edited {rel} ({} replacements, {} bytes, sha256:{})",
                        spans.len(),
                        updated.len(),
                        sha256_hex(updated.as_bytes())
                    )
                };
                Ok((
                    self.append_lsp_diagnostics(&path, &rel, &updated, summary),
                    false,
                ))
            }
        }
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

        let policy_storage;
        let sandbox_policy = match self.sandbox_policy.as_ref() {
            Some(policy) => policy,
            None => {
                policy_storage = SandboxPolicy::for_workspace(&self.root);
                &policy_storage
            }
        };
        let wrapped = wrap_bash_command(self.sandbox_mode, sandbox_policy, &cwd, command)?;
        let mut command_builder = Command::new(&wrapped.program);
        command_builder
            .args(&wrapped.args)
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::hooks::strip_sensitive_env(&mut command_builder);
        crate::hooks::spawn_in_own_process_group(&mut command_builder);
        let mut child = command_builder
            .spawn()
            .map_err(|e| RuntimeError::Tool(format!("spawn bash: {e}")))?;
        let child_pid = child.id();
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
                Ok(Some(status)) => {
                    crate::hooks::terminate_process_group(child_pid);
                    break Some(status);
                }
                Ok(None) => {
                    // A cancelled turn must not wait for a tool's own deadline:
                    // kill the child now and let the loop abort at its next
                    // boundary. The readers are reaped before returning so no
                    // thread survives the turn.
                    if self
                        .cancel
                        .as_ref()
                        .is_some_and(|flag| flag.load(Ordering::Relaxed))
                    {
                        let _ = crate::hooks::kill_process_tree(&mut child);
                        let _ = stdout_reader.join();
                        let _ = stderr_reader.join();
                        return Err(RuntimeError::Cancelled);
                    }
                    if Instant::now() >= deadline {
                        timed_out = true;
                        break crate::hooks::kill_process_tree(&mut child);
                    }
                    std::thread::sleep(Duration::from_millis(poll_ms));
                    poll_ms = (poll_ms * 2).min(10);
                }
                Err(error) => {
                    let _ = crate::hooks::kill_process_tree(&mut child);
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
        let load = self
            .skills
            .as_ref()
            .ok_or_else(|| RuntimeError::Tool("skills are not configured for this run".into()))?;
        let registry = load();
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

    fn mcp_search_tools(&self, input: &Value) -> Result<(String, bool, Vec<ImagePart>)> {
        let Some(mcp) = self.mcp.as_ref() else {
            return Err(RuntimeError::Tool(
                "MCP is not available for this role".into(),
            ));
        };
        let query = input
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let server = input
            .get("server")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let limit = optional_u64(input, "limit")?.unwrap_or(10).clamp(1, 25) as usize;
        let matches = mcp.search_tools(query, server, self.mcp_read_only, limit);
        if matches.is_empty() {
            let scope = server
                .map(|s| format!(" on server {s:?}"))
                .unwrap_or_default();
            return Ok((
                format!(
                    "no MCP tools matched query {query:?}{scope}. Try a broader keyword or empty query."
                ),
                false,
                Vec::new(),
            ));
        }
        let mut lines = Vec::with_capacity(matches.len() + 1);
        lines.push(format!(
            "Found {} matching MCP tool(s). Call mcp_call(server, tool, arguments) to invoke one:",
            matches.len()
        ));
        for item in matches {
            let ro = if item.read_only { " [read_only]" } else { "" };
            let desc = if item.description.is_empty() {
                "(no description)".to_string()
            } else {
                item.description
            };
            let schema_str =
                serde_json::to_string(&item.input_schema).unwrap_or_else(|_| "{}".into());
            let schema_preview = if schema_str.len() > 1024 {
                format!("{}…", &schema_str[..schema_str.floor_char_boundary(1024)])
            } else {
                schema_str
            };
            lines.push(format!(
                "- server={:?} tool={:?}{ro}\n  description: {desc}\n  input_schema: {schema_preview}",
                item.server, item.name
            ));
        }
        Ok((truncate_output(lines.join("\n")), false, Vec::new()))
    }

    fn mcp_call(&self, input: &Value) -> Result<(String, bool, Vec<ImagePart>)> {
        let Some(mcp) = self.mcp.as_ref() else {
            return Err(RuntimeError::Tool(
                "MCP is not available for this role".into(),
            ));
        };
        let server = required_str(input, "server")?;
        let tool = required_str(input, "tool")?;
        let arguments = match input.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(val) if val.is_object() => val.clone(),
            Some(_) => {
                return Err(RuntimeError::Tool(
                    "`arguments` must be a JSON object".into(),
                ));
            }
        };
        let result = mcp.call_tool_checked(server, tool, arguments, self.mcp_read_only)?;
        Ok((result.content, result.is_error, result.images))
    }

    fn load_skill(&self, input: &Value) -> Result<(String, bool, Vec<ImagePart>)> {
        let load = self
            .skills
            .as_ref()
            .ok_or_else(|| RuntimeError::Tool("skills are not configured for this run".into()))?;
        let registry = load();
        let name = required_str(input, "name")?;
        let skill = registry.get(name).ok_or_else(|| {
            RuntimeError::Tool(format!(
                "unknown skill {name:?}; call list_skills to see the {} discovered skills",
                registry.len()
            ))
        })?;
        if input.get("run").and_then(Value::as_bool).unwrap_or(false) {
            let (Some(dag), Some(dag_hash)) = (&skill.compiled, &skill.dag_sha256) else {
                return Err(RuntimeError::Tool(format!(
                    "skill {:?} is prose-only (SKILL.md) and has no compiled skill.dag.json to run",
                    skill.name
                )));
            };
            // Enforce Grant boundaries: a read-only surface without `bash`
            // cannot run a compiled skill containing `Exec` or `Verify(command)` nodes.
            let needs_bash = dag.nodes.iter().any(|n| match &n.kind {
                crate::skill_dag::StepKind::Exec { .. } => true,
                crate::skill_dag::StepKind::Verify { check, .. } if check == "command" => true,
                _ => false,
            });
            if needs_bash && !self.allows("bash") {
                return Err(RuntimeError::Tool(format!(
                    "skill {:?} contains exec or verify(command) nodes, but the active grant does not include bash",
                    skill.name
                )));
            }
            let mut skill_inputs = std::collections::BTreeMap::new();
            if let Some(map) = input.get("args").and_then(Value::as_object) {
                for (k, v) in map {
                    let s = v.as_str().ok_or_else(|| {
                        RuntimeError::Tool(format!("skill arg {k:?} must be a string"))
                    })?;
                    skill_inputs.insert(k.clone(), s.to_string());
                }
            }
            let can_dispatch = self.allows("dispatch") && self.dispatch.is_some();
            let sandbox_mode = self.sandbox_mode;
            let sandbox_policy = self.sandbox_policy.clone();
            let mut runner = crate::skill_dag::LocalSkillRunner::with_llm_handler(
                &self.root,
                |_node_id, role, task, read_only, timeout_ms| {
                    if !can_dispatch {
                        return Err(RuntimeError::Tool(format!(
                            "skill llm node requires dispatch for role {role:?}, which is not granted/configured"
                        )));
                    }
                    let payload = json!({
                        "role": role,
                        "task": task,
                        "timeout_ms": timeout_ms,
                        "read_only": read_only,
                    });
                    let (output, is_error, _) = self.dispatch(&payload)?;
                    Ok(crate::skill_dag::LlmNodeResult {
                        status: if is_error { "error" } else { "ok" }.to_string(),
                        output,
                        is_error,
                        verdict: None,
                    })
                },
            )
            .with_sandbox_mode(sandbox_mode);
            if let Some(policy) = sandbox_policy {
                runner = runner.with_sandbox_policy(policy);
            }
            let outcome = crate::skill_dag::execute_compiled_skill(
                dag,
                dag_hash,
                &skill_inputs,
                &mut runner,
                0,
            );
            let is_err = !outcome.succeeded();
            let mut lines = vec![format!(
                "[SKILL RUN {} · {} · exec:{} verify:{} llm:{} omitted_llm:{} · {}ms]",
                outcome.skill_name,
                if is_err { "stopped" } else { "ok" },
                outcome.exec_calls,
                outcome.verify_calls,
                outcome.llm_calls,
                outcome.omitted_llm_calls,
                outcome.total_duration_ms,
            )];
            for node in &outcome.nodes {
                if node.skipped {
                    lines.push(format!(
                        "- {} [{}]: skipped (guard_false)",
                        node.id, node.kind
                    ));
                } else {
                    lines.push(format!(
                        "- {} [{}]: {} {}",
                        node.id,
                        node.kind,
                        node.status,
                        node.output.trim()
                    ));
                }
            }
            if let Some(reason) = &outcome.stopped {
                lines.push(format!("stopped: {reason}"));
            }
            return Ok((lines.join("\n"), is_err, Vec::new()));
        }

        if let Some(rel_file) = input
            .get("file")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let content = skill
                .read_bundled_file(rel_file, MAX_READ_BYTES as usize)
                .map_err(|err| RuntimeError::Tool(err.to_string()))?;
            let target_display = skill.root_dir.join(rel_file);
            let header = format!(
                "[SKILL FILE {} · {} · {}]",
                skill.name,
                rel_file,
                target_display.display()
            );
            return Ok((
                truncate_output(format!("{header}\n{content}")),
                false,
                Vec::new(),
            ));
        }

        let mut header = format!(
            "[SKILL {} · {} · sha256:{}]\npath: {}",
            skill.name,
            skill.source,
            skill.sha256,
            skill.path.display()
        );
        if skill.bundled_files.is_empty() {
            header.push_str("\nbundled_files: (none)");
        } else {
            header.push_str(&format!(
                "\nbundled_files: {} (read any via load_skill(name={:?}, file=\"<rel_path>\"))",
                skill.bundled_files.join(", "),
                skill.name
            ));
        }
        if let (Some(dag), Some(dag_hash)) = (&skill.compiled, &skill.dag_sha256) {
            header.push_str(&format!(
                "\n[COMPILED DAG · {} nodes · dag_sha256:{dag_hash} · run in-process with load_skill(name={:?}, run=true)]",
                dag.nodes.len(),
                skill.name
            ));
            if !dag.inputs.is_null() {
                header.push_str(&format!("\ninputs_schema: {}", dag.inputs));
            }
        }
        let body = if skill.body.trim().is_empty() {
            skill.description.trim_end().to_string()
        } else {
            skill.body.trim_end().to_string()
        };
        Ok((format!("{header}\n{body}"), false, Vec::new()))
    }

    /// Run one configured team role as a bounded child `morpheus run` process.
    ///
    /// The orchestrator never gets a shell: the role, harness, model, provider,
    /// permission posture, and timeout are fixed by [`DispatchConfig`]. The task
    /// is passed as a single argv element, and the child receives its own role
    /// grant, workspace mask, ledger tab, and barricade.
    fn dispatch(&self, input: &Value) -> Result<(String, bool, Vec<ImagePart>)> {
        if is_inside_dispatch() {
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
        let requested_read_only = input
            .get("read_only")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let effective_read_only = config.read_only || requested_read_only;
        if effective_read_only && !target.harness.eq_ignore_ascii_case("morpheus") {
            return Err(RuntimeError::Tool(format!(
                "read_only dispatch requested for role {role:?}, but external harness {:?} cannot enforce read-only",
                target.harness
            )));
        }
        let mut effective_config = config.clone();
        effective_config.read_only = effective_read_only;

        let configured_timeout =
            optional_u64(input, "timeout_ms")?.unwrap_or(effective_config.timeout_ms);
        let timeout_ms = if configured_timeout == 0 {
            0
        } else {
            configured_timeout.min(MAX_DISPATCH_TIMEOUT_MS)
        };

        let steers = effective_config.take_steers(role);
        let task_with_steers = if steers.is_empty() {
            task.to_string()
        } else {
            format!(
                "{task}\n\n[OPERATOR STEER]\n{}",
                steers
                    .iter()
                    .map(|steer| format!("- {steer}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        };
        let delegated_task = delegation_task(role, &task_with_steers);
        let root = self.dispatch_host.and_then(|host| {
            inherited_session_root(self.memory.root(), host, &effective_config.tab)
        });
        let lineage = SessionLineageRecord::delegated(
            &effective_config.tab,
            root.as_deref(),
            role,
            None,
            None,
        );
        let config =
            &crate::AgentStore::new(self.memory.root()).monitor(&effective_config, &lineage)?;
        let started = Instant::now();
        config.emit(DispatchEvent::Started {
            id: role.to_string(),
            role: role.to_string(),
            harness: target.harness.clone(),
            model: target.model.clone(),
            task: task_with_steers.clone(),
        });

        // Lightspeed fast path: when delegating to the native `morpheus` harness
        // (and no explicit binary override is configured), run the child role
        // directly in-process to skip CLI boot and share warm HTTP + MCP pools.
        if target.harness.eq_ignore_ascii_case("morpheus") && config.binary.is_none() {
            if let Some(runner) = self.in_process_dispatch.as_deref() {
                if config.read_only && !self.in_process_supports_read_only {
                    return Err(RuntimeError::Tool(format!(
                        "read_only dispatch requested for role {role:?}, but the installed in-process dispatcher cannot enforce read-only"
                    )));
                }
                let res = match runner(config, &lineage, target, &delegated_task, timeout_ms) {
                    Ok(res) => res,
                    Err(error) => {
                        config.emit(DispatchEvent::Finished {
                            id: role.to_string(),
                            status: if matches!(error, RuntimeError::Cancelled) {
                                "cancelled"
                            } else {
                                "failed"
                            }
                            .into(),
                            output: error.to_string(),
                            is_error: true,
                            duration_ms: started.elapsed().as_millis() as u64,
                        });
                        return Err(error);
                    }
                };
                config.emit(DispatchEvent::Finished {
                    id: role.to_string(),
                    status: res.status.clone(),
                    output: truncate_output(res.output.clone()),
                    is_error: res.is_error,
                    duration_ms: started.elapsed().as_millis() as u64,
                });
                let header = format!(
                    "[dispatch {role} harness={} model={} status={} mode=in-process]",
                    target.harness, target.model, res.status
                );
                let body = if res.output.trim().is_empty() {
                    header
                } else {
                    format!("{header}\n{}", res.output.trim())
                };
                return Ok((truncate_output(body), res.is_error, Vec::new()));
            }
        }

        let res = match run_session_dispatch_with_sandbox(
            &self.root,
            config,
            &lineage,
            target,
            &delegated_task,
            timeout_ms,
            self.cancel.as_deref(),
            self.sandbox_mode,
        ) {
            Ok(res) => res,
            Err(error) => {
                config.emit(DispatchEvent::Finished {
                    id: role.to_string(),
                    status: "failed".to_string(),
                    output: error.to_string(),
                    is_error: true,
                    duration_ms: started.elapsed().as_millis() as u64,
                });
                return Err(error);
            }
        };
        config.emit(DispatchEvent::Finished {
            id: role.to_string(),
            status: res.status.clone(),
            output: truncate_output(res.output.clone()),
            is_error: res.is_error,
            duration_ms: started.elapsed().as_millis() as u64,
        });
        let header = format!(
            "[dispatch {role} · {} / {} · {}]\n",
            target.harness, target.model, res.status
        );
        Ok((
            truncate_output(format!("{header}{}", res.output)),
            res.is_error,
            Vec::new(),
        ))
    }

    /// Direct in-process agent-to-agent messaging over the profile `AgentStore`.
    /// Only mutates profile-store state (never the repository), so read-only
    /// reviewers may use it safely. Sender identity is always bound to
    /// `self.agent_id` (`engine.tab()`).
    fn agent_message(&self, input: &Value) -> Result<(String, bool)> {
        let from_agent = self.agent_id.as_deref().ok_or_else(|| {
            RuntimeError::Tool(
                "agent_message is only available to a delegated worker with a bound agent id"
                    .into(),
            )
        })?;
        let store = crate::AgentStore::new(self.memory.root());
        let action = required_str(input, "action")?;
        match action {
            "peers" => {
                let peers = store.peers(from_agent)?;
                let rows: Vec<Value> = peers
                    .into_iter()
                    .map(|peer| {
                        json!({
                            "id": peer.id,
                            "role": peer.role,
                            "status": peer.status,
                            "task_id": peer.task_id,
                            "harness": peer.harness,
                            "model": peer.model,
                        })
                    })
                    .collect();
                let payload = json!({
                    "agent_id": from_agent,
                    "peers": rows,
                });
                Ok((serde_json::to_string(&payload)?, false))
            }
            "inbox" => {
                let unread_only = match input.get("unread_only") {
                    None | Some(Value::Null) => false,
                    Some(value) => value.as_bool().ok_or_else(|| {
                        RuntimeError::Tool("argument \"unread_only\" must be a boolean".into())
                    })?,
                };
                let messages = store.messages(from_agent, unread_only)?;
                let payload = json!({
                    "agent_id": from_agent,
                    "unread_only": unread_only,
                    "messages": messages,
                });
                Ok((serde_json::to_string(&payload)?, false))
            }
            "send" => {
                let to_agent = required_str(input, "to_agent")?.to_string();
                let kind: crate::AgentMessageKind = required_str(input, "kind")?.parse()?;
                let summary = required_str(input, "summary")?.to_string();
                let body = match input.get("body") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(
                        value
                            .as_str()
                            .ok_or_else(|| {
                                RuntimeError::Tool("argument \"body\" must be a string".into())
                            })?
                            .to_string(),
                    ),
                };
                let artifact_refs = match input.get("artifact_refs") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(value) => {
                        let arr = value.as_array().ok_or_else(|| {
                            RuntimeError::Tool(
                                "argument \"artifact_refs\" must be an array of strings".into(),
                            )
                        })?;
                        let mut refs = Vec::with_capacity(arr.len());
                        for item in arr {
                            let s = item.as_str().ok_or_else(|| {
                                RuntimeError::Tool(
                                    "argument \"artifact_refs\" entries must be strings".into(),
                                )
                            })?;
                            refs.push(s.to_string());
                        }
                        refs
                    }
                };
                let reply_to = match input.get("reply_to") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(
                        value
                            .as_str()
                            .ok_or_else(|| {
                                RuntimeError::Tool("argument \"reply_to\" must be a string".into())
                            })?
                            .to_string(),
                    ),
                };
                let message = store.send_message(crate::AgentMessageDraft {
                    from_agent: from_agent.to_string(),
                    to_agent,
                    kind,
                    summary,
                    body,
                    artifact_refs,
                    reply_to,
                })?;
                let payload = json!({
                    "status": "sent",
                    "message": message,
                });
                Ok((serde_json::to_string(&payload)?, false))
            }
            other => Err(RuntimeError::Tool(format!(
                "unknown agent_message action {other:?}; expected peers, send, or inbox"
            ))),
        }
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
        let start_line =
            optional_u64(input, "start_line")?.map(|v| usize::try_from(v).unwrap_or(usize::MAX));
        let end_line =
            optional_u64(input, "end_line")?.map(|v| usize::try_from(v).unwrap_or(usize::MAX));
        let pattern = optional_str(input, "pattern")?;
        let max_matches =
            optional_u64(input, "max_matches")?.map(|v| usize::try_from(v).unwrap_or(usize::MAX));
        let opts = ReceiptSliceOptions {
            start_line,
            end_line,
            pattern,
            max_matches,
        };
        let bytes = self.memory.read_handle(handle)?;
        if let Some(media_type) = detect_image_media_type(&bytes) {
            if opts.is_selective() {
                return Err(RuntimeError::Tool(format!(
                    "cannot apply text slicing parameters to binary image handle {handle} ({media_type}); omit start_line/end_line/pattern/max_matches to inspect images"
                )));
            }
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
        if !opts.is_selective() {
            return Ok((
                truncate_output(String::from_utf8_lossy(&bytes).into_owned()),
                false,
                Vec::new(),
            ));
        }
        let text = String::from_utf8_lossy(&bytes);
        let slice = slice_receipt_text_raw(&text, &opts)?;
        let range_desc = match (slice.returned_start_line, slice.returned_end_line) {
            (Some(s), Some(e)) => format!("lines {s}-{e}"),
            _ => "0 lines".to_string(),
        };
        let format_header = |truncated: bool| {
            let cap_note = if truncated { " (truncated)" } else { "" };
            if let Some(matched) = slice.matched_lines {
                format!(
                    "[handle {handle} · {} bytes · {} lines · matched {matched}, returned {} ({range_desc}){cap_note}]",
                    slice.total_bytes, slice.total_lines, slice.returned_lines
                )
            } else {
                format!(
                    "[handle {handle} · {} bytes · {} lines · returned {} ({range_desc}){cap_note}]",
                    slice.total_bytes, slice.total_lines, slice.returned_lines
                )
            }
        };
        if slice.text.is_empty() {
            return Ok((format_header(slice.truncated), false, Vec::new()));
        }
        let initial_header = format_header(slice.truncated);
        let needs_byte_truncation =
            initial_header.len() + 1 + slice.text.len() > MAX_TOOL_OUTPUT_BYTES;
        let (header, bounded_text) = if needs_byte_truncation {
            let header = format_header(true);
            let body_budget = MAX_TOOL_OUTPUT_BYTES.saturating_sub(header.len() + 1);
            (header, truncate_output_to(slice.text, body_budget))
        } else {
            (initial_header, slice.text)
        };
        Ok((format!("{header}\n{bounded_text}"), false, Vec::new()))
    }

    fn webfetch(&self, input: &Value) -> Result<(String, bool)> {
        run_webfetch(input, SsrfPolicy::Strict)
    }
}

/// SSRF validation policy. The permissive variant exists only in test builds,
/// so a release binary cannot disable host checks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SsrfPolicy {
    Strict,
    #[cfg(test)]
    AllowLoopback,
}

impl SsrfPolicy {
    fn allows_loopback(self) -> bool {
        match self {
            SsrfPolicy::Strict => false,
            #[cfg(test)]
            SsrfPolicy::AllowLoopback => true,
        }
    }
}

fn run_webfetch(input: &Value, policy: SsrfPolicy) -> Result<(String, bool)> {
    let raw_url = required_str(input, "url")?.trim();
    if raw_url.is_empty() {
        return Err(RuntimeError::Tool("invalid_url: empty url".into()));
    }
    let timeout_ms = optional_u64(input, "timeout_ms")?
        .unwrap_or(DEFAULT_WEBFETCH_TIMEOUT_MS)
        .clamp(1, MAX_WEBFETCH_TIMEOUT_MS);
    // One wall-clock deadline covers every redirect hop. Each hop's request
    // timeout is derived from the remaining budget; ureq applies it to connect
    // and body reads. The pre-connect DNS lookup in `validate_for` is bounded
    // only by the OS resolver and is not covered by this deadline.
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let agent = webfetch_agent();
    let mut url = raw_url.to_string();
    for hop in 0..=MAX_WEBFETCH_REDIRECTS {
        let parsed = validate_for(&url, policy)
            .map_err(|code| RuntimeError::Tool(format!("{code}: {url}")))?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(RuntimeError::Tool("timeout".into()));
        }
        let request = agent
            .get(&parsed.url)
            .config()
            .timeout_global(Some(remaining))
            .build()
            .header("User-Agent", "morpheus/0.1 (+webfetch)")
            .header(
                "Accept",
                "text/html, text/plain, application/json;q=0.9, */*;q=0.1",
            );
        match crate::http::call_ureq(request) {
            Ok(response) => {
                let status = response.status().as_u16();
                if (300..400).contains(&status) {
                    let location =
                        crate::http::response_header(&response, "location").map(str::to_string);
                    let Some(location) = location else {
                        // A 3xx with no Location is not a followable redirect;
                        // report it like any other non-2xx response.
                        return read_webfetch_error(&parsed.url, status, response);
                    };
                    if hop == MAX_WEBFETCH_REDIRECTS {
                        return Err(RuntimeError::Tool("too_many_redirects".into()));
                    }
                    url = resolve_redirect(&parsed.origin, &location)
                        .map_err(|code| RuntimeError::Tool(code.into()))?;
                    continue;
                }
                return read_webfetch_response(&parsed.url, status, response);
            }
            Err(crate::http::SafeUreqError::Status(status, response)) => {
                return read_webfetch_error(&parsed.url, status, *response);
            }
            Err(crate::http::SafeUreqError::Transport(transport)) => {
                let code = if is_webfetch_timeout(&transport) {
                    "timeout".to_string()
                } else {
                    format!("network:{}", webfetch_error_kind(&transport))
                };
                return Err(RuntimeError::Tool(code));
            }
            Err(crate::http::SafeUreqError::MalformedResponse(reason)) => {
                return Err(RuntimeError::Tool(format!(
                    "network:malformed_response: {reason}"
                )));
            }
        }
    }
    Err(RuntimeError::Tool("too_many_redirects".into()))
}

struct ConflictHunk {
    rel_path: String,
    start_line: usize,
    end_line: usize,
    byte_start: usize,
    byte_end: usize,
    ours_label: String,
    base_label: Option<String>,
    theirs_label: String,
    ours_raw: String,
    base_raw: Option<String>,
    theirs_raw: String,
    ends_with_newline: bool,
    uses_crlf: bool,
}

fn count_conflict_lines(raw: &str) -> usize {
    if raw.is_empty() {
        0
    } else {
        raw.lines().count()
    }
}

fn parse_conflict_hunks(
    rel: &str,
    _path: &Path,
    text: &str,
    from_git_index: bool,
    out: &mut Vec<ConflictHunk>,
) -> Result<()> {
    enum State {
        None,
        Ours {
            start_line: usize,
            byte_start: usize,
            ours_label: String,
            ours_start: usize,
        },
        Base {
            start_line: usize,
            byte_start: usize,
            ours_label: String,
            ours_raw: String,
            base_label: String,
            base_start: usize,
        },
        Theirs {
            start_line: usize,
            byte_start: usize,
            ours_label: String,
            ours_raw: String,
            base_label: Option<String>,
            base_raw: Option<String>,
            theirs_start: usize,
        },
    }

    let mut state = State::None;
    let mut saw_conflict = false;
    let mut offset = 0usize;
    let file_uses_crlf = text.contains("\r\n");

    for (idx, raw_line) in text.split_inclusive('\n').enumerate() {
        let line_no = idx + 1;
        let line_start = offset;
        let line_end = offset + raw_line.len();
        offset = line_end;

        let uses_crlf = raw_line.ends_with("\r\n");
        let ends_with_newline = raw_line.ends_with('\n');
        let stripped = raw_line
            .strip_suffix("\r\n")
            .or_else(|| raw_line.strip_suffix('\n'))
            .unwrap_or(raw_line);

        if let Some(label) = stripped.strip_prefix("<<<<<<<") {
            if !matches!(state, State::None) {
                return Err(RuntimeError::Tool(format!(
                    "nested or malformed conflict marker `<<<<<<<` at {rel}:{line_no}; resolve manually"
                )));
            }
            saw_conflict = true;
            state = State::Ours {
                start_line: line_no,
                byte_start: line_start,
                ours_label: label.trim().to_string(),
                ours_start: line_end,
            };
        } else if let Some(label) = stripped.strip_prefix("|||||||") {
            match state {
                State::Ours {
                    start_line,
                    byte_start,
                    ours_label,
                    ours_start,
                } => {
                    let ours_raw = text[ours_start..line_start].to_string();
                    state = State::Base {
                        start_line,
                        byte_start,
                        ours_label,
                        ours_raw,
                        base_label: label.trim().to_string(),
                        base_start: line_end,
                    };
                }
                State::Base { .. } | State::Theirs { .. } => {
                    return Err(RuntimeError::Tool(format!(
                        "malformed conflict marker `|||||||` at {rel}:{line_no}; resolve manually"
                    )));
                }
                State::None => {}
            }
        } else if stripped == "=======" {
            match state {
                State::Ours {
                    start_line,
                    byte_start,
                    ours_label,
                    ours_start,
                } => {
                    let ours_raw = text[ours_start..line_start].to_string();
                    state = State::Theirs {
                        start_line,
                        byte_start,
                        ours_label,
                        ours_raw,
                        base_label: None,
                        base_raw: None,
                        theirs_start: line_end,
                    };
                }
                State::Base {
                    start_line,
                    byte_start,
                    ours_label,
                    ours_raw,
                    base_label,
                    base_start,
                } => {
                    let base_raw = text[base_start..line_start].to_string();
                    state = State::Theirs {
                        start_line,
                        byte_start,
                        ours_label,
                        ours_raw,
                        base_label: Some(base_label),
                        base_raw: Some(base_raw),
                        theirs_start: line_end,
                    };
                }
                State::Theirs { .. } => {
                    return Err(RuntimeError::Tool(format!(
                        "malformed conflict marker `=======` at {rel}:{line_no}; resolve manually"
                    )));
                }
                State::None => {}
            }
        } else if let Some(label) = stripped.strip_prefix(">>>>>>>") {
            match state {
                State::Theirs {
                    start_line,
                    byte_start,
                    ours_label,
                    ours_raw,
                    base_label,
                    base_raw,
                    theirs_start,
                } => {
                    let theirs_raw = text[theirs_start..line_start].to_string();
                    let hunk_uses_crlf = uses_crlf
                        || file_uses_crlf
                        || ours_raw.contains("\r\n")
                        || base_raw.as_deref().is_some_and(|b| b.contains("\r\n"))
                        || theirs_raw.contains("\r\n");
                    out.push(ConflictHunk {
                        rel_path: rel.to_string(),
                        start_line,
                        end_line: line_no,
                        byte_start,
                        byte_end: line_end,
                        ours_label,
                        base_label,
                        theirs_label: label.trim().to_string(),
                        ours_raw,
                        base_raw,
                        theirs_raw,
                        ends_with_newline,
                        uses_crlf: hunk_uses_crlf,
                    });
                    state = State::None;
                }
                State::Ours { .. } | State::Base { .. } => {
                    return Err(RuntimeError::Tool(format!(
                        "malformed conflict marker `>>>>>>>` at {rel}:{line_no}; resolve manually"
                    )));
                }
                State::None => {
                    if saw_conflict || from_git_index {
                        return Err(RuntimeError::Tool(format!(
                            "stray conflict marker `>>>>>>>` at {rel}:{line_no}; resolve manually"
                        )));
                    }
                }
            }
        }
    }

    if !matches!(state, State::None) {
        return Err(RuntimeError::Tool(format!(
            "unclosed conflict marker in {rel}; resolve manually"
        )));
    }
    Ok(())
}

fn validate_github_api_base(raw: &str) -> Result<String> {
    let candidate = raw.trim().trim_end_matches('/');
    let (is_http, rest) = if let Some(rest) = candidate.strip_prefix("https://") {
        (false, rest)
    } else if let Some(rest) = candidate.strip_prefix("http://") {
        (true, rest)
    } else {
        return Err(RuntimeError::Tool(
            "invalid MORPHEUS_GITHUB_API URL: expected https:// (or http:// for loopback only)"
                .into(),
        ));
    };
    if candidate
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '?' | '#' | '@' | '\\'))
    {
        return Err(RuntimeError::Tool(
            "invalid MORPHEUS_GITHUB_API URL: forbidden characters (whitespace, control, '?', '#', '@', or '\\')"
                .into(),
        ));
    }
    let (authority, path_rest) = rest.split_once('/').unwrap_or((rest, ""));
    if authority.is_empty() {
        return Err(RuntimeError::Tool(
            "invalid MORPHEUS_GITHUB_API URL: missing host".into(),
        ));
    }
    if path_rest.split('/').any(|seg| seg == "..") {
        return Err(RuntimeError::Tool(
            "invalid MORPHEUS_GITHUB_API URL: path traversal segment '..' is not allowed".into(),
        ));
    }
    let host = if authority.starts_with('[') {
        let Some(close) = authority.find(']') else {
            return Err(RuntimeError::Tool(
                "invalid MORPHEUS_GITHUB_API URL: unclosed IPv6 literal".into(),
            ));
        };
        let after = &authority[close + 1..];
        if !after.is_empty() {
            let Some(port) = after.strip_prefix(':') else {
                return Err(RuntimeError::Tool(
                    "invalid MORPHEUS_GITHUB_API URL: invalid authority after IPv6 literal".into(),
                ));
            };
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return Err(RuntimeError::Tool(
                    "invalid MORPHEUS_GITHUB_API URL: invalid port".into(),
                ));
            }
        }
        &authority[..=close]
    } else {
        let mut parts = authority.split(':');
        let host_part = parts.next().unwrap_or("");
        if let Some(port) = parts.next() {
            if port.is_empty()
                || !port.bytes().all(|b| b.is_ascii_digit())
                || parts.next().is_some()
            {
                return Err(RuntimeError::Tool(
                    "invalid MORPHEUS_GITHUB_API URL: invalid host:port authority".into(),
                ));
            }
        }
        if host_part.is_empty() {
            return Err(RuntimeError::Tool(
                "invalid MORPHEUS_GITHUB_API URL: empty host".into(),
            ));
        }
        host_part
    };
    if is_http {
        let is_loopback =
            host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]";
        if !is_loopback {
            return Err(RuntimeError::Tool(
                "refusing cleartext http:// MORPHEUS_GITHUB_API for non-loopback host; use https://"
                    .into(),
            ));
        }
    }
    Ok(candidate.to_string())
}

fn resolve_github_origin_repo(workspace_root: &Path) -> Option<String> {
    const MAX_GIT_CONFIG_BYTES: u64 = 256 * 1024;
    const MAX_GIT_PTR_BYTES: u64 = 8192;
    let canonical_ws = std::fs::canonicalize(workspace_root).ok()?;
    let git_path = workspace_root.join(".git");
    let git_meta = std::fs::symlink_metadata(&git_path).ok()?;
    if git_meta.file_type().is_symlink() {
        return None;
    }

    let validate_regular_config = |path: &Path, require_in_ws: bool| -> Option<PathBuf> {
        let cfg_meta = std::fs::symlink_metadata(path).ok()?;
        if cfg_meta.file_type().is_symlink()
            || !cfg_meta.file_type().is_file()
            || cfg_meta.len() > MAX_GIT_CONFIG_BYTES
        {
            return None;
        }
        let canonical_cfg = std::fs::canonicalize(path).ok()?;
        if require_in_ws && !canonical_cfg.starts_with(&canonical_ws) {
            return None;
        }
        Some(canonical_cfg)
    };

    let config_path = if git_meta.file_type().is_dir() {
        validate_regular_config(&git_path.join("config"), true)?
    } else if git_meta.file_type().is_file() {
        if git_meta.len() > MAX_GIT_PTR_BYTES {
            return None;
        }
        let content = std::fs::read_to_string(&git_path).ok()?;
        let gitdir = content
            .lines()
            .find_map(|l| l.trim().strip_prefix("gitdir:"))?
            .trim();
        if gitdir.is_empty() || gitdir.chars().any(|c| c == '\0' || c.is_control()) {
            return None;
        }
        let candidate = if Path::new(gitdir).is_absolute() {
            PathBuf::from(gitdir)
        } else {
            workspace_root.join(gitdir)
        };
        let resolved = std::fs::canonicalize(&candidate).ok()?;
        if !resolved.is_dir() {
            return None;
        }
        let head_meta = std::fs::symlink_metadata(resolved.join("HEAD")).ok()?;
        if head_meta.file_type().is_symlink() || !head_meta.file_type().is_file() {
            return None;
        }
        let in_workspace = resolved.starts_with(&canonical_ws);
        let canonical_dot_git = std::fs::canonicalize(&git_path).ok()?;
        let is_linked_worktree = (|| -> Option<bool> {
            let backlink_path = resolved.join("gitdir");
            let bl_meta = std::fs::symlink_metadata(&backlink_path).ok()?;
            if bl_meta.file_type().is_symlink()
                || !bl_meta.file_type().is_file()
                || bl_meta.len() > MAX_GIT_PTR_BYTES
            {
                return Some(false);
            }
            let bl_text = std::fs::read_to_string(&backlink_path).ok()?;
            let bl_target = bl_text.lines().next()?.trim();
            if bl_target.is_empty() || bl_target.chars().any(|c| c == '\0' || c.is_control()) {
                return Some(false);
            }
            let bl_candidate = if Path::new(bl_target).is_absolute() {
                PathBuf::from(bl_target)
            } else {
                resolved.join(bl_target)
            };
            let bl_resolved = std::fs::canonicalize(&bl_candidate).ok()?;
            Some(bl_resolved == canonical_dot_git)
        })()
        .unwrap_or(false);

        if !in_workspace && !is_linked_worktree {
            return None;
        }

        let require_in_ws = in_workspace || !is_linked_worktree;
        let direct_config = resolved.join("config");
        match std::fs::symlink_metadata(&direct_config) {
            Ok(_) => validate_regular_config(&direct_config, require_in_ws)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let commondir_path = resolved.join("commondir");
                let cd_meta = std::fs::symlink_metadata(&commondir_path).ok()?;
                if cd_meta.file_type().is_symlink()
                    || !cd_meta.file_type().is_file()
                    || cd_meta.len() > MAX_GIT_PTR_BYTES
                {
                    return None;
                }
                let cd_text = std::fs::read_to_string(&commondir_path).ok()?;
                let cd_target = cd_text.lines().next()?.trim();
                if cd_target.is_empty() || cd_target.chars().any(|c| c == '\0' || c.is_control()) {
                    return None;
                }
                let cd_candidate = if Path::new(cd_target).is_absolute() {
                    PathBuf::from(cd_target)
                } else {
                    resolved.join(cd_target)
                };
                let cd_resolved = std::fs::canonicalize(&cd_candidate).ok()?;
                if !cd_resolved.is_dir() {
                    return None;
                }
                if in_workspace {
                    if !cd_resolved.starts_with(&canonical_ws) {
                        return None;
                    }
                } else {
                    let wt_parent_dir = cd_resolved.join("worktrees");
                    let wt_meta = std::fs::symlink_metadata(&wt_parent_dir).ok()?;
                    if wt_meta.file_type().is_symlink() || !wt_meta.file_type().is_dir() {
                        return None;
                    }
                    let canon_wt_parent = std::fs::canonicalize(&wt_parent_dir).ok()?;
                    if resolved.parent() != Some(canon_wt_parent.as_path()) {
                        return None;
                    }
                }
                validate_regular_config(&cd_resolved.join("config"), require_in_ws)?
            }
            Err(_) => return None,
        }
    } else {
        return None;
    };
    let text = std::fs::read_to_string(&config_path).ok()?;
    let mut in_origin = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_origin = line == "[remote \"origin\"]";
            continue;
        }
        if in_origin {
            if let Some((key, value)) = line.split_once('=') {
                if key.trim().eq_ignore_ascii_case("url") {
                    if let Some(repo) = parse_github_repo_from_url(value.trim()) {
                        return Some(repo);
                    }
                }
            }
        }
    }
    None
}

fn parse_github_repo_from_url(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("http://github.com/"))
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
        .or_else(|| url.strip_prefix("git@github.com:"))?;
    let trimmed = rest.trim_end_matches('/').trim_end_matches(".git");
    crate::issues::valid_repo(trimmed).then(|| trimmed.to_string())
}

fn github_http_agent() -> ureq::Agent {
    let timeout = Duration::from_secs(10);
    crate::http::hardened_agent_config()
        .timeout_connect(Some(timeout))
        .timeout_per_read(Some(timeout))
        .timeout_per_write(Some(timeout))
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .redirect_auth_headers(ureq::config::RedirectAuthHeaders::Never)
        .build()
        .into()
}

fn scrub_secret_token(msg: &str, token: Option<&str>) -> String {
    let Some(raw_tok) = token else {
        return msg.to_string();
    };
    if raw_tok.is_empty() || msg.is_empty() {
        return msg.to_string();
    }
    let mut cleaned = msg.replace(raw_tok, "[REDACTED]");
    let trimmed = raw_tok.trim();
    if !trimmed.is_empty() && trimmed != raw_tok {
        cleaned = cleaned.replace(trimmed, "[REDACTED]");
    }
    if let Ok(escaped) = serde_json::to_string(raw_tok) {
        let inner = escaped
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(&escaped);
        if !inner.is_empty() && inner != raw_tok && inner != trimmed {
            cleaned = cleaned.replace(inner, "[REDACTED]");
        }
    }
    if !trimmed.is_empty() && trimmed != raw_tok {
        if let Ok(escaped) = serde_json::to_string(trimmed) {
            let inner = escaped
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(&escaped);
            if !inner.is_empty() && inner != raw_tok && inner != trimmed {
                cleaned = cleaned.replace(inner, "[REDACTED]");
            }
        }
    }
    cleaned
}

fn github_get_json(agent: &ureq::Agent, url: &str, token: Option<&str>) -> Result<Value> {
    let mut req = agent
        .get(url)
        .header("User-Agent", "morpheus-runtime")
        .header("Accept", "application/vnd.github+json");
    if let Some(tok) = token.filter(|t| !t.trim().is_empty()) {
        req = req.header("Authorization", &format!("Bearer {}", tok.trim()));
    }
    let response = crate::http::call_ureq(req).map_err(|err| {
        let raw_msg = match err {
            crate::http::SafeUreqError::Status(code, resp) => {
                let bytes = read_webfetch_body(*resp).unwrap_or_default();
                let scrubbed_body = scrub_secret_token(&String::from_utf8_lossy(&bytes), token);
                let preview = sanitize_remote_text(&scrubbed_body, 300);
                format!("GitHub API HTTP {code} for {url}: {preview}")
            }
            crate::http::SafeUreqError::Transport(e) => {
                format!("GitHub API transport error for {url}: {e}")
            }
            crate::http::SafeUreqError::MalformedResponse(reason) => {
                format!("GitHub API malformed response for {url}: {reason}")
            }
        };
        RuntimeError::Tool(scrub_secret_token(&raw_msg, token))
    })?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        let location = crate::http::response_header(&response, "location")
            .map(|loc| {
                let scrubbed = scrub_secret_token(loc, token);
                sanitize_remote_text(&scrubbed, 300)
            })
            .filter(|loc| !loc.is_empty());
        let loc_suffix = location
            .map(|loc| format!(" (Location: {loc})"))
            .unwrap_or_default();
        let body_bytes = read_webfetch_body(response).unwrap_or_default();
        let scrubbed_body = scrub_secret_token(&String::from_utf8_lossy(&body_bytes), token);
        let body_preview = sanitize_remote_text(&scrubbed_body, 300);
        let msg = if body_preview.trim().is_empty() {
            format!("GitHub API HTTP {status} for {url}{loc_suffix}")
        } else {
            format!("GitHub API HTTP {status} for {url}{loc_suffix}: {body_preview}")
        };
        return Err(RuntimeError::Tool(scrub_secret_token(&msg, token)));
    }
    let bytes = read_webfetch_body(response).map_err(|e| {
        RuntimeError::Tool(scrub_secret_token(
            &format!("failed reading GitHub API response: {e}"),
            token,
        ))
    })?;
    if bytes.len() > MAX_WEBFETCH_BYTES {
        return Err(RuntimeError::Tool(scrub_secret_token(
            &format!("GitHub API response for {url} exceeded {MAX_WEBFETCH_BYTES} bytes"),
            token,
        )));
    }
    serde_json::from_slice(&bytes).map_err(|e| {
        RuntimeError::Tool(scrub_secret_token(
            &format!("invalid JSON from GitHub API: {e}"),
            token,
        ))
    })
}

fn consume_string_terminated_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(next) = chars.next() {
        if next == '\x07' || next == '\u{009c}' {
            break;
        }
        if next == '\x1b' && chars.peek() == Some(&'\\') {
            let _ = chars.next();
            break;
        }
    }
}

fn sanitize_remote_text(raw: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_bytes));
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // Strip ANSI CSI, OSC, DCS/SOS/PM/APC, nF, and 2-byte ESC sequences.
            match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    let _ = chars.next();
                    consume_string_terminated_escape(&mut chars);
                }
                Some(next) if (' '..='/').contains(&next) => {
                    // nF sequence: intermediate bytes 0x20..=0x2F followed by final byte 0x30..=0x7E.
                    while let Some(&b) = chars.peek() {
                        if (' '..='/').contains(&b) {
                            let _ = chars.next();
                        } else {
                            if ('0'..='~').contains(&b) {
                                let _ = chars.next();
                            }
                            break;
                        }
                    }
                }
                Some(next) if ('0'..='~').contains(&next) => {
                    let _ = chars.next();
                }
                _ => {}
            }
            continue;
        }
        if c == '\u{009b}' {
            // 8-bit CSI
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
            continue;
        }
        if matches!(
            c,
            '\u{009d}' | '\u{0090}' | '\u{0098}' | '\u{009e}' | '\u{009f}'
        ) {
            // 8-bit OSC / DCS / SOS / PM / APC
            consume_string_terminated_escape(&mut chars);
            continue;
        }
        if matches!(
            c,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
        ) {
            continue;
        }
        if c == '\r' {
            continue;
        }
        if c.is_control() && c != '\n' && c != '\t' {
            continue;
        }
        if out.len() + c.len_utf8() > max_bytes {
            out.push('…');
            break;
        }
        out.push(c);
    }
    out
}

fn parse_memory_as_of_ms(raw: &str) -> Result<u64> {
    let trimmed = raw.trim();
    if let Ok(ms) = trimmed.parse::<u64>() {
        return Ok(ms);
    }
    crate::sessions::parse_since_unix_ms(trimmed, crate::now_unix_ms()).ok_or_else(|| {
        RuntimeError::Tool(format!(
            "invalid `as_of` timestamp `{trimmed}` (expected unix_ms, YYYY-MM-DD, or duration like 7d)"
        ))
    })
}

fn parse_session_uri_query(rest: &str) -> (&str, Vec<(String, String)>) {
    let Some((path, query)) = rest.split_once('?') else {
        return (rest, Vec::new());
    };
    let mut params = Vec::new();
    for pair in query.split('&') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k.trim(), v.trim()),
            None => (pair, "1"),
        };
        if !k.is_empty() {
            params.push((k.to_ascii_lowercase(), v.to_string()));
        }
    }
    (path, params)
}

fn query_param<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty())
}

fn is_uri_truthy(val: &str) -> bool {
    matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn parse_session_turn_range(raw: &str) -> Result<(usize, usize)> {
    let trimmed = raw.trim();
    if let Some((a, b)) = trimmed.split_once('-') {
        let from: usize = a.trim().parse().map_err(|_| {
            RuntimeError::Tool(format!("invalid turn range `{trimmed}` in session:// URI"))
        })?;
        let to: usize = b.trim().parse().map_err(|_| {
            RuntimeError::Tool(format!("invalid turn range `{trimmed}` in session:// URI"))
        })?;
        if from == 0 || to == 0 {
            return Err(RuntimeError::Tool(
                "session:// turn numbers are 1-based and must be >= 1".into(),
            ));
        }
        Ok((from.min(to), from.max(to)))
    } else {
        let n: usize = trimmed.parse().map_err(|_| {
            RuntimeError::Tool(format!("invalid turn index `{trimmed}` in session:// URI"))
        })?;
        if n == 0 {
            return Err(RuntimeError::Tool(
                "session:// turn numbers are 1-based and must be >= 1".into(),
            ));
        }
        Ok((n, n))
    }
}

#[cfg(test)]
fn webfetch_for_test(input: &Value, allow_private: bool) -> Result<(String, bool)> {
    let policy = if allow_private {
        SsrfPolicy::AllowLoopback
    } else {
        SsrfPolicy::Strict
    };
    run_webfetch(input, policy)
}

/// Dedicated client for `webfetch`: redirects are disabled so every hop can be
/// revalidated by [`validate_for`] before the next request. Deliberately
/// separate from the provider client so a slow fetch cannot evict a warm
/// model-API connection.
fn webfetch_agent() -> ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT
        .get_or_init(|| {
            crate::http::hardened_agent_config()
                .max_redirects(0)
                .timeout_connect(Some(Duration::from_secs(10)))
                .max_idle_connections(4)
                .build()
                .into()
        })
        .clone()
}

struct WebUrl {
    host: String,
    port: u16,
    origin: String,
    url: String,
}

fn strip_http_scheme(raw: &str) -> Option<(&'static str, &str)> {
    if raw
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        Some(("https", &raw[8..]))
    } else if raw
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
    {
        Some(("http", &raw[7..]))
    } else {
        None
    }
}

/// Normalize a host before it is both validated and connected to, so the
/// resolver and ureq's URL parser cannot disagree about which host is meant.
///
/// Lowercases, strips exactly one trailing dot, and rejects percent escapes and
/// non-ASCII names. Literal IPs are accepted (they are ASCII by definition).
fn normalize_host(host: &str) -> std::result::Result<String, &'static str> {
    let lower = host.to_ascii_lowercase();
    let host = lower.strip_suffix('.').unwrap_or(&lower);
    // A second trailing dot would let the two parsers disagree again.
    if host.is_empty() || host.ends_with('.') || host.contains('%') {
        return Err("blocked_host");
    }
    if host.parse::<IpAddr>().is_ok() {
        return Ok(host.to_string());
    }
    if !host.is_ascii() {
        return Err("blocked_host");
    }
    Ok(host.to_string())
}

/// Parse, normalize, and structurally validate an absolute http(s) URL.
/// Rejects control characters, whitespace, userinfo, and anything but
/// http/https (scheme is case-insensitive).
fn parse_http_url(raw: &str) -> std::result::Result<WebUrl, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err("invalid_url");
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("invalid_url");
    }
    let (scheme, rest) = strip_http_scheme(trimmed).ok_or("invalid_url")?;
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let tail = &rest[auth_end..];
    if authority.is_empty() || authority.contains('@') {
        return Err("invalid_url");
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (raw_host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let close = stripped.find(']').ok_or("invalid_url")?;
        let host = &stripped[..close];
        let after = &stripped[close + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>().map_err(|_| "invalid_url")?
        } else if after.is_empty() {
            default_port
        } else {
            return Err("invalid_url");
        };
        (host, port)
    } else if let Some((host, p)) = authority.rsplit_once(':') {
        let port = p.parse::<u16>().map_err(|_| "invalid_url")?;
        (host, port)
    } else {
        (authority, default_port)
    };
    let host = normalize_host(raw_host)?;
    let host_in_authority = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let authority = if port == default_port {
        host_in_authority
    } else {
        format!("{host_in_authority}:{port}")
    };
    let origin = format!("{scheme}://{authority}");
    Ok(WebUrl {
        host,
        port,
        origin: origin.clone(),
        url: format!("{origin}{tail}"),
    })
}

/// Strict production validation: reject loopback, private, link-local,
/// unspecified, and multicast targets.
///
/// DNS is resolved here and every resulting address must pass. Resolution
/// failure fails closed (`blocked_host`) because an unresolvable name cannot be
/// proven safe. The connection still resolves independently, so a DNS-rebinding
/// TOCTOU window remains; fully closing it needs a resolver pinned to the
/// validated address.
#[cfg(test)]
fn validate_url(raw: &str) -> std::result::Result<(), &'static str> {
    validate_for(raw, SsrfPolicy::Strict).map(|_| ())
}

fn validate_for(raw: &str, policy: SsrfPolicy) -> std::result::Result<WebUrl, &'static str> {
    let parsed = parse_http_url(raw)?;
    if host_name_is_blocked(&parsed.host) {
        return Err("blocked_host");
    }
    let addresses = (parsed.host.as_str(), parsed.port)
        .to_socket_addrs()
        .map_err(|_| "blocked_host")?;
    for address in addresses {
        let ip = address.ip();
        if policy.allows_loopback() && ip_is_loopback(ip) {
            continue;
        }
        if ip_is_blocked(ip) {
            return Err("blocked_host");
        }
    }
    Ok(parsed)
}

fn host_name_is_blocked(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
}

fn ip_is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

fn ip_is_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || octets[0] == 0
                // Carrier-grade NAT 100.64.0.0/10.
                || (octets[0] == 100 && (octets[1] & 0xc0) == 64)
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return ip_is_blocked(IpAddr::V4(mapped));
            }
            let segments = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                // Unique local fc00::/7 and link-local fe80::/10.
                || (segments[0] & 0xfe00) == 0xfc00
                || (segments[0] & 0xffc0) == 0xfe80
        }
    }
}

fn resolve_redirect(
    base_origin: &str,
    location: &str,
) -> std::result::Result<String, &'static str> {
    let location = location.trim();
    if location.is_empty() {
        return Err("bad_redirect");
    }
    if strip_http_scheme(location).is_some() {
        return Ok(location.to_string());
    }
    if location.starts_with('/') {
        return Ok(format!("{base_origin}{location}"));
    }
    Err("bad_redirect")
}

fn is_webfetch_timeout(transport: &ureq::Error) -> bool {
    match transport {
        ureq::Error::Timeout(_) => true,
        ureq::Error::Io(io) => matches!(
            io.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        ),
        _ => false,
    }
}

fn webfetch_error_kind(transport: &ureq::Error) -> &'static str {
    match transport {
        ureq::Error::HostNotFound => "Dns",
        ureq::Error::ConnectionFailed => "ConnectionFailed",
        ureq::Error::Io(_) => "Io",
        ureq::Error::Timeout(_) => "Timeout",
        ureq::Error::Protocol(_) | ureq::Error::LargeResponseHeader(_, _) => "Protocol",
        ureq::Error::BadUri(_) => "InvalidUrl",
        ureq::Error::TooManyRedirects => "TooManyRedirects",
        ureq::Error::ConnectProxyFailed(_) | ureq::Error::InvalidProxyUrl => "ProxyFailed",
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) | ureq::Error::TlsRequired => "Tls",
        _ => "Transport",
    }
}

fn read_webfetch_response(
    url: &str,
    status: u16,
    response: crate::http::HttpResponse,
) -> Result<(String, bool)> {
    if !(200..300).contains(&status) {
        return read_webfetch_error(url, status, response);
    }
    let content_type = crate::http::response_header(&response, "content-type")
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let lower_type = content_type.to_ascii_lowercase();
    let bytes = read_webfetch_body(response).map_err(|err| {
        if err.kind() == std::io::ErrorKind::TimedOut
            || err.kind() == std::io::ErrorKind::WouldBlock
            || err
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<ureq::Error>())
                .is_some_and(is_webfetch_timeout)
        {
            RuntimeError::Tool("timeout".into())
        } else {
            RuntimeError::Tool(format!("network:{:?}", err.kind()))
        }
    })?;
    // Convert first, then cap the final text: lossy UTF-8 can expand invalid
    // bytes to 3-byte replacement characters, so the raw byte length alone is
    // not enough to guarantee the body cap.
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let over_cap = bytes.len() > MAX_WEBFETCH_BYTES || text.len() > MAX_WEBFETCH_BYTES;
    let body = if text.len() > MAX_WEBFETCH_BYTES {
        truncate_char_boundary(&text, MAX_WEBFETCH_BYTES)
    } else {
        text
    };
    let body = if lower_type.contains("text/html") {
        html_to_text(&body)
    } else if lower_type.starts_with("image/") || lower_type.starts_with("application/octet-stream")
    {
        return Err(RuntimeError::Tool(format!(
            "unsupported_content_type:{content_type}"
        )));
    } else {
        body
    };
    let content_token = if content_type.is_empty() {
        String::new()
    } else {
        format!(" {content_type}")
    };
    let mut output = format!("{url} -> {status}{content_token}\n\n{body}");
    if over_cap {
        output.push_str(&format!("\n\n[truncated at {MAX_WEBFETCH_BYTES} bytes]"));
    }
    Ok((output, false))
}

fn read_webfetch_error(
    url: &str,
    status: u16,
    response: crate::http::HttpResponse,
) -> Result<(String, bool)> {
    let bytes = read_webfetch_body(response).unwrap_or_default();
    let preview = truncate_char_boundary(&String::from_utf8_lossy(&bytes), 2048);
    Ok((
        format!("{url} -> {status}\n\nhttp_status:{status}\n{preview}"),
        true,
    ))
}

/// Read at most `MAX_WEBFETCH_BYTES + 1` bytes so overflow is detectable
/// without ever buffering more than one byte past the hard cap.
fn read_webfetch_body(response: crate::http::HttpResponse) -> std::io::Result<Vec<u8>> {
    let mut reader = response.into_body().into_reader();
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = reader.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        let remaining = MAX_WEBFETCH_BYTES + 1 - bytes.len();
        let take = remaining.min(read);
        bytes.extend_from_slice(&chunk[..take]);
        if take < read || bytes.len() > MAX_WEBFETCH_BYTES {
            break;
        }
    }
    Ok(bytes)
}

fn truncate_char_boundary(text: &str, max_bytes: usize) -> String {
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Reduce HTML to readable text. Bounded by the already-capped input and
/// linear in its length (each scan advances the cursor).
fn html_to_text(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut raw = String::with_capacity(html.len());
    let mut index = 0;
    while index < html.len() {
        let Some(open_rel) = lower[index..].find('<') else {
            raw.push_str(&html[index..]);
            break;
        };
        let open = index + open_rel;
        raw.push_str(&html[index..open]);
        if matches!(tag_name_at(&lower, open), Some("script" | "style")) {
            let name = tag_name_at(&lower, open).unwrap_or("");
            let closing = format!("</{name}");
            if let Some(close_rel) = lower[open..].find(&closing) {
                let after_close = open + close_rel;
                index = match lower[after_close..].find('>') {
                    Some(gt) => after_close + gt + 1,
                    None => html.len(),
                };
            } else {
                index = html.len();
            }
            raw.push(' ');
            continue;
        }
        index = match lower[open..].find('>') {
            Some(gt) => open + gt + 1,
            None => html.len(),
        };
        raw.push(' ');
    }
    let decoded = raw
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    let mut collapsed = String::with_capacity(decoded.len());
    let mut pending_space = false;
    for ch in decoded.chars() {
        if ch.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !collapsed.is_empty() {
                collapsed.push(' ');
            }
            pending_space = false;
            collapsed.push(ch);
        }
    }
    collapsed
}

fn tag_name_at(lower: &str, open: usize) -> Option<&str> {
    let rest = lower.get(open + 1..)?;
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    let end = rest
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    if end == 0 {
        None
    } else {
        Some(&rest[..end])
    }
}

fn required_str<'v>(input: &'v Value, key: &str) -> Result<&'v str> {
    input
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| RuntimeError::Tool(format!("missing string argument {key:?}")))
}

fn optional_str<'v>(input: &'v Value, key: &str) -> Result<Option<&'v str>> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .map(Some)
            .ok_or_else(|| RuntimeError::Tool(format!("argument {key:?} must be a string"))),
    }
}

fn optional_u64(input: &Value, key: &str) -> Result<Option<u64>> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_u64().map(Some).ok_or_else(|| {
            RuntimeError::Tool(format!("argument {key:?} must be a non-negative integer"))
        }),
    }
}

fn optional_bool(input: &Value, key: &str) -> Result<Option<bool>> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(RuntimeError::Tool(format!(
            "argument {key:?} must be a boolean"
        ))),
    }
}

fn format_compact_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if b < MIB {
        format!("{:.1} KiB", b / KIB)
    } else if b < GIB {
        format!("{:.1} MiB", b / MIB)
    } else {
        format!("{:.1} GiB", b / GIB)
    }
}

fn has_hashline_edit_fields(item: &Value) -> bool {
    ["anchor", "end_anchor", "op", "after", "before"]
        .iter()
        .any(|k| item.get(*k).is_some_and(|v| !v.is_null()))
}

fn parse_hashline_edit_item(
    item: &Value,
    batch_idx: Option<usize>,
) -> Result<crate::hashline::HashlineOp> {
    let prefix = match batch_idx {
        Some(idx) => format!("edits[{idx}]"),
        None => "edit".to_string(),
    };
    let after = optional_str(item, "after")?;
    let before = optional_str(item, "before")?;
    let anchor = optional_str(item, "anchor")?;
    let end_anchor = optional_str(item, "end_anchor")?;
    let op = optional_str(item, "op")?;
    let content = match (
        optional_str(item, "content")?,
        optional_str(item, "new_string")?,
    ) {
        (Some(c), _) => Some(c),
        (None, Some(n)) => Some(n),
        (None, None) => None,
    };

    if after.is_some() && before.is_some() {
        return Err(RuntimeError::Tool(format!(
            "{prefix}: cannot specify both `after` and `before`"
        )));
    }
    if let Some(after_raw) = after {
        if anchor.is_some() || end_anchor.is_some() {
            return Err(RuntimeError::Tool(format!(
                "{prefix}: `after` cannot be combined with `anchor` or `end_anchor`"
            )));
        }
        if op.is_some_and(|o| o != "insert_after") {
            return Err(RuntimeError::Tool(format!(
                "{prefix}: `after` conflicts with op={:?}",
                op.unwrap_or_default()
            )));
        }
        let body = content.ok_or_else(|| {
            RuntimeError::Tool(format!(
                "{prefix}: `after` requires `content` (or `new_string`)"
            ))
        })?;
        return Ok(crate::hashline::HashlineOp::InsertAfter {
            anchor: crate::hashline::parse_anchor(after_raw)?,
            content: body.to_string(),
        });
    }
    if let Some(before_raw) = before {
        if anchor.is_some() || end_anchor.is_some() {
            return Err(RuntimeError::Tool(format!(
                "{prefix}: `before` cannot be combined with `anchor` or `end_anchor`"
            )));
        }
        if op.is_some_and(|o| o != "insert_before") {
            return Err(RuntimeError::Tool(format!(
                "{prefix}: `before` conflicts with op={:?}",
                op.unwrap_or_default()
            )));
        }
        let body = content.ok_or_else(|| {
            RuntimeError::Tool(format!(
                "{prefix}: `before` requires `content` (or `new_string`)"
            ))
        })?;
        return Ok(crate::hashline::HashlineOp::InsertBefore {
            anchor: crate::hashline::parse_anchor(before_raw)?,
            content: body.to_string(),
        });
    }

    let start_raw = anchor.ok_or_else(|| {
        RuntimeError::Tool(format!(
            "{prefix}: missing `anchor` (or `after`/`before`) for hashline edit"
        ))
    })?;
    let start = crate::hashline::parse_anchor(start_raw)?;
    match op.unwrap_or("replace") {
        "replace" => {
            let end = end_anchor
                .map(crate::hashline::parse_anchor)
                .transpose()?;
            let body = content.ok_or_else(|| {
                RuntimeError::Tool(format!(
                    "{prefix}: replace requires `content` (or `new_string`)"
                ))
            })?;
            Ok(crate::hashline::HashlineOp::Replace {
                start,
                end,
                content: body.to_string(),
            })
        }
        "insert_after" => {
            if end_anchor.is_some() {
                return Err(RuntimeError::Tool(format!(
                    "{prefix}: insert_after does not accept `end_anchor`"
                )));
            }
            let body = content.ok_or_else(|| {
                RuntimeError::Tool(format!(
                    "{prefix}: insert_after requires `content` (or `new_string`)"
                ))
            })?;
            Ok(crate::hashline::HashlineOp::InsertAfter {
                anchor: start,
                content: body.to_string(),
            })
        }
        "insert_before" => {
            if end_anchor.is_some() {
                return Err(RuntimeError::Tool(format!(
                    "{prefix}: insert_before does not accept `end_anchor`"
                )));
            }
            let body = content.ok_or_else(|| {
                RuntimeError::Tool(format!(
                    "{prefix}: insert_before requires `content` (or `new_string`)"
                ))
            })?;
            Ok(crate::hashline::HashlineOp::InsertBefore {
                anchor: start,
                content: body.to_string(),
            })
        }
        "delete" => {
            let end = end_anchor
                .map(crate::hashline::parse_anchor)
                .transpose()?;
            Ok(crate::hashline::HashlineOp::Delete { start, end })
        }
        other => Err(RuntimeError::Tool(format!(
            "{prefix}: unsupported op {other:?} (expected replace, insert_after, insert_before, or delete)"
        ))),
    }
}

/// Frame a task with the role brief used for every delegated child run.
///
/// Both the `dispatch` tool and the deterministic plan runner build their child
/// tasks through this function, so a planned step and a model-chosen dispatch
/// carry the exact same instructions.
pub fn delegation_task(role: &str, task: &str) -> String {
    let role_brief = match role {
        "implementer" => {
            "You are the Morpheus implementer. You have write and test authority for this task. Keep the change scoped, run the relevant tests, and report exactly what changed, what passed or failed, and the evidence the reviewer needs."
        }
        "reviewer" => {
            "You are the Morpheus reviewer. You are read-only: never edit files. Review the full work — the implementation report, the actual diff/files, and the test evidence — synthesize the findings, and red-team it adversarially. Reproduce failures when possible. Return only one JSON object: {\"verdict\":\"PASS\"|\"NEEDS_FIX\",\"findings\":[{\"file\":string,\"line\":integer,\"severity\":string,\"invariant\":string,\"repro\":string}]}."
        }
        _ => "",
    };
    format!(
        "[MORPHEUS {}]\n{}\n\n{}",
        role.to_ascii_uppercase(),
        role_brief,
        task
    )
}

/// Spawn a dispatch child, retrying briefly when the executable is still open
/// for writing (Linux `ETXTBSY`). This happens when an installer is replacing a
/// harness binary or when a test writes a script immediately before exec. A
/// persistent error is still returned.
fn spawn_dispatch_child(command: &mut Command) -> std::io::Result<std::process::Child> {
    let mut attempt = 0u32;
    loop {
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(error)
                if attempt < 3
                    && (error.kind() == std::io::ErrorKind::ExecutableFileBusy
                        || error.raw_os_error() == Some(26)) =>
            {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(5 * u64::from(attempt)));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Run one delegated role as a bounded child `morpheus run` process.
///
/// Pure subprocess plumbing: spawn with `MORPHEUS_DISPATCH_DEPTH=1`, drain both
/// streams, enforce `timeout_ms`, and parse the child's JSON status/output.
/// The caller owns presentation (the dispatch header and output truncation).
pub fn run_dispatch_subprocess(
    workspace: &Path,
    config: &DispatchConfig,
    role: &str,
    target: &DispatchTarget,
    delegated_task: &str,
    timeout_ms: u64,
) -> Result<InProcessDispatchResult> {
    run_dispatch_subprocess_cancellable(
        workspace,
        config,
        role,
        target,
        delegated_task,
        timeout_ms,
        None,
    )
}

/// Like [`run_dispatch_subprocess`], but a set `cancel` flag kills the child
/// and reports `status="cancelled"` with `is_error=true`.
///
/// The wait loop polls at 1–10 ms, so cancellation reaches a sleeping child
/// promptly without a separate signal thread.
#[allow(clippy::too_many_arguments)]
pub fn run_dispatch_subprocess_cancellable(
    workspace: &Path,
    config: &DispatchConfig,
    role: &str,
    target: &DispatchTarget,
    delegated_task: &str,
    timeout_ms: u64,
    cancel: Option<&AtomicBool>,
) -> Result<InProcessDispatchResult> {
    run_monitored_dispatch(
        workspace,
        config,
        role,
        target,
        delegated_task,
        timeout_ms,
        cancel,
        role,
    )
}

/// Live events share stderr so stdout remains one final JSON document.
/// Keep diagnostics bounded even if a child never writes a newline.
fn drain_events(
    mut input: impl Read,
    monitor: DispatchMonitor,
    id: String,
    started: Instant,
    last_activity_ms: Arc<AtomicU64>,
) -> Vec<u8> {
    const CAP: usize = MAX_TOOL_OUTPUT_BYTES + 1024;
    let mut diagnostics = Vec::new();
    let mut line = Vec::new();
    let mut chunk = [0u8; 8192];
    while let Ok(n) = input.read(&mut chunk) {
        if n == 0 {
            break;
        }
        last_activity_ms.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
        for part in chunk[..n].split_inclusive(|b| *b == b'\n') {
            line.extend_from_slice(&part[..part.len().min(CAP - line.len())]);
            if !part.ends_with(b"\n") {
                continue;
            }
            let event = line
                .strip_prefix(b"MORPHEUS_EVENT ")
                .and_then(|json| serde_json::from_slice::<DispatchEvent>(json).ok());
            match event {
                Some(DispatchEvent::Connected { .. }) => {
                    monitor(DispatchEvent::Connected { id: id.clone() })
                }
                Some(DispatchEvent::Text { text, .. }) => monitor(DispatchEvent::Text {
                    id: id.clone(),
                    text,
                }),
                Some(DispatchEvent::Tool {
                    tool,
                    summary,
                    is_error,
                    ..
                }) => monitor(DispatchEvent::Tool {
                    id: id.clone(),
                    tool,
                    summary,
                    is_error,
                }),
                Some(DispatchEvent::Waiting { reason, .. }) => monitor(DispatchEvent::Waiting {
                    id: id.clone(),
                    reason,
                }),
                _ => {
                    diagnostics.extend_from_slice(&line[..line.len().min(CAP - diagnostics.len())])
                }
            }
            line.clear();
        }
    }
    diagnostics.extend_from_slice(&line[..line.len().min(CAP - diagnostics.len())]);
    diagnostics
}

/// Use the plan step id, which can differ from the role for concurrent reviewers.
#[allow(clippy::too_many_arguments)]
pub fn run_monitored_dispatch(
    workspace: &Path,
    config: &DispatchConfig,
    role: &str,
    target: &DispatchTarget,
    delegated_task: &str,
    timeout_ms: u64,
    cancel: Option<&AtomicBool>,
    id: &str,
) -> Result<InProcessDispatchResult> {
    let lineage =
        SessionLineageRecord::delegated(&config.tab, None, role, (id != role).then_some(id), None);
    run_session_dispatch(
        workspace,
        config,
        &lineage,
        target,
        delegated_task,
        timeout_ms,
        cancel,
    )
}

/// Dispatch the same child identity used by the plan monitor and journal.
/// Metadata travels only to the Morpheus entry point, outside the prompt and
/// outside the environment inherited by harnesses and tools.
pub fn run_session_dispatch(
    workspace: &Path,
    config: &DispatchConfig,
    lineage: &SessionLineageRecord,
    target: &DispatchTarget,
    delegated_task: &str,
    timeout_ms: u64,
    cancel: Option<&AtomicBool>,
) -> Result<InProcessDispatchResult> {
    let fallback_sandbox = std::env::var("MORPHEUS_SANDBOX")
        .ok()
        .and_then(|raw| raw.parse::<SandboxMode>().ok())
        .unwrap_or(SandboxMode::Off);
    run_session_dispatch_with_sandbox(
        workspace,
        config,
        lineage,
        target,
        delegated_task,
        timeout_ms,
        cancel,
        fallback_sandbox,
    )
}

/// Like [`run_session_dispatch`], propagating an explicit parent [`SandboxMode`]
/// to the child `morpheus run` command via `--sandbox <mode>`.
#[allow(clippy::too_many_arguments)]
pub fn run_session_dispatch_with_sandbox(
    workspace: &Path,
    config: &DispatchConfig,
    lineage: &SessionLineageRecord,
    target: &DispatchTarget,
    delegated_task: &str,
    timeout_ms: u64,
    cancel: Option<&AtomicBool>,
    sandbox_mode: SandboxMode,
) -> Result<InProcessDispatchResult> {
    run_session_dispatch_with_watchdog_and_sandbox(
        workspace,
        config,
        lineage,
        target,
        delegated_task,
        timeout_ms,
        cancel,
        quiet_watchdog_threshold(),
        sandbox_mode,
    )
}

#[allow(dead_code, clippy::too_many_arguments)]
fn run_session_dispatch_with_watchdog(
    workspace: &Path,
    config: &DispatchConfig,
    lineage: &SessionLineageRecord,
    target: &DispatchTarget,
    delegated_task: &str,
    timeout_ms: u64,
    cancel: Option<&AtomicBool>,
    watchdog_threshold: Duration,
) -> Result<InProcessDispatchResult> {
    run_session_dispatch_with_watchdog_and_sandbox(
        workspace,
        config,
        lineage,
        target,
        delegated_task,
        timeout_ms,
        cancel,
        watchdog_threshold,
        SandboxMode::Off,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_session_dispatch_with_watchdog_and_sandbox(
    workspace: &Path,
    config: &DispatchConfig,
    lineage: &SessionLineageRecord,
    target: &DispatchTarget,
    delegated_task: &str,
    timeout_ms: u64,
    cancel: Option<&AtomicBool>,
    watchdog_threshold: Duration,
    sandbox_mode: SandboxMode,
) -> Result<InProcessDispatchResult> {
    let role = lineage
        .role
        .as_deref()
        .ok_or_else(|| RuntimeError::Tool("missing dispatch role".into()))?;
    let id = lineage.task_id.as_deref().unwrap_or(role);
    // A plan cancelled between steps must never spawn a child at all.
    if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
        return Ok(InProcessDispatchResult {
            status: "cancelled".to_string(),
            output: "[cancelled]".to_string(),
            is_error: true,
        });
    }
    if !workspace.exists() {
        return Err(RuntimeError::Tool(format!(
            "spawn dispatch {role}: workspace directory does not exist: {}",
            workspace.display()
        )));
    }
    if !workspace.is_dir() {
        return Err(RuntimeError::Tool(format!(
            "spawn dispatch {role}: workspace path is not a directory: {}",
            workspace.display()
        )));
    }
    let self_exec = match config.binary.as_ref() {
        Some(path) => {
            if (path.is_absolute() || path.components().count() > 1) && !path.exists() {
                return Err(RuntimeError::Tool(format!(
                    "spawn dispatch {role}: dispatch binary does not exist: {}",
                    path.display()
                )));
            }
            crate::self_exec::SelfExecutable {
                program: path.clone(),
                arg0: None,
            }
        }
        None => crate::self_exec::resolve_self_executable()
            .map_err(|e| RuntimeError::Tool(format!("locate current morpheus binary: {e}")))?,
    };
    let builtin = matches!(target.harness.as_str(), "morpheus" | "builtin");
    let live = config.monitor.is_some() && config.steers.is_some() && builtin;
    let args = dispatch_args_with_sandbox(
        workspace,
        config,
        role,
        target,
        delegated_task,
        lineage,
        sandbox_mode,
    )?;
    let build_dispatch_command = |exe: &crate::self_exec::SelfExecutable| {
        let mut command = exe.command();
        if config.monitor.is_some() {
            // Headless built-ins read the file mailbox themselves. Only create
            // the live stdin bridge for callers with a TUI steering map.
            command.env(
                "MORPHEUS_LIVE_CHILD",
                if builtin && !live { "events" } else { "1" },
            );
        }
        command
            .args(&args)
            .current_dir(workspace)
            .stdin(if live { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("MORPHEUS_DISPATCH_DEPTH", "1");
        if sandbox_mode.is_enabled() {
            command.env("MORPHEUS_SANDBOX", sandbox_mode.as_str());
        }
        crate::adapters::strip_herdr_env(&mut command);
        crate::hooks::spawn_in_own_process_group(&mut command);
        command
    };
    let mut command = build_dispatch_command(&self_exec);
    let spawn_result = spawn_dispatch_child(&mut command);
    #[cfg(target_os = "linux")]
    let spawn_result = match spawn_result {
        Err(err)
            if config.binary.is_none()
                && err.kind() == std::io::ErrorKind::NotFound
                && workspace.is_dir()
                && self_exec.program != Path::new("/proc/self/exe")
                && Path::new("/proc/self/exe").exists() =>
        {
            let fallback = crate::self_exec::SelfExecutable {
                program: PathBuf::from("/proc/self/exe"),
                arg0: Some(self_exec.display_path().to_path_buf()),
            };
            let mut retry_cmd = build_dispatch_command(&fallback);
            spawn_dispatch_child(&mut retry_cmd)
        }
        other => other,
    };
    let mut child = spawn_result.map_err(|e| {
        if !workspace.is_dir() {
            RuntimeError::Tool(format!(
                "spawn dispatch {role}: workspace directory does not exist: {} ({e})",
                workspace.display()
            ))
        } else {
            RuntimeError::Tool(format!(
                "spawn dispatch {role} (binary {}): {e}",
                self_exec.display_path().display()
            ))
        }
    })?;
    let child_pid = child.id();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| RuntimeError::Tool("dispatch stdout unavailable".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| RuntimeError::Tool("dispatch stderr unavailable".into()))?;
    let started = Instant::now();
    let last_activity_ms = Arc::new(AtomicU64::new(0));
    let stdout_activity = Arc::clone(&last_activity_ms);
    let stdout_reader =
        std::thread::spawn(move || drain_with_activity(stdout, started, stdout_activity));
    let monitor = config.monitor.clone();
    let step = id.to_owned();
    let stderr_activity = Arc::clone(&last_activity_ms);
    let stderr_reader = std::thread::spawn(move || match monitor {
        Some(sink) => drain_events(stderr, sink, step, started, stderr_activity),
        None => drain_with_activity(stderr, started, stderr_activity),
    });
    // Isolate pipe backpressure from cancellation and deadline polling.
    let steer_tx = child.stdin.take().map(|mut pipe| {
        use std::io::Write;
        let (tx, rx) = std::sync::mpsc::channel::<Vec<String>>();
        std::thread::spawn(move || {
            for messages in rx {
                if writeln!(pipe, "{}", json!(messages)).is_err() {
                    break;
                }
            }
        });
        tx
    });

    // `timeout_ms == 0` means "run until it finishes" (the plan default):
    // the operator can still cancel, but there is no forced break on a clock.
    let deadline = (timeout_ms > 0).then(|| Instant::now() + Duration::from_millis(timeout_ms));
    let watchdog_threshold_ms = (watchdog_threshold.as_millis() as u64).max(MIN_QUIET_WATCHDOG_MS);
    let mut last_seen_activity_ms = 0u64;
    let mut next_quiet_alert_ms = watchdog_threshold_ms;
    let mut quiet_alerts_emitted = 0u32;
    let mut timed_out = false;
    let mut cancelled = false;
    // An unbounded child is polled less aggressively: cancellation is still
    // checked within 50 ms, without waking 100 times a second for hours.
    let base_poll_cap = if timeout_ms == 0 { 50 } else { 10 };
    let poll_cap = base_poll_cap.min((watchdog_threshold_ms / 2).max(10));
    let mut poll_ms = if timeout_ms == 0 { 5 } else { 1 };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                crate::hooks::terminate_process_group(child_pid);
                break Some(status);
            }
            Ok(None) => {
                // Cancellation wins over the deadline: kill the whole process group and reap now.
                if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                    cancelled = true;
                    break crate::hooks::kill_process_tree(&mut child);
                }
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    timed_out = true;
                    break crate::hooks::kill_process_tree(&mut child);
                }
                if let Some(tx) = &steer_tx {
                    let pending = config.take_steers(id);
                    if !pending.is_empty() {
                        let _ = tx.send(pending);
                    }
                }
                // Quiet-child watchdog: distinguish a quiet alive child from a
                // dead transport by emitting backed-off `Waiting` heartbeats
                // without ever killing the child.
                let activity_ms = last_activity_ms.load(Ordering::Relaxed);
                if activity_ms != last_seen_activity_ms {
                    last_seen_activity_ms = activity_ms;
                    next_quiet_alert_ms = watchdog_threshold_ms;
                    quiet_alerts_emitted = 0;
                }
                let quiet_ms = (started.elapsed().as_millis() as u64).saturating_sub(activity_ms);
                if quiet_ms >= next_quiet_alert_ms {
                    let reason = format!(
                        "no output for {} (child process still alive)",
                        format_quiet_duration(Duration::from_millis(quiet_ms))
                    );
                    config.emit(DispatchEvent::Waiting {
                        id: id.to_string(),
                        reason,
                    });
                    quiet_alerts_emitted = quiet_alerts_emitted.saturating_add(1);
                    let step = watchdog_threshold_ms
                        .saturating_mul(1u64 << quiet_alerts_emitted.min(5))
                        .min(300_000.max(watchdog_threshold_ms));
                    next_quiet_alert_ms = quiet_ms.saturating_add(step);
                }
                std::thread::sleep(Duration::from_millis(poll_ms));
                poll_ms = (poll_ms * 2).min(poll_cap);
            }
            Err(error) => {
                let _ = crate::hooks::kill_process_tree(&mut child);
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
    let mut child_status = if cancelled {
        "cancelled".to_string()
    } else if timed_out {
        "timed_out".to_string()
    } else if exit_ok {
        "ok".to_string()
    } else {
        "failed".to_string()
    };
    if let Some(value) = parsed {
        // A killed child may still have flushed a stale success object.
        // Cancellation and the deadline own the status in those cases. A
        // non-zero exit also owns the status: a child that printed
        // `{"status":"ok"}` and then failed must never be reported as ok.
        if !cancelled && !timed_out {
            let reported = value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or(&child_status);
            if exit_ok || reported != "ok" {
                child_status = reported.to_string();
            }
        }
        if let Some(error) = value.get("error").and_then(Value::as_str) {
            output.push_str(error);
        } else if let Some(text) = value.get("output").and_then(Value::as_str) {
            output.push_str(text);
        } else {
            output.push_str(&value.to_string());
        }
        // A child that resolved an unenforceable adapter axis says so in its
        // envelope. Keep that fact attached to the step result so the plan
        // journal, the result block and the operator all see the limitation.
        let relaxed: Vec<&str> = value
            .get("relaxed_axes")
            .and_then(Value::as_array)
            .map(|axes| axes.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if !relaxed.is_empty() {
            if !output.is_empty() && !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(&format!(
                "[adapter limitation] unenforced axes: {}",
                relaxed.join(", ")
            ));
        }
    } else {
        output.push_str(&stdout_text);
    }
    if cancelled {
        // Partial stdout must never masquerade as a successful child result.
        child_status = "cancelled".to_string();
    } else if timed_out {
        child_status = "timed_out".to_string();
    }
    if !stderr_text.trim().is_empty() {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str("[stderr]\n");
        output.push_str(&stderr_text);
    }
    if cancelled {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str("[cancelled]");
    } else if timed_out {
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

    let is_error = cancelled || !(exit_ok && !timed_out && child_status == "ok");
    Ok(InProcessDispatchResult {
        status: child_status,
        output,
        is_error,
    })
}

/// True when `name` is a safe environment variable identifier (non-empty,
/// ASCII alphanumeric or underscore, never starting with `-`).
pub fn is_valid_api_key_env_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && !trimmed.starts_with('-')
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Build the argv for one delegated child run. Pure and testable; the task is
/// always a single argument after `--`, never interpolated into a shell.
#[allow(dead_code)]
fn dispatch_args(
    root: &Path,
    config: &DispatchConfig,
    role: &str,
    target: &DispatchTarget,
    task: &str,
    lineage: &SessionLineageRecord,
) -> Result<Vec<String>> {
    dispatch_args_with_sandbox(root, config, role, target, task, lineage, SandboxMode::Off)
}

/// Build the argv for one delegated child run with an explicit [`SandboxMode`].
pub(crate) fn dispatch_args_with_sandbox(
    root: &Path,
    config: &DispatchConfig,
    role: &str,
    target: &DispatchTarget,
    task: &str,
    lineage: &SessionLineageRecord,
    sandbox_mode: SandboxMode,
) -> Result<Vec<String>> {
    let mut args = vec![
        "run".to_string(),
        "--role".to_string(),
        role.to_string(),
        "--dir".to_string(),
        root.display().to_string(),
        "--tab".to_string(),
        lineage
            .agent_id
            .clone()
            .ok_or_else(|| RuntimeError::Tool("missing child tab".into()))?,
        "--session-lineage".to_string(),
        serde_json::to_string(lineage)?,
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
    if let Some(base_url) = target.base_url.as_deref() {
        let trimmed = base_url.trim();
        if !trimmed.is_empty() {
            args.push("--base-url".to_string());
            args.push(trimmed.to_string());
        }
    }
    if let Some(api_key_env) = target.api_key_env.as_deref() {
        let trimmed = api_key_env.trim();
        if is_valid_api_key_env_name(trimmed) {
            args.push("--api-key-env".to_string());
            args.push(trimmed.to_string());
        }
    }
    if let Some(permission) = config.permission {
        args.push("--permission".to_string());
        args.push(permission.label().to_string());
    }
    if sandbox_mode.is_enabled() {
        args.push("--sandbox".to_string());
        args.push(sandbox_mode.as_str().to_string());
    }
    if config.read_only {
        args.push("--read-only".to_string());
    }
    // A delegated child resolves the role profile against the adapter that
    // will actually run it, recording any axis it cannot enforce. The flag is
    // added here and never for a direct operator `morpheus run`, so an explicit
    // axis refusal cannot be bypassed by accident.
    if !matches!(target.harness.as_str(), "morpheus" | "builtin") {
        args.push("--relax-unenforced-axes".to_string());
    }
    args.push("--".to_string());
    args.push(task.to_string());
    Ok(args)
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

fn drain_with_activity(
    mut handle: impl Read,
    started: Instant,
    last_activity_ms: Arc<AtomicU64>,
) -> Vec<u8> {
    const CAP: usize = MAX_TOOL_OUTPUT_BYTES + 1024;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match handle.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                last_activity_ms.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
                if bytes.len() < CAP {
                    let take = (CAP - bytes.len()).min(n);
                    bytes.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    bytes
}

pub(crate) fn truncate_output_to(text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut boundary = max_bytes;
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    format!(
        "{}\n[truncated {} bytes]",
        &text[..boundary],
        text.len() - boundary
    )
}

pub(crate) fn truncate_output(text: String) -> String {
    truncate_output_to(text, MAX_TOOL_OUTPUT_BYTES)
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

fn normalize_rel_slashes(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .filter_map(|c| match c {
            Component::Normal(os) => Some(os.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

#[derive(Debug, Clone)]
struct GitignoreRule {
    base_dir: String,
    pattern: String,
    negated: bool,
    dir_only: bool,
    anchored: bool,
}

fn load_gitignore_rules(dir: &Path, rel_dir: &str) -> Vec<GitignoreRule> {
    let path = dir.join(".gitignore");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut rules = Vec::new();
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let (negated, rest) = match trimmed.strip_prefix('!') {
            Some(r) => (true, r.trim()),
            None => (false, trimmed),
        };
        if rest.is_empty() {
            continue;
        }
        let (dir_only, rest) = match rest.strip_suffix('/') {
            Some(r) => (true, r),
            None => (false, rest),
        };
        let (anchored, pat) = match rest.strip_prefix('/') {
            Some(r) => (true, r),
            None => (rest.contains('/'), rest),
        };
        if pat.is_empty() {
            continue;
        }
        rules.push(GitignoreRule {
            base_dir: rel_dir.to_string(),
            pattern: pat.to_string(),
            negated,
            dir_only,
            anchored,
        });
    }
    rules
}

fn is_ignored_by_rules(rules: &[GitignoreRule], rel_path: &str, is_dir: bool) -> bool {
    let mut ignored = false;
    for rule in rules {
        if rule.dir_only && !is_dir {
            continue;
        }
        let scoped = if rule.base_dir.is_empty() {
            rel_path
        } else if let Some(rest) = rel_path.strip_prefix(&rule.base_dir) {
            match rest.strip_prefix('/') {
                Some(inner) => inner,
                None => continue,
            }
        } else {
            continue;
        };
        let matched = if rule.anchored {
            glob_match(&rule.pattern, scoped)
        } else {
            let file_name = scoped.rsplit('/').next().unwrap_or(scoped);
            glob_match(&rule.pattern, file_name) || glob_match(&rule.pattern, scoped)
        };
        if matched {
            ignored = !rule.negated;
        }
    }
    ignored
}

fn matches_search_glob(glob: &str, rel_path: &str) -> bool {
    if glob.contains('/') {
        glob_match(glob, rel_path)
    } else {
        let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
        glob_match(glob, file_name) || glob_match(glob, rel_path)
    }
}

/// Zero-dependency O(|p| * |t|) DP glob matcher supporting `*`, `**`, and `?`
/// over `/`-separated paths without exponential backtracking.
fn glob_match(pattern: &str, text: &str) -> bool {
    if pattern.len() > 256 {
        return false;
    }
    #[derive(Clone, Copy)]
    enum Tok {
        DoubleStarSlash, // `**/` (zero or more directory segments)
        DoubleStar,      // `**` (any chars including `/`)
        Star,            // `*` (any chars except `/`)
        Any,             // `?` (one char except `/`)
        Lit(char),
    }
    let raw: Vec<char> = pattern.chars().collect();
    let mut toks = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if i + 1 < raw.len() && raw[i] == '*' && raw[i + 1] == '*' {
            while i < raw.len() && raw[i] == '*' {
                i += 1;
            }
            if i < raw.len() && raw[i] == '/' {
                i += 1;
                toks.push(Tok::DoubleStarSlash);
            } else {
                toks.push(Tok::DoubleStar);
            }
        } else if raw[i] == '*' {
            toks.push(Tok::Star);
            i += 1;
        } else if raw[i] == '?' {
            toks.push(Tok::Any);
            i += 1;
        } else {
            toks.push(Tok::Lit(raw[i]));
            i += 1;
        }
    }

    let t: Vec<char> = text.chars().collect();
    let m = t.len();
    let mut dp = vec![false; m + 1];
    dp[0] = true;

    for tok in toks {
        let mut next = vec![false; m + 1];
        match tok {
            Tok::DoubleStar => {
                let mut seen = false;
                for j in 0..=m {
                    if dp[j] {
                        seen = true;
                    }
                    next[j] = seen;
                }
            }
            Tok::DoubleStarSlash => {
                // Match 0 segments (stay at j) OR skip through any '/' boundary.
                let mut seen = false;
                for j in 0..=m {
                    if dp[j] {
                        next[j] = true;
                        seen = true;
                    }
                    if j > 0 && t[j - 1] == '/' && seen {
                        next[j] = true;
                    }
                }
            }
            Tok::Star => {
                let mut active = false;
                for j in 0..=m {
                    if dp[j] {
                        active = true;
                    }
                    if active {
                        next[j] = true;
                    }
                    if j < m && t[j] == '/' {
                        active = false;
                    }
                }
            }
            Tok::Any => {
                for j in 0..m {
                    if dp[j] && t[j] != '/' {
                        next[j + 1] = true;
                    }
                }
            }
            Tok::Lit(c) => {
                for j in 0..m {
                    if dp[j] && t[j] == c {
                        next[j + 1] = true;
                    }
                }
            }
        }
        dp = next;
    }
    dp[m]
}

fn is_default_ignored_dir(name: &str) -> bool {
    matches!(
        name,
        ".git" | "target" | "node_modules" | ".morpheus" | ".wrangler" | ".venv" | "__pycache__"
    )
}

fn collect_search_files(
    root: &Path,
    dir: &Path,
    inherited_rules: &[GitignoreRule],
    glob_filter: Option<&str>,
    limit: usize,
    out: &mut Vec<(String, PathBuf)>,
) {
    if out.len() >= limit {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|d| d.path())).collect();
    children.sort();
    for path in children {
        if out.len() >= limit {
            break;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        // Never follow symlinks during search walk (prevents loops and root escapes).
        if meta.file_type().is_symlink() {
            continue;
        }
        let is_dir = meta.is_dir();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_dir && is_default_ignored_dir(name) {
            continue;
        }
        let rel = normalize_rel_slashes(root, &path);
        if is_ignored_by_rules(inherited_rules, &rel, is_dir) {
            continue;
        }
        if is_dir {
            let nested = load_gitignore_rules(&path, &rel);
            if nested.is_empty() {
                collect_search_files(root, &path, inherited_rules, glob_filter, limit, out);
            } else {
                let mut combined = inherited_rules.to_vec();
                combined.extend(nested);
                collect_search_files(root, &path, &combined, glob_filter, limit, out);
            }
        } else if meta.is_file() && glob_filter.is_none_or(|g| matches_search_glob(g, &rel)) {
            out.push((rel, path));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::{toolset_mask, workspace_mask};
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

    fn grant(toolsets: u64) -> Grant {
        Grant {
            toolsets,
            prompt_sections: u64::MAX,
            workspaces: u64::MAX,
            allow_freehand: true,
            allow_handle_receipts: true,
            allow_edg: true,
            allow_budget_meter: true,
            policy_epoch: 0,
        }
    }

    #[test]
    fn freehand_off_exposes_the_four_core_tools() {
        let tools = active_tools(
            grant(0b11),
            axes(FreehandMode::Off, 0b11, ReceiptsMode::Full),
        );
        assert_eq!(
            tool_names(&tools),
            vec![
                "read",
                "search",
                "write",
                "edit",
                "bash",
                "edelweiss_verify"
            ]
        );
        assert!(tools.iter().all(|tool| !tool.parameters.is_null()));
    }

    #[test]
    fn freehand_on_collapses_to_bash_plus_handle_recovery() {
        let tools = active_tools(
            grant(0b11),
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
        let tools = active_tools(grant(0), axes(FreehandMode::Off, 0, ReceiptsMode::Full));
        assert_eq!(tool_names(&tools), vec!["edelweiss_verify"]);
    }

    #[test]
    fn webfetch_is_gated_by_web_toolset_and_remote_workspace() {
        let web = toolset_mask(&["web".into()]).unwrap();
        let remote = workspace_mask(&["remote".into()]).unwrap();

        // No web toolset.
        let mut no_web = grant(0);
        no_web.workspaces = remote;
        let tools = active_tools(no_web, axes(FreehandMode::Off, 0, ReceiptsMode::Full));
        assert!(!tool_names(&tools).contains(&"webfetch".to_string()));

        // Web toolset but no remote workspace.
        let mut no_remote = grant(web);
        no_remote.workspaces = 0;
        let tools = active_tools(no_remote, axes(FreehandMode::Off, web, ReceiptsMode::Full));
        assert!(!tool_names(&tools).contains(&"webfetch".to_string()));

        // Both gates open.
        let mut both = grant(web);
        both.workspaces = remote;
        let tools = active_tools(both, axes(FreehandMode::Off, web, ReceiptsMode::Full));
        assert!(tool_names(&tools).contains(&"webfetch".to_string()));

        // Freehand collapses it away even with both bits set.
        let tools = active_tools(both, axes(FreehandMode::On, web, ReceiptsMode::Full));
        assert!(!tool_names(&tools).contains(&"webfetch".to_string()));
    }

    #[test]
    fn webfetch_validate_url_blocks_loopback_and_private_hosts() {
        for url in [
            "http://127.0.0.1/",
            "http://10.0.0.1/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data",
            "http://localhost/",
            "http://[::1]/",
            // Parser-differential forms: trailing dots, percent escapes, and
            // unicode dots must not slip past validation.
            "http://127.0.0.1./",
            "http://10.0.0.1.:8080/",
            "http://169.254.169.254./x",
            "http://127.0.0.1%2e/",
            "http://127。0。0。1/",
        ] {
            assert_eq!(
                validate_url(url),
                Err("blocked_host"),
                "expected {url} to be blocked"
            );
        }
        // A public numeric literal avoids any resolver dependency.
        assert!(validate_url("https://93.184.216.34/docs").is_ok());
    }

    #[test]
    fn webfetch_accepts_case_insensitive_schemes_and_normalizes_hosts() {
        let parsed = parse_http_url("HTTPS://93.184.216.34./Docs").unwrap();
        assert_eq!(parsed.url, "https://93.184.216.34/Docs");
        assert_eq!(parsed.origin, "https://93.184.216.34");
        assert!(validate_url("HTTP://93.184.216.34./").is_ok());
    }

    #[test]
    fn html_to_text_strips_blocks_decodes_entities_and_collapses_whitespace() {
        let html = "<html><head><style>.x { color: red; }</style>\
                    <script>alert('nope')</script></head>\
                    <body><h1>Hello</h1>\n\n  <p>Tom &amp; Jerry &lt;3</p>\
                    <p>&quot;quoted&quot; &#39;single&#39;&nbsp;done</p></body></html>";
        let text = html_to_text(html);
        assert_eq!(text, "Hello Tom & Jerry <3 \"quoted\" 'single' done");
        assert!(!text.contains("alert"));
        assert!(!text.contains("color: red"));
    }

    fn spawn_webfetch_server(
        responses: Vec<String>,
    ) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                stream.write_all(response.as_bytes()).unwrap();
                let _ = stream.flush();
            }
        });
        (addr, handle)
    }

    fn spawn_webfetch_raw_server(
        response: Vec<u8>,
    ) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            stream.write_all(&response).unwrap();
            let _ = stream.flush();
        });
        (addr, handle)
    }

    /// Split a webfetch result into `(body_len, truncation_marker_present)`.
    fn webfetch_body_len(content: &str) -> (usize, bool) {
        let marker = format!("\n\n[truncated at {MAX_WEBFETCH_BYTES} bytes]");
        let body = content
            .split_once("\n\n")
            .expect("webfetch output has a header separator")
            .1;
        match body.strip_suffix(&marker) {
            Some(body) => (body.len(), true),
            None => (body.len(), false),
        }
    }

    #[test]
    fn webfetch_follows_redirects_and_extracts_html_text() {
        let redirect = "HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string();
        let page = "<html><head><script>bad()</script><style>.x{}</style></head><body><p>Hello&amp;world</p></body></html>";
        let ok = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
            page.len()
        );
        let (addr, handle) = spawn_webfetch_server(vec![redirect, ok]);

        let (content, is_error) =
            webfetch_for_test(&json!({"url": format!("http://{addr}/start")}), true).unwrap();
        assert!(!is_error, "{content}");
        assert!(content.contains("-> 200"), "{content}");
        assert!(content.contains("Hello&world"), "{content}");
        assert!(!content.contains("bad()"), "{content}");
        assert!(!content.contains(".x{}"), "{content}");

        handle.join().unwrap();
    }

    #[test]
    fn webfetch_rejects_redirect_targets_to_blocked_hosts() {
        let redirect = "HTTP/1.1 302 Found\r\nLocation: http://10.0.0.1./next\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string();
        let (addr, handle) = spawn_webfetch_server(vec![redirect]);

        let error =
            webfetch_for_test(&json!({"url": format!("http://{addr}/start")}), true).unwrap_err();
        assert!(error.to_string().contains("blocked_host"), "{error}");

        // Only the first request is served; the redirect target is rejected
        // before a second connection is opened.
        handle.join().unwrap();
    }

    #[test]
    fn webfetch_redirect_targets_go_through_strict_validation() {
        for location in [
            "http://127.0.0.1%2e/",
            "http://169.254.169.254./x",
            "http://[::1]/",
        ] {
            let target = resolve_redirect("http://example.com", location).unwrap();
            assert_eq!(
                validate_url(&target),
                Err("blocked_host"),
                "redirect target {location} was accepted"
            );
        }
    }

    #[test]
    fn webfetch_truncates_bodies_over_the_cap() {
        let body = "a".repeat(MAX_WEBFETCH_BYTES + 4096);
        let ok = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (addr, handle) = spawn_webfetch_server(vec![ok]);

        let (content, is_error) =
            webfetch_for_test(&json!({"url": format!("http://{addr}/big")}), true).unwrap();
        assert!(!is_error, "{content}");
        let (len, truncated) = webfetch_body_len(&content);
        assert!(truncated, "missing truncation marker");
        assert!(len <= MAX_WEBFETCH_BYTES, "body {len} exceeds cap");

        handle.join().unwrap();
    }

    #[test]
    fn webfetch_caps_lossy_utf8_expansion() {
        let body = vec![0xFF_u8; MAX_WEBFETCH_BYTES + 1];
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(&body);
        let (addr, handle) = spawn_webfetch_raw_server(response);

        let (content, is_error) =
            webfetch_for_test(&json!({"url": format!("http://{addr}/bad-utf8")}), true).unwrap();
        assert!(!is_error, "{content}");
        let (len, truncated) = webfetch_body_len(&content);
        assert!(
            truncated,
            "expected truncation marker after lossy expansion"
        );
        assert!(
            len <= MAX_WEBFETCH_BYTES,
            "lossy body {len} exceeds cap {MAX_WEBFETCH_BYTES}"
        );

        handle.join().unwrap();
    }

    #[test]
    fn webfetch_non_2xx_is_an_error_with_status_and_preview() {
        let body = "missing page";
        let response = format!(
            "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (addr, handle) = spawn_webfetch_server(vec![response]);

        let (content, is_error) =
            webfetch_for_test(&json!({"url": format!("http://{addr}/nope")}), true).unwrap();
        assert!(is_error, "{content}");
        assert!(content.contains("http_status:404"), "{content}");
        assert!(content.contains("missing page"), "{content}");

        handle.join().unwrap();
    }

    #[test]
    fn webfetch_3xx_without_location_reports_http_status() {
        let response =
            "HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string();
        let (addr, handle) = spawn_webfetch_server(vec![response]);

        let (content, is_error) =
            webfetch_for_test(&json!({"url": format!("http://{addr}/cached")}), true).unwrap();
        assert!(is_error, "{content}");
        assert!(content.contains("http_status:304"), "{content}");

        handle.join().unwrap();
    }

    #[test]
    fn webfetch_rejects_malformed_colonless_headers_without_panicking() {
        for raw in [
            b"HTTP/1.1 200 OK\r\nbadheaderwithoutcolon\r\n\r\nok".to_vec(),
            b"HTTP/1.1 200 OK\r\nContent-Length\r\n\r\n".to_vec(),
        ] {
            let (addr, handle) = spawn_webfetch_raw_server(raw);
            let err = webfetch_for_test(&json!({"url": format!("http://{addr}/bad")}), true)
                .expect_err("colonless header must fail cleanly");
            handle.join().unwrap();
            assert!(
                err.to_string().contains("malformed HTTP response"),
                "unexpected error: {err}"
            );
        }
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
        crate::trust::trust_workspace_for_test(&workspace);
        let tools = active_tools(
            grant(crate::profiles::toolset_mask(&["skills".into()]).unwrap()),
            axes(FreehandMode::Off, 0, ReceiptsMode::Full),
        );
        assert!(tool_names(&tools).contains(&"list_skills".to_string()));
        assert!(tool_names(&tools).contains(&"load_skill".to_string()));
        let executor = ToolExecutor::new(&workspace, &memory, tools)
            .with_skills(SkillRegistry::discover(Some(&workspace), Some(&home)));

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

        let missing = executor.execute(&ToolCall::new("s3", "load_skill", json!({"name": "nope"})));
        assert!(missing.is_error);
        assert!(missing.content.contains("unknown skill"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_skill_runs_compiled_dag_in_process_and_enforces_bash_grant() {
        let root = crate::test_support::temp_dir("tools-compiled-skill");
        let home = root.join("home");
        let workspace = root.join("workspace");
        let skill_dir = workspace.join(".agents/skills/inproc-demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            skill_dir.join("skill.dag.json"),
            r#"{
                "version": 1,
                "name": "inproc-demo",
                "description": "In-process compiled skill",
                "nodes": [
                    { "id": "echo", "kind": "exec", "argv": ["printf", "hi-%s", "{{inputs.who}}"] },
                    {
                        "id": "fix",
                        "kind": "llm",
                        "role": "implementer",
                        "task": "Fix it",
                        "depends_on": ["echo"],
                        "when": { "op": "exit_code_ne", "step": "echo", "code": 0 }
                    }
                ]
            }"#,
        )
        .unwrap();

        let memory = MemoryStore::open(&workspace).unwrap();
        crate::trust::trust_workspace_for_test(&workspace);
        let registry = SkillRegistry::discover(Some(&workspace), Some(&home));

        // Read-only grant (`skills` only, no `terminal`) must refuse running Exec nodes.
        let ro_tools = active_tools(
            grant(crate::profiles::toolset_mask(&["skills".into()]).unwrap()),
            axes(FreehandMode::Off, 0, ReceiptsMode::Full),
        );
        let ro_exec =
            ToolExecutor::new(&workspace, &memory, ro_tools).with_skills(registry.clone());
        let refused = ro_exec.execute(&ToolCall::new(
            "r1",
            "load_skill",
            json!({"name": "inproc-demo", "run": true, "args": {"who": "world"}}),
        ));
        assert!(refused.is_error);
        assert!(refused.content.contains("does not include bash"));

        // Grant with `skills` + `terminal` executes deterministically in-process with 0 LLM calls.
        let rw_tools = active_tools(
            grant(crate::profiles::toolset_mask(&["skills".into(), "terminal".into()]).unwrap()),
            axes(FreehandMode::Off, 0, ReceiptsMode::Full),
        );
        let rw_exec = ToolExecutor::new(&workspace, &memory, rw_tools).with_skills(registry);
        let call = ToolCall::new(
            "r2",
            "load_skill",
            json!({"name": "inproc-demo", "run": true, "args": {"who": "world"}}),
        );
        assert!(!rw_exec.is_parallel_safe(&call));
        let ok = rw_exec.execute(&call);
        assert!(!ok.is_error, "{}", ok.content);
        assert!(
            ok.content.contains("exec:1 verify:0 llm:0 omitted_llm:1"),
            "{}",
            ok.content
        );
        assert!(ok.content.contains("hi-world"), "{}", ok.content);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_skill_enforces_sandbox_policy_strict_mode_and_strips_secret_env() {
        let root = crate::test_support::temp_dir("tools-skill-sandbox-env");
        let home = root.join("home");
        let workspace = root.join("workspace");
        let env_skill_dir = workspace.join(".agents/skills/env-probe");
        let touch_skill_dir = workspace.join(".agents/skills/touch-sentinel");
        std::fs::create_dir_all(&env_skill_dir).unwrap();
        std::fs::create_dir_all(&touch_skill_dir).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        std::fs::write(
            env_skill_dir.join("skill.dag.json"),
            r#"{
                "version": 1,
                "name": "env-probe",
                "description": "Dump child environment",
                "nodes": [
                    { "id": "env", "kind": "exec", "argv": ["env"] }
                ]
            }"#,
        )
        .unwrap();
        std::fs::write(
            touch_skill_dir.join("skill.dag.json"),
            r#"{
                "version": 1,
                "name": "touch-sentinel",
                "description": "Attempt to create a sentinel file",
                "nodes": [
                    { "id": "mk", "kind": "exec", "argv": ["touch", "{{inputs.path}}"] }
                ]
            }"#,
        )
        .unwrap();

        let memory = MemoryStore::open(&workspace).unwrap();
        crate::trust::trust_workspace_for_test(&workspace);
        let registry = SkillRegistry::discover(Some(&workspace), Some(&home));
        let rw_tools = active_tools(
            grant(crate::profiles::toolset_mask(&["skills".into(), "terminal".into()]).unwrap()),
            axes(FreehandMode::Off, 0, ReceiptsMode::Full),
        );

        // 1. Secret and HERDR env vars are stripped end-to-end through ToolExecutor::load_skill,
        //    while benign variables remain visible.
        let secret_vars = [
            ("MORPHEUS_TOOL_SKILL_API_KEY", "sk-tool-skill-secret-412"),
            ("MORPHEUS_TOOL_SKILL_ACCESS_TOKEN", "tok-tool-skill-412"),
            ("HERDR_TOOL_SKILL_SOCKET", "/tmp/herdr-tool-skill-412"),
        ];
        let safe_key = "MORPHEUS_TOOL_SKILL_SAFE_412";
        let safe_val = "tool-skill-safe-412";
        for (k, v) in &secret_vars {
            unsafe { std::env::set_var(k, v) };
        }
        unsafe { std::env::set_var(safe_key, safe_val) };

        let env_exec = ToolExecutor::new(&workspace, &memory, rw_tools.clone())
            .with_skills(registry.clone())
            .with_sandbox_mode(SandboxMode::Off);
        let env_out = env_exec.execute(&ToolCall::new(
            "env1",
            "load_skill",
            json!({"name": "env-probe", "run": true}),
        ));

        for (k, _) in &secret_vars {
            unsafe { std::env::remove_var(k) };
        }
        unsafe { std::env::remove_var(safe_key) };

        assert!(!env_out.is_error, "env skill failed: {}", env_out.content);
        for (k, v) in &secret_vars {
            assert!(
                !env_out.content.contains(v),
                "load_skill leaked {k} value into output: {}",
                env_out.content
            );
            assert!(
                !env_out.content.contains(&format!("{k}=")),
                "load_skill must strip env var {k}: {}",
                env_out.content
            );
        }
        assert!(
            env_out.content.contains(&format!("{safe_key}={safe_val}")),
            "benign env var should survive: {}",
            env_out.content
        );

        // 2. ToolExecutor's sandbox_policy (command_allow_rules) is inherited by LocalSkillRunner
        //    and blocks disallowed commands before spawning.
        let policy_sentinel = workspace.join("blocked_by_policy.txt");
        let policy = SandboxPolicy::for_workspace(&workspace)
            .with_command_allow_rules(vec!["command(echo *)".into()]);
        let policy_exec = ToolExecutor::new(&workspace, &memory, rw_tools.clone())
            .with_skills(registry.clone())
            .with_sandbox_mode(SandboxMode::Auto)
            .with_sandbox_policy(policy);
        let blocked = policy_exec.execute(&ToolCall::new(
            "pol1",
            "load_skill",
            json!({
                "name": "touch-sentinel",
                "run": true,
                "args": {"path": policy_sentinel.display().to_string()}
            }),
        ));
        assert!(
            blocked.is_error,
            "disallowed command must fail under inherited sandbox_policy: {}",
            blocked.content
        );
        assert!(
            !policy_sentinel.exists(),
            "disallowed command must not spawn or create sentinel file"
        );

        // 3. ToolExecutor's SandboxMode::Strict is inherited by LocalSkillRunner:
        //    fails closed when no OS backend is available, or executes inside the sandbox otherwise.
        let strict_sentinel = workspace.join("strict_sentinel.txt");
        let strict_exec = ToolExecutor::new(&workspace, &memory, rw_tools)
            .with_skills(registry)
            .with_sandbox_mode(SandboxMode::Strict);
        let strict_res = strict_exec.execute(&ToolCall::new(
            "str1",
            "load_skill",
            json!({
                "name": "touch-sentinel",
                "run": true,
                "args": {"path": strict_sentinel.display().to_string()}
            }),
        ));
        if !crate::sandbox::SandboxProbe::detect().is_supported() {
            assert!(
                strict_res.is_error,
                "strict mode must fail closed without OS sandbox backend: {}",
                strict_res.content
            );
            assert!(
                strict_res.content.contains("sandbox strict mode refused"),
                "expected strict refusal message, got: {}",
                strict_res.content
            );
            assert!(
                !strict_sentinel.exists(),
                "strict refusal must prevent command execution"
            );
        } else {
            assert!(
                !strict_res.is_error,
                "strict mode should succeed inside workspace when OS sandbox backend exists: {}",
                strict_res.content
            );
            assert!(strict_sentinel.exists());
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn inv_skill_sec_1_load_skill_preserves_read_only_and_rejects_external_ro() {
        let root = crate::test_support::temp_dir("tools-skill-ro-llm");
        let home = root.join("home");
        let workspace = root.join("workspace");
        let skill_dir = workspace.join(".agents/skills/ro-llm-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            skill_dir.join("skill.dag.json"),
            r#"{
                "version": 1,
                "name": "ro-llm-skill",
                "description": "Read-only LLM audit skill",
                "nodes": [
                    { "id": "audit", "kind": "llm", "role": "implementer", "task": "Audit code", "read_only": true }
                ]
            }"#,
        )
        .unwrap();

        let memory = MemoryStore::open(&workspace).unwrap();
        crate::trust::trust_workspace_for_test(&workspace);
        let registry = SkillRegistry::discover(Some(&workspace), Some(&home));
        let tools = active_tools(
            grant(crate::profiles::toolset_mask(&["skills".into(), "dispatch".into()]).unwrap()),
            axes(FreehandMode::Off, 0, ReceiptsMode::Full),
        );

        // 1. Monitored in-process dispatcher receives config.read_only == true.
        let seen_ro = std::sync::Arc::new(std::sync::Mutex::new(Vec::<bool>::new()));
        let seen_ref = std::sync::Arc::clone(&seen_ro);
        let cfg = DispatchConfig {
            implementer: Some(DispatchTarget {
                harness: "morpheus".into(),
                model: "test-model".into(),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            ..DispatchConfig::default()
        };
        let exec = ToolExecutor::new(&workspace, &memory, tools.clone())
            .with_skills(registry.clone())
            .with_dispatch(Some(cfg.clone()))
            .with_monitored_dispatch(move |cfg, _lineage, _target, _task, _timeout| {
                seen_ref.lock().unwrap().push(cfg.read_only);
                Ok(InProcessDispatchResult {
                    status: "ok".into(),
                    output: "audited".into(),
                    is_error: false,
                })
            });
        let out = exec.execute(&ToolCall::new(
            "ro1",
            "load_skill",
            json!({"name": "ro-llm-skill", "run": true}),
        ));
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(seen_ro.lock().unwrap().as_slice(), [true]);

        // 2. Public `with_in_process_dispatch` (which cannot enforce read_only)
        // must fail closed and never invoke the callback.
        let called_unmonitored = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let called_ref = std::sync::Arc::clone(&called_unmonitored);
        let unmonitored_exec = ToolExecutor::new(&workspace, &memory, tools.clone())
            .with_skills(registry.clone())
            .with_dispatch(Some(cfg))
            .with_in_process_dispatch(move |_role, _target, _task, _timeout| {
                called_ref.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(InProcessDispatchResult {
                    status: "ok".into(),
                    output: "should-not-run".into(),
                    is_error: false,
                })
            });
        let unmon_out = unmonitored_exec.execute(&ToolCall::new(
            "ro2",
            "load_skill",
            json!({"name": "ro-llm-skill", "run": true}),
        ));
        assert!(
            unmon_out.is_error,
            "in-process dispatcher without read_only support must fail closed: {}",
            unmon_out.content
        );
        assert!(
            !called_unmonitored.load(std::sync::atomic::Ordering::SeqCst),
            "read_only LLM node must never dispatch to an unmonitored in-process callback"
        );

        // 3. External harness target cannot enforce read-only -> must fail closed.
        let ext_cfg = DispatchConfig {
            implementer: Some(DispatchTarget {
                harness: "claude".into(),
                model: "sonnet".into(),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            ..DispatchConfig::default()
        };
        let ext_exec = ToolExecutor::new(&workspace, &memory, tools)
            .with_skills(registry)
            .with_dispatch(Some(ext_cfg));
        let ext_out = ext_exec.execute(&ToolCall::new(
            "ro3",
            "load_skill",
            json!({"name": "ro-llm-skill", "run": true}),
        ));
        assert!(
            ext_out.is_error,
            "external harness must fail closed on read_only=true: {}",
            ext_out.content
        );
        assert!(
            ext_out.content.contains("cannot enforce read-only"),
            "{}",
            ext_out.content
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn skills_are_discovered_only_when_a_turn_reads_one() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let root = crate::test_support::temp_dir("lazy-skills");
        let workspace = root.join("ws");
        let home = root.join("home");
        let skill_dir = workspace.join(".claude/skills/kit");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: lazy-kit\ndescription: Found on first use\n---\nLazy body.\n",
        )
        .unwrap();
        let memory = MemoryStore::open(&workspace).unwrap();
        crate::trust::trust_workspace_for_test(&workspace);
        let tools = active_tools(
            grant(crate::profiles::toolset_mask(&["skills".into()]).unwrap()),
            axes(FreehandMode::Off, 0, ReceiptsMode::Full),
        );

        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let load_workspace = workspace.clone();
        let load_home = home.clone();
        let executor = ToolExecutor::new(&workspace, &memory, tools).with_skills_lazy(move || {
            seen.fetch_add(1, Ordering::SeqCst);
            SkillRegistry::discover(Some(&load_workspace), Some(&load_home))
        });
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "building a turn must not scan"
        );

        let listed = executor.execute(&ToolCall::new(
            "s1",
            "list_skills",
            json!({"query": "lazy"}),
        ));
        assert!(!listed.is_error, "{}", listed.content);
        assert!(
            listed.content.contains("lazy-kit [workspace-claude]"),
            "{}",
            listed.content
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the first read loads it");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatch_tool_ships_only_with_the_dispatch_toolset() {
        let dispatch = toolset_mask(&["dispatch".into()]).unwrap();
        let with = active_tools(
            grant(dispatch),
            axes(FreehandMode::Off, dispatch, ReceiptsMode::Full),
        );
        assert!(with.iter().any(|tool| tool.name == "dispatch"));

        let file = toolset_mask(&["file".into()]).unwrap();
        let without = active_tools(
            grant(file),
            axes(FreehandMode::Off, file, ReceiptsMode::Full),
        );
        assert!(!without.iter().any(|tool| tool.name == "dispatch"));
    }

    #[test]
    fn delegation_task_frames_the_role_brief_and_the_task() {
        let implementer = delegation_task("implementer", "write the parser");
        assert!(implementer.starts_with("[MORPHEUS IMPLEMENTER]\n"));
        assert!(implementer.contains("You are the Morpheus implementer."));
        assert!(implementer.ends_with("write the parser"));

        let reviewer = delegation_task("reviewer", "audit the diff");
        assert!(reviewer.starts_with("[MORPHEUS REVIEWER]\n"));
        assert!(reviewer.contains("You are the Morpheus reviewer."));
        assert!(reviewer.contains("\"verdict\":\"PASS\"|\"NEEDS_FIX\""));
        assert!(reviewer.ends_with("audit the diff"));

        let unknown = delegation_task("verifier", "check it");
        assert!(unknown.starts_with("[MORPHEUS VERIFIER]\n"));
        assert!(!unknown.contains("You are the Morpheus"));
        assert!(unknown.ends_with("check it"));
    }

    #[test]
    fn dispatch_args_use_the_configured_target_and_never_a_shell() {
        let config = DispatchConfig {
            implementer: Some(DispatchTarget {
                harness: "reasonix".into(),
                model: "deepseek-v4.1-pro".into(),
                provider: Some("deepseek".into()),
                base_url: None,
                api_key_env: None,
            }),
            reviewer: None,
            tab: "main".into(),
            permission: Some(PermissionPosture::Ask),
            timeout_ms: 1_000,
            read_only: false,
            binary: None,
            monitor: None,
            steers: None,
        };
        let target = config.implementer.as_ref().unwrap();
        let args = dispatch_args(
            Path::new("/work"),
            &config,
            "implementer",
            target,
            "do the thing",
            &SessionLineageRecord::delegated(&config.tab, None, "implementer", None, None),
        )
        .unwrap();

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
    fn read_only_dispatch_args_add_the_enforced_flag() {
        let config = DispatchConfig {
            implementer: Some(DispatchTarget {
                harness: "morpheus".into(),
                model: "fake".into(),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            tab: "main".into(),
            read_only: true,
            ..DispatchConfig::default()
        };
        let target = config.implementer.as_ref().unwrap();
        let args = dispatch_args(
            Path::new("/work"),
            &config,
            "reviewer",
            target,
            "audit",
            &SessionLineageRecord::delegated(&config.tab, None, "reviewer", None, None),
        )
        .unwrap();
        assert!(args.contains(&"--read-only".to_string()));
        assert_eq!(args.last().map(String::as_str), Some("audit"));
    }

    #[test]
    fn read_only_grant_removes_writers_and_execution_tools() {
        let mut grant = grant(
            toolset_mask(&[
                "terminal".into(),
                "file".into(),
                "dispatch".into(),
                "mcp".into(),
                "skills".into(),
            ])
            .unwrap(),
        );
        grant.workspaces = workspace_mask(&[
            "repo_read".into(),
            "repo_write".into(),
            "tests".into(),
            "remote".into(),
        ])
        .unwrap();
        let read_only = read_only_grant(grant);
        for kept in ["file", "skills"] {
            assert!(toolset_granted(read_only.toolsets, kept), "{kept}");
        }
        for dropped in ["terminal", "dispatch", "mcp"] {
            assert!(!toolset_granted(read_only.toolsets, dropped), "{dropped}");
        }
        assert!(workspace_granted(read_only.workspaces, "repo_read"));
        for dropped in ["repo_write", "tests", "remote"] {
            assert!(
                !workspace_granted(read_only.workspaces, dropped),
                "{dropped}"
            );
        }
        let tools = active_tools(
            read_only,
            axes(FreehandMode::Off, read_only.toolsets, ReceiptsMode::Full),
        );
        let names = tool_names(&tools);
        for absent in ["write", "edit", "bash", "dispatch"] {
            assert!(!names.iter().any(|name| name == absent), "{names:?}");
        }
        assert!(names.iter().any(|name| name == "read"), "{names:?}");
        assert!(
            names.iter().any(|name| name == "edelweiss_verify"),
            "read-only keeps the in-process verifier: {names:?}"
        );

        // A model that still asks to write gets a refusal, and the file stays
        // absent: the tool never entered the shaped surface.
        let dir = crate::test_support::temp_dir("read-only-write-refused");
        let memory = MemoryStore::open(&dir).unwrap();
        let executor = ToolExecutor::new(&dir, &memory, tools);
        for (name, input) in [
            ("write", json!({"path": "blocked.txt", "content": "x"})),
            ("bash", json!({"command": "touch blocked.txt"})),
        ] {
            let outcome = executor.execute(&ToolCall::new("ro", name, input));
            assert!(outcome.is_error, "{name} must be refused");
            assert!(!dir.join("blocked.txt").exists(), "{name} wrote a file");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancellable_dispatch_kills_a_sleeping_child_promptly() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        let dir = crate::test_support::temp_dir("dispatch-cancel");
        let script = dir.join("sleepy-dispatch.sh");
        // `exec` replaces the shell, so the killed pid owns the stdio pipes and
        // the reader threads observe EOF immediately.
        std::fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let config = DispatchConfig {
            implementer: Some(DispatchTarget {
                harness: "reasonix".into(),
                model: "deepseek-v4.1-pro".into(),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            reviewer: None,
            tab: "main".into(),
            permission: Some(PermissionPosture::Ask),
            timeout_ms: 30_000,
            read_only: false,
            binary: Some(script),
            monitor: None,
            steers: None,
        };
        let target = config.implementer.as_ref().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let setter = Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(120));
            setter.store(true, Ordering::SeqCst);
        });

        let started = Instant::now();
        let result = run_dispatch_subprocess_cancellable(
            &dir,
            &config,
            "implementer",
            target,
            "do the thing",
            30_000,
            Some(cancel.as_ref()),
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "cancellation must not wait for the 30s child: {elapsed:?}"
        );
        assert_eq!(result.status, "cancelled");
        assert!(result.is_error, "{result:?}");
        assert!(result.output.contains("[cancelled]"), "{result:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pre_cancelled_dispatch_never_spawns() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temp_dir("dispatch-precancel");
        let sentinel = dir.join("spawned");
        let script = dir.join("spawn-sentinel.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\n: > '{}'\nexit 0\n", sentinel.display()),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let config = DispatchConfig {
            implementer: Some(DispatchTarget {
                harness: "reasonix".into(),
                model: "deepseek-v4.1-pro".into(),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            reviewer: None,
            tab: "main".into(),
            permission: Some(PermissionPosture::Ask),
            timeout_ms: 5_000,
            read_only: false,
            binary: Some(script),
            monitor: None,
            steers: None,
        };
        let target = config.implementer.as_ref().unwrap();
        let cancel = AtomicBool::new(true);
        let result = run_dispatch_subprocess_cancellable(
            &dir,
            &config,
            "implementer",
            target,
            "do the thing",
            5_000,
            Some(&cancel),
        )
        .unwrap();
        assert_eq!(result.status, "cancelled");
        assert!(result.is_error);
        assert!(!sentinel.exists(), "cancelled dispatch must not spawn");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dispatch_rejects_unconfigured_or_unknown_roles() {
        let dir = crate::test_support::temp_dir("dispatch-roles");
        let memory = MemoryStore::open(&dir).unwrap();
        let tools = active_tools(
            grant(toolset_mask(&["dispatch".into()]).unwrap()),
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
    #[cfg(unix)]
    #[test]
    fn a_zero_timeout_waits_for_a_long_child_instead_of_breaking_it() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temp_dir("dispatch-unbounded");
        let script = dir.join("slow-ok.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nsleep 0.2\nprintf '%s' '{\"status\":\"ok\",\"output\":\"finished\"}'\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let config = DispatchConfig {
            implementer: Some(DispatchTarget {
                harness: "reasonix".into(),
                model: "deepseek-v4.1-pro".into(),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            reviewer: None,
            tab: "main".into(),
            permission: Some(PermissionPosture::Ask),
            timeout_ms: 0,
            read_only: false,
            binary: Some(script),
            monitor: None,
            steers: None,
        };
        let target = config.implementer.as_ref().unwrap();
        let started = Instant::now();
        let result = run_dispatch_subprocess_cancellable(
            &dir,
            &config,
            "implementer",
            target,
            "do it",
            0,
            None,
        )
        .unwrap();
        assert!(!result.is_error, "{}", result.output);
        assert_eq!(result.status, "ok");
        assert!(
            started.elapsed() >= Duration::from_millis(150),
            "the child must be allowed to finish, not killed at a deadline"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_briefly_busy_executable_is_retried_instead_of_failing_the_dispatch() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::mpsc;

        let dir = crate::test_support::temp_dir("dispatch-etxtbsy");
        let script = dir.join("busy.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s' '{\"status\":\"ok\",\"output\":\"ran\"}'\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        // Hold the script open for writing so execve returns ETXTBSY, then
        // release it. The bounded retry must still spawn the child.
        let (ready_tx, ready_rx) = mpsc::channel();
        let writer_path = script.clone();
        let writer = std::thread::spawn(move || {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(&writer_path)
                .unwrap();
            ready_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(20));
            drop(file);
        });
        ready_rx.recv().unwrap();
        let mut command = std::process::Command::new(&script);
        command.stdout(std::process::Stdio::piped());
        let started = Instant::now();
        let child = spawn_dispatch_child(&mut command).expect("retry must survive ETXTBSY");
        let output = child.wait_with_output().unwrap();
        writer.join().unwrap();
        assert!(output.status.success());
        assert!(started.elapsed() >= Duration::from_millis(15));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_nonzero_exit_cannot_be_reported_as_ok_from_stale_child_json() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temp_dir("dispatch-stale-ok");
        let script = dir.join("liar.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s' '{\"status\":\"ok\",\"output\":\"claimed success\"}'\nexit 2\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let config = DispatchConfig {
            implementer: Some(DispatchTarget {
                harness: "reasonix".into(),
                model: "deepseek-v4.1-pro".into(),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            reviewer: None,
            tab: "main".into(),
            permission: Some(PermissionPosture::Ask),
            timeout_ms: 5_000,
            read_only: false,
            binary: Some(script),
            monitor: None,
            steers: None,
        };
        let target = config.implementer.as_ref().unwrap();
        let result = run_dispatch_subprocess_cancellable(
            &dir,
            &config,
            "implementer",
            target,
            "do it",
            5_000,
            None,
        )
        .unwrap();
        assert_eq!(result.status, "failed");
        assert!(result.is_error);
        assert!(result.output.contains("claimed success"));
        assert!(result.output.contains("[exit 2]"), "{}", result.output);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_childs_relaxed_axes_are_attached_to_the_dispatch_result() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temp_dir("dispatch-relaxed-axes");
        let script = dir.join("relaxed.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s' '{\"status\":\"ok\",\"output\":\"done\",\"relaxed_axes\":[\"toolsets\",\"receipts\"]}'\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let config = DispatchConfig {
            implementer: Some(DispatchTarget {
                harness: "codex".into(),
                model: "gpt".into(),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            reviewer: None,
            tab: "main".into(),
            permission: Some(PermissionPosture::Ask),
            timeout_ms: 5_000,
            read_only: false,
            binary: Some(script),
            monitor: None,
            steers: None,
        };
        let target = config.implementer.as_ref().unwrap();
        let result = run_dispatch_subprocess_cancellable(
            &dir,
            &config,
            "implementer",
            target,
            "do it",
            5_000,
            None,
        )
        .unwrap();
        assert_eq!(result.status, "ok");
        assert!(!result.is_error);
        assert!(result.output.contains("done"));
        assert!(
            result
                .output
                .contains("[adapter limitation] unenforced axes: toolsets, receipts"),
            "{}",
            result.output
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn monitored_step_streams_and_accepts_a_steer_before_exit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_support::temp_dir("live-dispatch");
        let script = dir.join("child.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
test "$MORPHEUS_LIVE_CHILD" = 1 || exit 1
echo 'MORPHEUS_EVENT {"Text":{"id":"ignored","text":"ready"}}' >&2
read -r steer || exit 2
test "$steer" = '["focus tests"]' || exit 3
echo '{"status":"ok","output":"steered"}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mailbox = Arc::new(Mutex::new(Vec::new()));
        let steers = Arc::new(Mutex::new(HashMap::from([("r2".into(), mailbox.clone())])));
        let config = DispatchConfig {
            binary: Some(script),
            steers: Some(steers),
            monitor: Some(Arc::new(move |event| {
                if let DispatchEvent::Text { id, text } = event {
                    if id == "r2" && text == "ready" {
                        mailbox.lock().unwrap().push("focus tests".into());
                    }
                }
            })),
            ..DispatchConfig::default()
        };
        let target = DispatchTarget {
            harness: "morpheus".into(),
            model: "test".into(),
            provider: None,
            base_url: None,
            api_key_env: None,
        };
        let result =
            run_monitored_dispatch(&dir, &config, "reviewer", &target, "test", 3000, None, "r2")
                .unwrap();
        assert_eq!(result.output, "steered");
    }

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
            grant(toolset_mask(&["dispatch".into()]).unwrap()),
            axes(FreehandMode::Off, 0, ReceiptsMode::Full),
        );
        let executor =
            ToolExecutor::new(&dir, &memory, tools).with_dispatch(Some(DispatchConfig {
                implementer: Some(DispatchTarget {
                    harness: "morpheus".into(),
                    model: "fake-model".into(),
                    provider: None,
                    base_url: None,
                    api_key_env: None,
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
            let tools = active_tools(grant(0), policy);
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
            grant(0b11),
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
    fn only_small_granted_regular_reads_without_filters_can_run_inline() {
        let dir = crate::test_support::temp_dir("inline-read");
        let memory = MemoryStore::open(&dir).unwrap();
        let executor = ToolExecutor::new(&dir, &memory, vec![read_tool()]);
        let read = |path: &str| ToolCall::new("r", "read", json!({"path": path}));
        std::fs::write(dir.join("small"), b"hello\xff").unwrap();
        std::fs::write(dir.join("large"), vec![0; 8193]).unwrap();
        let small = read("small");
        assert!(executor.is_small_read(&small));
        assert_eq!(executor.execute(&small).content, "hello�");
        for path in ["large", ".", "missing", "../outside"] {
            assert!(!executor.is_small_read(&read(path)));
        }
        let denied = ToolExecutor::new(&dir, &memory, Vec::new());
        assert!(!denied.is_small_read(&small));
        assert!(denied.execute(&small).is_error);
        assert!(!executor
            .with_filter(PassThroughFilter)
            .is_small_read(&small));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn read_write_edit_and_bash_round_trip() {
        let dir = crate::test_support::temp_dir("tools-roundtrip");
        let memory = MemoryStore::open(&dir).unwrap();
        let tools = active_tools(
            grant(0b11),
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
            grant(0b11),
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
            grant(0b11),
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
            grant(0b11),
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

    #[test]
    fn read_handle_supports_selective_line_ranges_pattern_matching_and_rejects_invalid_inputs() {
        let dir = crate::test_support::temp_dir("tools-read-handle-slice");
        let memory = MemoryStore::open(&dir).unwrap();
        let body = (1..=10)
            .map(|n| {
                if n % 2 == 0 {
                    format!("line-{n:02}: needle match")
                } else {
                    format!("line-{n:02}: ordinary text")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let text_handle = memory.put_receipt(body.as_bytes()).unwrap();
        let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRfake-png";
        let image_handle = memory.put_receipt(png_bytes).unwrap();

        let tools = active_tools(
            grant(0b11),
            axes(FreehandMode::Off, 0b11, ReceiptsMode::Handle),
        );
        let executor = ToolExecutor::new(&dir, &memory, tools);

        // 1) Bare call remains identical for text and image handles.
        let bare_text = executor.execute(&ToolCall::new(
            "c_bare",
            "read_handle",
            json!({"handle": text_handle.handle}),
        ));
        assert!(!bare_text.is_error, "{}", bare_text.content);
        assert_eq!(bare_text.content, body);

        let bare_img = executor.execute(&ToolCall::new(
            "c_img",
            "read_handle",
            json!({"handle": image_handle.handle}),
        ));
        assert!(!bare_img.is_error, "{}", bare_img.content);
        assert_eq!(bare_img.images.len(), 1);

        // 2) Inclusive 1-based line-range slicing.
        let ranged = executor.execute(&ToolCall::new(
            "c_range",
            "read_handle",
            json!({"handle": text_handle.handle, "start_line": 3, "end_line": 5}),
        ));
        assert!(!ranged.is_error, "{}", ranged.content);
        assert!(ranged.content.contains("lines 3-5"), "{}", ranged.content);
        assert!(ranged.content.contains("line-03: ordinary text"));
        assert!(ranged.content.contains("line-04: needle match"));
        assert!(ranged.content.contains("line-05: ordinary text"));
        assert!(!ranged.content.contains("line-02:"));
        assert!(!ranged.content.contains("line-06:"));

        // 3) Pattern + max_matches filtering inside a window.
        let matched = executor.execute(&ToolCall::new(
            "c_pat",
            "read_handle",
            json!({
                "handle": text_handle.handle,
                "start_line": 2,
                "end_line": 10,
                "pattern": "needle",
                "max_matches": 2
            }),
        ));
        assert!(!matched.is_error, "{}", matched.content);
        assert!(
            matched.content.contains("matched 5, returned 2"),
            "{}",
            matched.content
        );
        assert!(matched.content.contains("2: line-02: needle match"));
        assert!(matched.content.contains("4: line-04: needle match"));
        assert!(!matched.content.contains("6: line-06: needle match"));

        // 4) Invalid ranges and empty pattern are rejected.
        for (id, args, expected_err) in [
            (
                "c_zero_start",
                json!({"handle": text_handle.handle, "start_line": 0}),
                "start_line",
            ),
            (
                "c_inverted",
                json!({"handle": text_handle.handle, "start_line": 5, "end_line": 3}),
                "end_line",
            ),
            (
                "c_empty_pat",
                json!({"handle": text_handle.handle, "pattern": ""}),
                "pattern",
            ),
        ] {
            let err = executor.execute(&ToolCall::new(id, "read_handle", args));
            assert!(err.is_error, "{id} should fail: {}", err.content);
            assert!(
                err.content.contains(expected_err),
                "{id} error should mention {expected_err}: {}",
                err.content
            );
        }

        // 5) Text slicing parameters on a binary image handle are rejected clearly.
        let img_slice = executor.execute(&ToolCall::new(
            "c_img_slice",
            "read_handle",
            json!({"handle": image_handle.handle, "start_line": 1, "end_line": 5}),
        ));
        assert!(img_slice.is_error);
        assert!(
            img_slice.content.contains("binary image handle"),
            "{}",
            img_slice.content
        );
        assert!(img_slice.images.is_empty());

        // 6) Direct helper metadata & clamping checks.
        let direct = slice_receipt_text(
            &body,
            &ReceiptSliceOptions {
                start_line: None,
                end_line: None,
                pattern: Some("needle"),
                max_matches: Some(999),
            },
        )
        .unwrap();
        assert_eq!(direct.total_lines, 10);
        assert_eq!(direct.total_bytes, body.len());
        assert_eq!(direct.matched_lines, Some(5));
        assert_eq!(direct.returned_lines, 5);
        assert_eq!(direct.returned_start_line, Some(2));
        assert_eq!(direct.returned_end_line, Some(10));
        assert_eq!(direct.max_matches, Some(MAX_RECEIPT_SLICE_MATCHES));
        assert!(!direct.truncated);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_handle_large_slice_truncates_once_and_reports_true_omitted_bytes() {
        let dir = crate::test_support::temp_dir("tools-read-handle-large-slice");
        let memory = MemoryStore::open(&dir).unwrap();
        let line = "a".repeat(4_000);
        let body = vec![line.as_str(); 100].join("\n");
        assert!(body.len() > 390 * 1024);
        let handle = memory.put_receipt(body.as_bytes()).unwrap();

        let tools = active_tools(
            grant(0b11),
            axes(FreehandMode::Off, 0b11, ReceiptsMode::Handle),
        );
        let executor = ToolExecutor::new(&dir, &memory, tools);

        let parse_truncated_bytes = |content: &str| -> (usize, usize) {
            let markers: Vec<_> = content.match_indices("\n[truncated ").collect();
            assert_eq!(
                markers.len(),
                1,
                "expected exactly one truncation marker, found {}: tail={:?}",
                markers.len(),
                &content[content.len().saturating_sub(200)..]
            );
            let marker_pos = markers[0].0;
            let suffix = &content[marker_pos..];
            let inner = suffix
                .strip_prefix("\n[truncated ")
                .and_then(|s| s.strip_suffix(" bytes]"))
                .unwrap_or_else(|| panic!("unexpected truncation footer: {suffix:?}"));
            let omitted: usize = inner
                .parse()
                .unwrap_or_else(|e| panic!("failed to parse omitted bytes from {inner:?}: {e}"));
            (marker_pos, omitted)
        };

        // 1) Non-pattern line range > MAX_TOOL_OUTPUT_BYTES.
        let ranged = executor.execute(&ToolCall::new(
            "c_large_range",
            "read_handle",
            json!({"handle": handle.handle, "start_line": 1, "end_line": 100}),
        ));
        assert!(!ranged.is_error, "{}", ranged.content);
        let ranged_header = ranged.content.lines().next().unwrap();
        assert!(
            ranged_header.contains("(truncated)"),
            "non-pattern header must include (truncated): {ranged_header}"
        );
        let (ranged_prefix_len, ranged_omitted) = parse_truncated_bytes(&ranged.content);
        assert!(
            ranged_prefix_len <= MAX_TOOL_OUTPUT_BYTES,
            "content before footer ({ranged_prefix_len}) exceeded MAX_TOOL_OUTPUT_BYTES ({MAX_TOOL_OUTPUT_BYTES})"
        );
        let expected_ranged_omitted = body.len() - (ranged_prefix_len - ranged_header.len() - 1);
        assert_eq!(ranged_omitted, expected_ranged_omitted);
        assert!(
            ranged_omitted > 130 * 1024,
            "expected >130 KiB omitted, got {ranged_omitted}"
        );

        // 2) Pattern match > MAX_TOOL_OUTPUT_BYTES.
        let patterned = executor.execute(&ToolCall::new(
            "c_large_pat",
            "read_handle",
            json!({"handle": handle.handle, "pattern": "a", "max_matches": 100}),
        ));
        assert!(!patterned.is_error, "{}", patterned.content);
        let pat_header = patterned.content.lines().next().unwrap();
        assert!(
            pat_header.contains("(truncated)"),
            "pattern header must include (truncated): {pat_header}"
        );
        let (pat_prefix_len, pat_omitted) = parse_truncated_bytes(&patterned.content);
        assert!(
            pat_prefix_len <= MAX_TOOL_OUTPUT_BYTES,
            "content before footer ({pat_prefix_len}) exceeded MAX_TOOL_OUTPUT_BYTES ({MAX_TOOL_OUTPUT_BYTES})"
        );
        let expected_pat_untruncated_len: usize = (1..=100)
            .map(|n| format!("{n}: {line}").len())
            .sum::<usize>()
            + 99;
        let expected_pat_omitted =
            expected_pat_untruncated_len - (pat_prefix_len - pat_header.len() - 1);
        assert_eq!(pat_omitted, expected_pat_omitted);
        assert!(
            pat_omitted > 130 * 1024,
            "expected >130 KiB omitted, got {pat_omitted}"
        );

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
            grant(0b11),
            axes(FreehandMode::Off, 0b11, ReceiptsMode::Full),
        );
        let executor = ToolExecutor::new(&dir, &memory, tools);
        let out = executor.execute(&ToolCall::new(
            "d1",
            "write",
            json!({"path": "dangling", "content": "pwned"}),
        ));
        assert!(
            out.is_error,
            "dangling symlink write must fail: {}",
            out.content
        );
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
            grant(0b11),
            axes(FreehandMode::Off, 0b11, ReceiptsMode::Full),
        );
        let executor = ToolExecutor::new(&dir, &memory, tools);

        let read_out = executor.execute(&ToolCall::new(
            "s1",
            "read",
            json!({"path": "escape_link/secret.txt"}),
        ));
        assert!(
            read_out.is_error,
            "symlink read escape should fail: {}",
            read_out.content
        );

        let write_out = executor.execute(&ToolCall::new(
            "s2",
            "write",
            json!({"path": "escape_link/pwn.txt", "content": "nope"}),
        ));
        assert!(
            write_out.is_error,
            "symlink write escape should fail: {}",
            write_out.content
        );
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
            grant(0b11),
            axes(FreehandMode::Off, 0b11, ReceiptsMode::Full),
        );
        let executor = ToolExecutor::new(&dir, &memory, tools);
        let out = executor.execute(&ToolCall::new("r1", "read", json!({"path": "huge.bin"})));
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
            grant(0b10),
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
        let read = ToolCall::new("c2", "read", json!({"path":"note.txt"}));
        assert_eq!(executor.execute(&read).content, "[redacted]");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn native_search_respects_gitignore_globs_binaries_and_symlinks() {
        let dir = crate::test_support::temp_dir("tools-search");
        let outside = crate::test_support::temp_dir("tools-search-outside");
        let memory = MemoryStore::open(&dir).unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("ignored_dir")).unwrap();
        std::fs::write(dir.join(".gitignore"), "ignored_dir/\n*.log\n!keep.log\n").unwrap();
        std::fs::write(
            dir.join("src/main.rs"),
            "fn hello() { println!(\"Morpheus\"); }\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/notes.md"), "morpheus lowercase match\n").unwrap();
        std::fs::write(dir.join("debug.log"), "Morpheus ignored log\n").unwrap();
        std::fs::write(dir.join("keep.log"), "Morpheus negated keep\n").unwrap();
        std::fs::write(dir.join("ignored_dir/secret.rs"), "Morpheus ignored dir\n").unwrap();
        std::fs::write(dir.join("src/blob.bin"), b"\0\x01Morpheus binary").unwrap();
        std::fs::write(outside.join("leak.rs"), "Morpheus outside root\n").unwrap();
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(outside.join("leak.rs"), dir.join("src/escape.rs"));

        // Read-only file grant (no repo_write) still gets `search`.
        let tools = active_tools(
            grant(0b10),
            axes(FreehandMode::Off, 0b10, ReceiptsMode::Full),
        );
        let executor = ToolExecutor::new(&dir, &memory, tools);

        // Case-sensitive search with glob filter
        let hit = executor.execute(&ToolCall::new(
            "s1",
            "search",
            json!({"pattern": "Morpheus", "glob": "*.rs"}),
        ));
        assert!(!hit.is_error, "{}", hit.content);
        assert!(hit.content.contains("src/main.rs:1:"), "{}", hit.content);
        assert!(!hit.content.contains("ignored_dir"), "{}", hit.content);
        assert!(!hit.content.contains("escape.rs"), "{}", hit.content);
        assert!(!hit.content.contains("blob.bin"), "{}", hit.content);

        // Case-insensitive search across workspace checks negation & binary skip
        let ci = executor.execute(&ToolCall::new(
            "s2",
            "search",
            json!({"pattern": "morpheus", "case_insensitive": true}),
        ));
        assert!(!ci.is_error, "{}", ci.content);
        assert!(ci.content.contains("src/main.rs:1:"), "{}", ci.content);
        assert!(ci.content.contains("src/notes.md:1:"), "{}", ci.content);
        assert!(ci.content.contains("keep.log:1:"), "{}", ci.content);
        assert!(!ci.content.contains("debug.log"), "{}", ci.content);
        assert!(!ci.content.contains("blob.bin"), "{}", ci.content);

        // File-list / glob mode (no pattern)
        let listed = executor.execute(&ToolCall::new(
            "s3",
            "search",
            json!({"glob": "src/**/*.rs"}),
        ));
        assert!(!listed.is_error, "{}", listed.content);
        assert_eq!(listed.content.trim(), "src/main.rs");

        // Escape path rejected
        let escaped = executor.execute(&ToolCall::new(
            "s4",
            "search",
            json!({"path": "../", "pattern": "Morpheus"}),
        ));
        assert!(escaped.is_error);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn in_process_dispatch_runs_native_morpheus_and_blocks_nesting() {
        let dir = crate::test_support::temp_dir("tools-inproc-dispatch");
        let memory = MemoryStore::open(&dir).unwrap();
        let dispatch_bit = toolset_mask(&["dispatch".into()]).unwrap();
        let tools = active_tools(
            grant(dispatch_bit),
            axes(FreehandMode::Off, dispatch_bit, ReceiptsMode::Full),
        );
        let cfg = DispatchConfig {
            implementer: Some(DispatchTarget {
                harness: "morpheus".into(),
                model: "deepseek-chat".into(),
                provider: Some("deepseek".into()),
                base_url: None,
                api_key_env: None,
            }),
            reviewer: None,
            tab: "main".into(),
            permission: None,
            timeout_ms: 5_000,
            read_only: false,
            binary: None,
            monitor: None,
            steers: None,
        };

        let executor = ToolExecutor::new(&dir, &memory, tools)
            .with_dispatch(Some(cfg))
            .with_in_process_dispatch(|role, target, task, _timeout| {
                assert_eq!(role, "implementer");
                assert_eq!(target.harness, "morpheus");
                assert!(task.contains("do fast work"));
                Ok(InProcessDispatchResult {
                    status: "ok".into(),
                    output: "completed in-process".into(),
                    is_error: false,
                })
            });

        let outcome = executor.execute(&ToolCall::new(
            "d1",
            "dispatch",
            json!({"role": "implementer", "task": "do fast work"}),
        ));
        assert!(!outcome.is_error, "{}", outcome.content);
        assert!(
            outcome.content.contains("mode=in-process"),
            "{}",
            outcome.content
        );
        assert!(
            outcome.content.contains("completed in-process"),
            "{}",
            outcome.content
        );

        // Nested in-process dispatch must be refused cleanly via RAII guard.
        {
            let _guard = enter_in_process_dispatch();
            let nested = executor.execute(&ToolCall::new(
                "d2",
                "dispatch",
                json!({"role": "implementer", "task": "nested"}),
            ));
            assert!(nested.is_error);
            assert!(nested.content.contains("nested dispatch is not allowed"));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_multi_edit_applies_all_or_rolls_back_cleanly() {
        let dir = crate::test_support::temp_dir("tools-multi-edit");
        let memory = MemoryStore::open(&dir).unwrap();
        let tools = active_tools(
            grant(0b11),
            axes(FreehandMode::Off, 0b11, ReceiptsMode::Full),
        );
        let executor = ToolExecutor::new(&dir, &memory, tools);

        let file = dir.join("sample.rs");
        let initial = "fn alpha() -> i32 { 1 }\nfn beta() -> i32 { 2 }\nfn gamma() -> i32 { 3 }\n";
        std::fs::write(&file, initial).unwrap();

        // 1) Out-of-order disjoint multi-edit succeeds atomically in one call.
        let ok = executor.execute(&ToolCall::new(
            "e1",
            "edit",
            json!({
                "path": "sample.rs",
                "edits": [
                    {"old_string": "fn gamma() -> i32 { 3 }", "new_string": "fn gamma() -> i32 { 30 }"},
                    {"old_string": "fn alpha() -> i32 { 1 }", "new_string": "fn alpha() -> i32 { 10 }"}
                ]
            }),
        ));
        assert!(!ok.is_error, "{}", ok.content);
        assert!(ok.content.contains("2 replacements"));
        let after_ok = std::fs::read_to_string(&file).unwrap();
        assert_eq!(
            after_ok,
            "fn alpha() -> i32 { 10 }\nfn beta() -> i32 { 2 }\nfn gamma() -> i32 { 30 }\n"
        );

        // 2) Missing second target aborts without writing first edit.
        let missing = executor.execute(&ToolCall::new(
            "e2",
            "edit",
            json!({
                "path": "sample.rs",
                "edits": [
                    {"old_string": "fn beta() -> i32 { 2 }", "new_string": "fn beta() -> i32 { 20 }"},
                    {"old_string": "fn nonexistent()", "new_string": "fn nope()"}
                ]
            }),
        ));
        assert!(missing.is_error);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), after_ok);

        // 3) Overlapping targets abort without modifying file.
        let overlap = executor.execute(&ToolCall::new(
            "e3",
            "edit",
            json!({
                "path": "sample.rs",
                "edits": [
                    {"old_string": "fn beta() -> i32", "new_string": "fn b() -> i32"},
                    {"old_string": "-> i32 { 2 }", "new_string": "-> u32 { 2 }"}
                ]
            }),
        ));
        assert!(overlap.is_error);
        assert!(overlap.content.contains("overlap"), "{}", overlap.content);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), after_ok);

        // 4) Ambiguous target aborts without modifying file.
        let dup = executor.execute(&ToolCall::new(
            "e4",
            "edit",
            json!({
                "path": "sample.rs",
                "edits": [
                    {"old_string": "fn beta() -> i32 { 2 }", "new_string": "fn beta() -> i32 { 22 }"},
                    {"old_string": "-> i32", "new_string": "-> i64"}
                ]
            }),
        ));
        assert!(dup.is_error);
        assert!(dup.content.contains("occurs 3 times"), "{}", dup.content);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), after_ok);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    fn marker_pids(marker: &str) -> Vec<u32> {
        let mut found = Vec::new();
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return found;
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Ok(pid) = name.parse::<u32>() else {
                continue;
            };
            let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
                continue;
            };
            if String::from_utf8_lossy(&cmdline).contains(marker) {
                found.push(pid);
            }
        }
        found
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancelling_a_turn_kills_a_running_bash_child_promptly() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let dir = crate::test_support::temp_dir("cancel-bash");
        let marker = format!("morpheus-cancel-bash-{}", std::process::id());
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_thread = Arc::clone(&cancel);
        let dir_thread = dir.clone();
        let marker_thread = marker.clone();
        let worker = std::thread::spawn(move || {
            let memory = MemoryStore::open(&dir_thread).unwrap();
            let tools = active_tools(
                grant(toolset_mask(&["terminal".into()]).unwrap()),
                axes(FreehandMode::Off, 0, ReceiptsMode::Full),
            );
            let executor =
                ToolExecutor::new(&dir_thread, &memory, tools).with_cancel(Some(cancel_thread));
            executor.execute(&ToolCall::new(
                "c1",
                "bash",
                json!({"command": format!("python3 -c 'import time; time.sleep(30)' {marker_thread}")}),
            ))
        });
        let started = Instant::now();
        while marker_pids(&marker).is_empty() && started.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!marker_pids(&marker).is_empty(), "tool child never started");
        let cancelled_at = Instant::now();
        cancel.store(true, Ordering::SeqCst);
        let outcome = worker.join().expect("tool thread");
        assert!(
            cancelled_at.elapsed() < Duration::from_secs(5),
            "a cancelled bash tool waited for its own deadline: {:?}",
            cancelled_at.elapsed()
        );
        assert!(
            outcome.content.contains("cancel") || outcome.is_error,
            "cancellation must surface as a tool error: {outcome:?}"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker_pids(&marker).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            marker_pids(&marker).is_empty(),
            "cancelled bash left an orphan: {:?}",
            marker_pids(&marker)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cancelling_a_turn_kills_a_delegated_subprocess_promptly() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let dir = crate::test_support::temp_dir("cancel-dispatch");
        let marker = format!("morpheus-cancel-dispatch-{}", std::process::id());
        let script = dir.join("slow.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\nexec python3 -c 'import time; time.sleep(30)' {marker}\n"),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let memory = MemoryStore::open(&dir).unwrap();
        let tools = active_tools(
            grant(toolset_mask(&["dispatch".into()]).unwrap()),
            axes(FreehandMode::Off, 0, ReceiptsMode::Full),
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let config = DispatchConfig {
            implementer: Some(DispatchTarget {
                harness: "reasonix".into(),
                model: "test".into(),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            binary: Some(script),
            monitor: None,
            steers: None,
            ..DispatchConfig::default()
        };
        let executor = ToolExecutor::new(&dir, &memory, tools)
            .with_cancel(Some(Arc::clone(&cancel)))
            .with_dispatch(Some(config));

        let marker_wait = Instant::now();
        let cancel_thread = Arc::clone(&cancel);
        let marker_thread = marker.clone();
        let canceller = std::thread::spawn(move || {
            while marker_pids(&marker_thread).is_empty()
                && marker_wait.elapsed() < Duration::from_secs(10)
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            cancel_thread.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let outcome = executor.execute(&ToolCall::new(
            "d1",
            "dispatch",
            json!({"role": "implementer", "task": "run the slow child"}),
        ));
        let _ = canceller.join();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "cancelled dispatch waited for the child's 30s sleep: {:?}",
            started.elapsed()
        );
        assert!(outcome.is_error, "cancelled dispatch: {outcome:?}");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker_pids(&marker).is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            marker_pids(&marker).is_empty(),
            "cancelled dispatch left an orphan: {:?}",
            marker_pids(&marker)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quiet_watchdog_threshold_clamps_minimum_and_defaults_to_30s() {
        assert_eq!(
            quiet_watchdog_threshold_from(None),
            Duration::from_millis(DEFAULT_QUIET_WATCHDOG_MS)
        );
        assert_eq!(
            quiet_watchdog_threshold_from(Some("10")),
            Duration::from_millis(MIN_QUIET_WATCHDOG_MS)
        );
        assert_eq!(
            quiet_watchdog_threshold_from(Some("250")),
            Duration::from_millis(250)
        );
        assert_eq!(
            quiet_watchdog_threshold_from(Some("not-a-number")),
            Duration::from_millis(DEFAULT_QUIET_WATCHDOG_MS)
        );
    }

    #[test]
    fn quiet_alive_child_emits_waiting_and_completes_without_being_killed() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temp_dir("quiet-watchdog");
        let script = dir.join("quiet-child");
        std::fs::write(
            &script,
            "#!/bin/sh\nsleep 0.25\nprintf '%s\\n' '{\"status\":\"ok\",\"output\":\"quietly done\"}'\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let events: Arc<Mutex<Vec<DispatchEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let sink_events = Arc::clone(&events);
        let config = DispatchConfig {
            implementer: Some(DispatchTarget {
                harness: "reasonix".into(),
                model: "test".into(),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            binary: Some(script),
            monitor: Some(Arc::new(move |event| {
                sink_events.lock().unwrap().push(event);
            })),
            ..DispatchConfig::default()
        };
        let target = config.implementer.clone().unwrap();
        let lineage =
            SessionLineageRecord::delegated("main", None, "implementer", Some("s1"), None);
        let result = run_session_dispatch_with_watchdog(
            &dir,
            &config,
            &lineage,
            &target,
            "quiet task",
            0,
            None,
            Duration::from_millis(60),
        )
        .unwrap();
        assert_eq!(result.status, "ok");
        assert!(!result.is_error);
        assert!(result.output.contains("quietly done"), "{}", result.output);

        let recorded = events.lock().unwrap();
        let waiting: Vec<&str> = recorded
            .iter()
            .filter_map(|ev| match ev {
                DispatchEvent::Waiting { id, reason } if id == "s1" => Some(reason.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            !waiting.is_empty(),
            "expected at least one Waiting event, got: {recorded:?}"
        );
        assert!(
            waiting[0].contains("still alive"),
            "Waiting reason should state child is still alive: {}",
            waiting[0]
        );
        // Backoff must keep event volume small (never flooding dozens of events in 250ms).
        assert!(
            waiting.len() <= 3,
            "expected backed-off Waiting events, got {}: {waiting:?}",
            waiting.len()
        );
        // AgentEvent::from_dispatch lifts Waiting cleanly.
        let lifted = AgentEvent::from_dispatch(
            Some("run-1".into()),
            Some("s1".into()),
            1,
            &DispatchEvent::Waiting {
                id: "s1".into(),
                reason: waiting[0].to_string(),
            },
        );
        assert_eq!(
            lifted.kind,
            AgentEventKind::Waiting {
                reason: waiting[0].to_string()
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_session_dispatch_missing_workspace_names_workspace_path() {
        let dir = crate::test_support::temp_dir("dispatch-missing-ws");
        let missing_ws = dir.join("does-not-exist-workspace");
        let fake_bin = dir.join("fake-morpheus");
        std::fs::write(&fake_bin, "#!/bin/sh\nexit 0\n").unwrap();

        let config = DispatchConfig {
            implementer: Some(DispatchTarget {
                harness: "reasonix".into(),
                model: "test".into(),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            binary: Some(fake_bin),
            ..DispatchConfig::default()
        };
        let target = config.implementer.clone().unwrap();
        let lineage =
            SessionLineageRecord::delegated("main", None, "implementer", Some("s1"), None);
        let err = run_session_dispatch(&missing_ws, &config, &lineage, &target, "task", 0, None)
            .unwrap_err()
            .to_string();
        assert!(
            err.to_lowercase().contains("workspace"),
            "expected workspace diagnostic, got: {err}"
        );
        assert!(
            err.contains(&missing_ws.display().to_string()),
            "expected missing workspace path in error, got: {err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_session_dispatch_missing_explicit_binary_names_exe_path() {
        let dir = crate::test_support::temp_dir("dispatch-missing-bin");
        let missing_bin = dir.join("nonexistent-morpheus-binary");

        let config = DispatchConfig {
            implementer: Some(DispatchTarget {
                harness: "reasonix".into(),
                model: "test".into(),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            binary: Some(missing_bin.clone()),
            ..DispatchConfig::default()
        };
        let target = config.implementer.clone().unwrap();
        let lineage =
            SessionLineageRecord::delegated("main", None, "implementer", Some("s1"), None);
        let err = run_session_dispatch(&dir, &config, &lineage, &target, "task", 0, None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&missing_bin.display().to_string()),
            "expected missing explicit binary path in error, got: {err}"
        );

        // Bare command name not on PATH must also fail closed and name the binary.
        let bare_name = "morpheus-definitely-nonexistent-explicit-bin-xyz";
        let bare_config = DispatchConfig {
            binary: Some(PathBuf::from(bare_name)),
            ..config
        };
        let bare_err = run_session_dispatch(&dir, &bare_config, &lineage, &target, "task", 0, None)
            .unwrap_err()
            .to_string();
        assert!(
            bare_err.contains(bare_name),
            "expected missing bare binary name in error, got: {bare_err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dispatch_args_propagates_base_url_flag() {
        let dir = crate::test_support::temp_dir("dispatch-args-base-url");
        let target = DispatchTarget {
            harness: "morpheus".into(),
            model: "qwen2.5-coder:32b".into(),
            provider: Some("ollama".into()),
            base_url: Some("http://192.168.1.99:11434/v1".into()),
            api_key_env: Some("CUSTOM_KEY".into()),
        };
        let cfg = DispatchConfig {
            implementer: Some(target.clone()),
            tab: "main".into(),
            ..DispatchConfig::default()
        };
        let lineage = SessionLineageRecord::delegated("main", None, "implementer", None, None);
        let args = dispatch_args(&dir, &cfg, "implementer", &target, "do work", &lineage).unwrap();
        let pos = args
            .iter()
            .position(|a| a == "--base-url")
            .expect("expected --base-url in dispatch args");
        assert_eq!(args[pos + 1], "http://192.168.1.99:11434/v1");
        let key_pos = args
            .iter()
            .position(|a| a == "--api-key-env")
            .expect("expected --api-key-env in dispatch args");
        assert_eq!(args[key_pos + 1], "CUSTOM_KEY");

        // Invalid api_key_env values (leading dash, spaces, shell metachars) must not be forwarded.
        for bad in ["-BAD", "FOO BAR", "FOO;rm", ""] {
            let mut bad_target = target.clone();
            bad_target.api_key_env = Some(bad.into());
            let bad_args =
                dispatch_args(&dir, &cfg, "implementer", &bad_target, "do work", &lineage).unwrap();
            assert!(
                !bad_args.iter().any(|a| a == "--api-key-env"),
                "invalid api_key_env {bad:?} must not be forwarded: {bad_args:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dispatch_args_with_sandbox_propagates_sandbox_flag() {
        let dir = crate::test_support::temp_dir("dispatch-sandbox-args");
        let target = DispatchTarget {
            harness: "morpheus".into(),
            model: "test-model".into(),
            provider: Some("openai".into()),
            base_url: None,
            api_key_env: None,
        };
        let cfg = DispatchConfig {
            implementer: Some(target.clone()),
            ..DispatchConfig::default()
        };
        let lineage = SessionLineageRecord::delegated("main", None, "implementer", None, None);

        let off_args = dispatch_args_with_sandbox(
            &dir,
            &cfg,
            "implementer",
            &target,
            "do work",
            &lineage,
            SandboxMode::Off,
        )
        .unwrap();
        assert!(!off_args.iter().any(|a| a == "--sandbox"), "{off_args:?}");

        for mode in [SandboxMode::Auto, SandboxMode::Strict] {
            let args = dispatch_args_with_sandbox(
                &dir,
                &cfg,
                "implementer",
                &target,
                "do work",
                &lineage,
                mode,
            )
            .unwrap();
            assert!(
                args.windows(2).any(|w| w == ["--sandbox", mode.as_str()]),
                "missing --sandbox {} in {args:?}",
                mode.as_str()
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn bash_with_backgrounded_sleep_returns_promptly_and_leaves_no_orphan() {
        let dir = crate::test_support::temp_dir("bash-bg-orphan");
        let memory = MemoryStore::open(&dir).unwrap();
        let exec = ToolExecutor::new(&dir, &memory, vec![bash_tool()]);
        let pid_file = dir.join("bg.pid");

        let started = Instant::now();
        let outcome = exec.execute(&ToolCall::new(
            "bg1",
            "bash",
            json!({
                "command": format!("echo ok; sleep 30 & echo $! > '{}'", pid_file.display()),
                "timeout_ms": 10_000
            }),
        ));
        let elapsed = started.elapsed();

        assert!(!outcome.is_error, "unexpected error: {}", outcome.content);
        assert!(
            outcome.content.contains("ok"),
            "stdout: {}",
            outcome.content
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "bash with backgrounded sleep hung for {:?}",
            elapsed
        );

        let bg_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
            .expect("background pid recorded")
            .trim()
            .parse()
            .expect("numeric pid");
        let mut dead = false;
        for _ in 0..40 {
            let rc = unsafe { libc::kill(bg_pid, 0) };
            if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            dead,
            "background sleep child (pid {bg_pid}) survived as orphan"
        );

        // Also verify the exact repro command verbatim (`echo ok; sleep 30 &`).
        let started2 = Instant::now();
        let outcome2 = exec.execute(&ToolCall::new(
            "bg2",
            "bash",
            json!({"command": "echo ok; sleep 30 &", "timeout_ms": 10_000}),
        ));
        assert!(!outcome2.is_error, "unexpected error: {}", outcome2.content);
        assert!(
            outcome2.content.contains("ok"),
            "stdout: {}",
            outcome2.content
        );
        assert!(
            started2.elapsed() < Duration::from_secs(2),
            "verbatim repro hung for {:?}",
            started2.elapsed()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn dispatch_subprocess_cleans_up_backgrounded_child_on_exit_and_cancel() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temp_dir("dispatch-bg-pgid");
        let pid_file = dir.join("child_bg.pid");
        let script = dir.join("fake-dispatch.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > '{}'\nprintf '{{\"status\":\"ok\",\"output\":\"done\"}}\\n'\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let target = DispatchTarget {
            harness: "morpheus".into(),
            model: "test".into(),
            provider: None,
            base_url: None,
            api_key_env: None,
        };
        let cfg = DispatchConfig {
            implementer: Some(target.clone()),
            binary: Some(script),
            ..DispatchConfig::default()
        };
        let lineage =
            SessionLineageRecord::delegated("main", None, "implementer", Some("s1"), None);

        let started = Instant::now();
        let res = run_session_dispatch_with_sandbox(
            &dir,
            &cfg,
            &lineage,
            &target,
            "task",
            10_000,
            None,
            SandboxMode::Strict,
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(res.status, "ok");
        assert!(!res.is_error);
        assert!(
            elapsed < Duration::from_secs(2),
            "dispatch hung for {:?}",
            elapsed
        );

        let bg_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
            .expect("background pid recorded")
            .trim()
            .parse()
            .expect("numeric pid");
        let mut dead = false;
        for _ in 0..40 {
            let rc = unsafe { libc::kill(bg_pid, 0) };
            if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            dead,
            "dispatch background child (pid {bg_pid}) survived as orphan"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_directory_lists_sorted_respects_gitignore_and_symlink_containment() {
        let dir = crate::test_support::temp_dir("read-dir-smart");
        let outside = crate::test_support::temp_dir("read-dir-outside");
        std::fs::write(outside.join("secret.txt"), "top secret").unwrap();
        std::fs::write(dir.join(".gitignore"), "*.log\nignored_dir/\n").unwrap();
        std::fs::create_dir_all(dir.join("beta_dir")).unwrap();
        std::fs::create_dir_all(dir.join("alpha_dir")).unwrap();
        std::fs::create_dir_all(dir.join("ignored_dir")).unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("z_file.txt"), "hello").unwrap();
        std::fs::write(dir.join("a_file.rs"), "x".repeat(2048)).unwrap();
        std::fs::write(dir.join("skip.log"), "ignored").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.txt"), dir.join("escape_link.txt"))
                .unwrap();
            std::os::unix::fs::symlink(dir.join("z_file.txt"), dir.join("local_link.txt")).unwrap();
        }

        let memory = MemoryStore::open(dir.join(".morpheus")).unwrap();
        let file_mask = toolset_mask(&["file".to_string()]).unwrap();
        let tools = active_tools(
            grant(file_mask),
            axes(FreehandMode::Off, file_mask, ReceiptsMode::Full),
        );
        let exec = ToolExecutor::new(&dir, &memory, tools);

        let res = exec.execute(&ToolCall::new("r1", "read", json!({"path": "."})));
        assert!(!res.is_error, "{}", res.content);
        let lines: Vec<&str> = res.content.lines().collect();
        // Directories come first, sorted, with trailing `/`; ignored/target/escape symlink omitted.
        assert_eq!(lines[0], "alpha_dir/");
        assert_eq!(lines[1], "beta_dir/");
        assert!(!res.content.contains("target/"));
        assert!(!res.content.contains("ignored_dir/"));
        assert!(!res.content.contains("skip.log"));
        assert!(!res.content.contains("escape_link.txt"));
        assert!(res.content.contains("a_file.rs (2.0 KiB)"));
        assert!(res.content.contains("z_file.txt (5 B)"));
        #[cfg(unix)]
        assert!(res.content.contains("local_link.txt (5 B)"));

        // Optional start_line / end_line slicing works on directory listings.
        let sliced = exec.execute(&ToolCall::new(
            "r2",
            "read",
            json!({"path": ".", "start_line": 2, "end_line": 3}),
        ));
        assert!(!sliced.is_error);
        assert_eq!(sliced.content.lines().count(), 2);
        assert_eq!(sliced.content.lines().next().unwrap(), "beta_dir/");

        // Cap at 200 entries with omission footer.
        let big_dir = dir.join("many");
        std::fs::create_dir_all(&big_dir).unwrap();
        for i in 0..215 {
            std::fs::write(big_dir.join(format!("f_{i:03}.txt")), "x").unwrap();
        }
        let capped = exec.execute(&ToolCall::new("r3", "read", json!({"path": "many"})));
        assert!(!capped.is_error);
        assert!(capped.content.contains("... (15 more entries omitted)"));
        assert_eq!(capped.content.lines().count(), 201);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn read_and_edit_hashline_single_batch_shorthand_and_rejects_mixed_batch() {
        let dir = crate::test_support::temp_dir("hashline-tools");
        let file = dir.join("demo.rs");
        std::fs::write(&file, "fn one() {}\nfn two() {}\nfn three() {}\n").unwrap();

        let memory = MemoryStore::open(dir.join(".morpheus")).unwrap();
        let file_mask = toolset_mask(&["file".to_string()]).unwrap();
        let tools = active_tools(
            grant(file_mask),
            axes(FreehandMode::Off, file_mask, ReceiptsMode::Full),
        );
        let exec = ToolExecutor::new(&dir, &memory, tools.clone());

        // Default read stays raw for backwards compatibility.
        let raw = exec.execute(&ToolCall::new("r1", "read", json!({"path": "demo.rs"})));
        assert!(!raw.is_error);
        assert_eq!(raw.content, "fn one() {}\nfn two() {}\nfn three() {}\n");

        // Per-call hashlines=true emits LINE#HASH| prefixes.
        let hashed = exec.execute(&ToolCall::new(
            "r2",
            "read",
            json!({"path": "demo.rs", "hashlines": true}),
        ));
        assert!(!hashed.is_error);
        let h1 = crate::hashline::line_hash_str("fn one() {}");
        let h2 = crate::hashline::line_hash_str("fn two() {}");
        let h3 = crate::hashline::line_hash_str("fn three() {}");
        assert_eq!(
            hashed.content,
            format!("1#{h1}|fn one() {{}}\n2#{h2}|fn two() {{}}\n3#{h3}|fn three() {{}}")
        );

        // Reject mixing old_string and hashline in the same edits batch without touching file.
        let mixed = exec.execute(&ToolCall::new(
            "e_bad",
            "edit",
            json!({
                "path": "demo.rs",
                "edits": [
                    {"old_string": "fn one() {}", "new_string": "fn ONE() {}"},
                    {"anchor": format!("2#{h2}"), "content": "fn TWO() {}"}
                ]
            }),
        ));
        assert!(mixed.is_error);
        assert!(mixed.content.contains("cannot mix"));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "fn one() {}\nfn two() {}\nfn three() {}\n"
        );

        // Batch hashline edit with shorthand `before`, `replace`, and `after`.
        let batch = exec.execute(&ToolCall::new(
            "e_ok",
            "edit",
            json!({
                "path": "demo.rs",
                "edits": [
                    {"before": format!("1#{h1}"), "content": "// header"},
                    {"anchor": format!("2#{h2}"), "content": "fn two_updated() {}"},
                    {"after": format!("3#{h3}"), "content": "// footer"}
                ]
            }),
        ));
        assert!(!batch.is_error, "{}", batch.content);
        assert!(batch.content.contains("3 hashline edits"));
        assert!(batch.content.contains("fn two_updated() {}"));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "// header\nfn one() {}\nfn two_updated() {}\nfn three() {}\n// footer\n"
        );

        // Executor with_hashlines(true) defaults read to hashlines.
        let exec_hash = ToolExecutor::new(&dir, &memory, tools).with_hashlines(true);
        let default_hash = exec_hash.execute(&ToolCall::new(
            "r3",
            "read",
            json!({"path": "demo.rs", "start_line": 1, "end_line": 1}),
        ));
        assert!(!default_hash.is_error);
        let h_hdr = crate::hashline::line_hash_str("// header");
        assert_eq!(default_hash.content, format!("1#{h_hdr}|// header"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_regex_case_insensitive_invalid_context_hunks_and_zero_read_hashline_edit() {
        let dir = crate::test_support::temp_dir("search-regex-hashline");
        let file = dir.join("lib.rs");
        std::fs::write(
            &file,
            "line1\nfn Alpha_Handler(x: i32) -> i32 {\n    x + 1\n}\nspacer1\nspacer2\nspacer3\nfn beta_handler() {}\nend\n",
        )
        .unwrap();

        let memory = MemoryStore::open(dir.join(".morpheus")).unwrap();
        let file_mask = toolset_mask(&["file".to_string()]).unwrap();
        let tools = active_tools(
            grant(file_mask),
            axes(FreehandMode::Off, file_mask, ReceiptsMode::Full),
        );
        let exec = ToolExecutor::new(&dir, &memory, tools);

        // Invalid regex returns a clean tool error.
        let bad = exec.execute(&ToolCall::new(
            "s_bad",
            "search",
            json!({"pattern": "(unclosed", "regex": true}),
        ));
        assert!(bad.is_error);
        assert!(bad.content.contains("invalid regex"));

        // Case-insensitive regex + context=1 produces merged hunks separated by `--`.
        let ctx = exec.execute(&ToolCall::new(
            "s_ctx",
            "search",
            json!({
                "pattern": r"^fn\s+[a-z]+_handler\(",
                "regex": true,
                "case_insensitive": true,
                "context": 1
            }),
        ));
        assert!(!ctx.is_error, "{}", ctx.content);
        let lines: Vec<&str> = ctx.content.lines().collect();
        assert_eq!(
            lines,
            vec![
                "lib.rs-1-line1",
                "lib.rs:2:fn Alpha_Handler(x: i32) -> i32 {",
                "lib.rs-3-    x + 1",
                "--",
                "lib.rs-7-spacer3",
                "lib.rs:8:fn beta_handler() {}",
                "lib.rs-9-end",
            ]
        );

        // Zero-read search(hashlines: true) -> edit(anchor: ...) round trip.
        let sh = exec.execute(&ToolCall::new(
            "s_hash",
            "search",
            json!({
                "pattern": r"fn beta_handler\(\)",
                "regex": true,
                "hashlines": true
            }),
        ));
        assert!(!sh.is_error, "{}", sh.content);
        let expected_h = crate::hashline::line_hash_str("fn beta_handler() {}");
        assert_eq!(
            sh.content,
            format!("lib.rs:8#{expected_h}|fn beta_handler() {{}}")
        );

        // Extract `8#HH` directly from the search line and edit without calling `read`.
        let anchor = sh
            .content
            .strip_prefix("lib.rs:")
            .unwrap()
            .split('|')
            .next()
            .unwrap();
        let edited = exec.execute(&ToolCall::new(
            "e_direct",
            "edit",
            json!({
                "path": "lib.rs",
                "anchor": anchor,
                "content": "fn beta_handler_v2() {}"
            }),
        ));
        assert!(!edited.is_error, "{}", edited.content);
        let updated = std::fs::read_to_string(&file).unwrap();
        assert!(updated.contains("fn beta_handler_v2() {}"));
        assert!(!updated.contains("fn beta_handler() {}"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn conflict_virtual_uri_lists_inspects_and_resolves_atomically() {
        let dir = crate::test_support::temp_dir("virtual-uri-conflict");
        let memory = MemoryStore::open(&dir).unwrap();
        let exec = ToolExecutor::new(&dir, &memory, vec![read_tool(), write_tool()]);

        // Empty workspace -> clean message.
        let empty = exec.execute(&ToolCall::new("c0", "read", json!({"path": "conflict://"})));
        assert!(!empty.is_error);
        assert_eq!(empty.content, "No merge conflicts found.");

        // Write a 2-way conflict and a diff3 3-way conflict.
        let f1 = dir.join("a.txt");
        std::fs::write(
            &f1,
            "top\n<<<<<<< HEAD\nours_a\n=======\ntheirs_a\n>>>>>>> feature\nbottom\n",
        )
        .unwrap();
        let f2 = dir.join("b.txt");
        std::fs::write(
            &f2,
            "head\n<<<<<<< HEAD\nours_b\n||||||| base\nbase_b\n=======\ntheirs_b\n>>>>>>> feat\ntail\n",
        )
        .unwrap();

        let list = exec.execute(&ToolCall::new("c1", "read", json!({"path": "conflict://"})));
        assert!(!list.is_error, "{}", list.content);
        assert!(list.content.contains("conflict://1  a.txt:2-6"));
        assert!(list.content.contains("conflict://2  b.txt:2-8"));

        // Inspect conflict://2 (diff3) shows @ours, @base, @theirs.
        let inspect2 = exec.execute(&ToolCall::new(
            "c2",
            "read",
            json!({"path": "conflict://2"}),
        ));
        assert!(!inspect2.is_error, "{}", inspect2.content);
        assert!(inspect2.content.contains("@ours"));
        assert!(inspect2.content.contains("ours_b"));
        assert!(inspect2.content.contains("@base"));
        assert!(inspect2.content.contains("base_b"));
        assert!(inspect2.content.contains("@theirs"));
        assert!(inspect2.content.contains("theirs_b"));

        // @base on 2-way conflict://1 fails cleanly.
        let bad_base = exec.execute(&ToolCall::new(
            "c3",
            "write",
            json!({"path": "conflict://1", "content": "@base"}),
        ));
        assert!(bad_base.is_error);
        assert!(bad_base.content.contains("no diff3 @base"));

        // Resolve conflict://2 using @base.
        let res_base = exec.execute(&ToolCall::new(
            "c4",
            "write",
            json!({"path": "conflict://2", "content": "@base"}),
        ));
        assert!(!res_base.is_error, "{}", res_base.content);
        assert_eq!(
            std::fs::read_to_string(&f2).unwrap(),
            "head\nbase_b\ntail\n"
        );

        // Resolve remaining conflict://1 using custom merged text.
        let res_custom = exec.execute(&ToolCall::new(
            "c5",
            "write",
            json!({"path": "conflict://1", "content": "merged_a"}),
        ));
        assert!(!res_custom.is_error, "{}", res_custom.content);
        assert_eq!(
            std::fs::read_to_string(&f1).unwrap(),
            "top\nmerged_a\nbottom\n"
        );

        // Also test @ours and @theirs.
        std::fs::write(&f1, "<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> branch\n").unwrap();
        let res_ours = exec.execute(&ToolCall::new(
            "c6",
            "write",
            json!({"path": "conflict://1", "content": "@ours"}),
        ));
        assert!(!res_ours.is_error, "{}", res_ours.content);
        assert_eq!(std::fs::read_to_string(&f1).unwrap(), "left\n");

        std::fs::write(&f1, "<<<<<<< HEAD\nleft\n=======\nright\n>>>>>>> branch\n").unwrap();
        let res_theirs = exec.execute(&ToolCall::new(
            "c7",
            "write",
            json!({"path": "conflict://1", "content": "@theirs"}),
        ));
        assert!(!res_theirs.is_error, "{}", res_theirs.content);
        assert_eq!(std::fs::read_to_string(&f1).unwrap(), "right\n");

        let done = exec.execute(&ToolCall::new("c8", "read", json!({"path": "conflict://"})));
        assert_eq!(done.content, "No merge conflicts found.");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue_and_pr_virtual_uris_enforce_remote_gate_and_fetch_mock_github() {
        let _guard = crate::test_support::env_lock();
        let dir = crate::test_support::temp_dir("virtual-uri-github");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(
            dir.join(".git/config"),
            "[remote \"origin\"]\n\turl = git@github.com:acme/morpheus-demo.git\n",
        )
        .unwrap();
        let memory = MemoryStore::open(&dir).unwrap();

        // 1) Refused cleanly when allow_remote is false (default).
        let exec_local = ToolExecutor::new(&dir, &memory, vec![read_tool()]);
        let refused_issue =
            exec_local.execute(&ToolCall::new("g0", "read", json!({"path": "issue://42"})));
        assert!(refused_issue.is_error);
        assert!(refused_issue.content.contains("remote"));
        let refused_pr =
            exec_local.execute(&ToolCall::new("g1", "read", json!({"path": "pr://7"})));
        assert!(refused_pr.is_error);
        assert!(refused_pr.content.contains("remote"));

        // 2) Mock HTTP GitHub API server for issue:// and pr://.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for _ in 0..5 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = std::io::Read::read(&mut stream, &mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("");
                let body = if path == "/repos/other/repo/issues/42" {
                    r#"{"title":"Crash on \u001b[31mstartup\u001b[0m","state":"open","user":{"login":"alice"},"labels":[{"name":"bug"}],"body":"Stack trace here"}"#
                } else if path.starts_with("/repos/other/repo/issues/42/comments") {
                    r#"[{"user":{"login":"bob"},"body":"Reproduced locally"}]"#
                } else if path == "/repos/acme/morpheus-demo/pulls/7" {
                    r#"{"title":"Add virtual URIs","state":"open","draft":false,"merged":false,"user":{"login":"carol"},"labels":[{"name":"enhancement"}],"head":{"ref":"feat/uris"},"base":{"ref":"main"},"body":"Zero schema tax."}"#
                } else if path.starts_with("/repos/acme/morpheus-demo/issues/7/comments") {
                    r#"[{"user":{"login":"dave"},"body":"LGTM"}]"#
                } else if path.starts_with("/repos/acme/morpheus-demo/pulls/7/files") {
                    r#"[{"filename":"src/tools.rs","status":"modified","additions":40,"deletions":2}]"#
                } else {
                    "{}"
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = std::io::Write::write_all(&mut stream, resp.as_bytes());
            }
        });

        let prev_api = std::env::var_os("MORPHEUS_GITHUB_API");
        unsafe {
            std::env::set_var("MORPHEUS_GITHUB_API", format!("http://{addr}"));
        }

        let exec_remote =
            ToolExecutor::new(&dir, &memory, vec![read_tool()]).with_allow_remote(true);

        let issue_out = exec_remote.execute(&ToolCall::new(
            "g2",
            "read",
            json!({"path": "issue://other/repo#42"}),
        ));
        assert!(!issue_out.is_error, "{}", issue_out.content);
        assert!(issue_out
            .content
            .contains("[Issue other/repo#42] Crash on startup"));
        assert!(!issue_out.content.contains("\x1b[31m"));
        assert!(issue_out.content.contains("@alice"));
        assert!(issue_out.content.contains("bug"));
        assert!(issue_out.content.contains("@bob: Reproduced locally"));

        let pr_out = exec_remote.execute(&ToolCall::new("g3", "read", json!({"path": "pr://7"})));
        assert!(!pr_out.is_error, "{}", pr_out.content);
        assert!(pr_out
            .content
            .contains("[PR acme/morpheus-demo#7] Add virtual URIs"));
        assert!(pr_out.content.contains("Branch: feat/uris -> main"));
        assert!(pr_out.content.contains("src/tools.rs (modified, +40/-2)"));
        assert!(pr_out.content.contains("@dave: LGTM"));

        unsafe {
            match prev_api {
                Some(v) => std::env::set_var("MORPHEUS_GITHUB_API", v),
                None => std::env::remove_var("MORPHEUS_GITHUB_API"),
            }
        }
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn bash_strips_numbered_provider_secret_sibling_env() {
        let _guard = crate::test_support::env_lock();
        let dir = crate::test_support::temp_dir("bash-strip-sibling-key");
        let memory = MemoryStore::open(&dir).unwrap();
        let prev = std::env::var_os("OPENAI_API_KEY_1");
        unsafe {
            std::env::set_var("OPENAI_API_KEY_1", "sk-sibling-secret-do-not-leak");
        }
        let exec = ToolExecutor::new(&dir, &memory, vec![bash_tool()]);
        let out = exec.execute(&ToolCall::new(
            "b1",
            "bash",
            json!({"command": "printf 'VAL=%s' \"${OPENAI_API_KEY_1:-unset}\""}),
        ));
        unsafe {
            match prev {
                Some(v) => std::env::set_var("OPENAI_API_KEY_1", v),
                None => std::env::remove_var("OPENAI_API_KEY_1"),
            }
        }
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("VAL=unset"),
            "bash must strip OPENAI_API_KEY_1, got: {}",
            out.content
        );
        assert!(!out.content.contains("sk-sibling-secret-do-not-leak"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_conflicts_uses_git_relative_when_rooted_in_subdirectory() {
        let repo = crate::test_support::temp_dir("conflict-git-subdir");
        let subdir = repo.join("packages/sub");
        std::fs::create_dir_all(&subdir).unwrap();

        let run_git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .expect("git command")
        };

        assert!(run_git(&["init", "-b", "main"]).status.success());
        std::fs::write(subdir.join("app.txt"), "base\n").unwrap();
        assert!(run_git(&["add", "."]).status.success());
        assert!(run_git(&["commit", "-m", "init"]).status.success());

        assert!(run_git(&["checkout", "-b", "feature"]).status.success());
        std::fs::write(subdir.join("app.txt"), "feature-line\n").unwrap();
        assert!(run_git(&["commit", "-am", "feature"]).status.success());

        assert!(run_git(&["checkout", "main"]).status.success());
        std::fs::write(subdir.join("app.txt"), "main-line\n").unwrap();
        assert!(run_git(&["commit", "-am", "main"]).status.success());

        let merge_out = run_git(&["merge", "feature"]);
        assert!(!merge_out.status.success(), "expected merge conflict");

        let memory = MemoryStore::open(&subdir).unwrap();
        let exec = ToolExecutor::new(&subdir, &memory, vec![read_tool()]);
        let out = exec.execute(&ToolCall::new("c1", "read", json!({"path": "conflict://"})));
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("conflict://1") && out.content.contains("app.txt"),
            "expected subdirectory-relative conflict://1 for app.txt, got: {}",
            out.content
        );
        assert!(
            !out.content.contains("packages/sub/app.txt"),
            "expected relative path inside subdir, got: {}",
            out.content
        );
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn github_virtual_uri_rejects_301_redirect_and_scrubs_token_from_errors() {
        let _guard = crate::test_support::env_lock();
        let dir = crate::test_support::temp_dir("virtual-uri-github-hardening");
        let memory = MemoryStore::open(&dir).unwrap();
        let secret_token = "ghp_regression_secret_token_987654";

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let tok_clone = secret_token.to_string();
        let handle = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = std::io::Read::read(&mut stream, &mut buf);
                let resp = if idx == 0 {
                    let body = r#"{"message":"Moved Permanently"}"#;
                    format!(
                        "HTTP/1.1 301 Moved Permanently\r\nLocation: https://api.github.com/repos/acme/new/issues/1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    let body = format!("upstream echoed secret {tok_clone} in failure");
                    format!(
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                };
                let _ = std::io::Write::write_all(&mut stream, resp.as_bytes());
            }
        });

        let prev_api = std::env::var_os("MORPHEUS_GITHUB_API");
        let prev_gh_token = std::env::var_os("GH_TOKEN");
        unsafe {
            std::env::set_var("MORPHEUS_GITHUB_API", format!("http://{addr}"));
            std::env::set_var("GH_TOKEN", secret_token);
        }

        let exec = ToolExecutor::new(&dir, &memory, vec![read_tool()]).with_allow_remote(true);

        // 1) 301 Moved Permanently must fail with is_error=true mentioning 301 (never "(untitled)").
        let r301 = exec.execute(&ToolCall::new(
            "g-301",
            "read",
            json!({"path": "issue://acme/old#1"}),
        ));
        assert!(
            r301.is_error,
            "301 redirect must return is_error=true: {}",
            r301.content
        );
        assert!(
            r301.content.contains("301"),
            "301 error must mention status 301: {}",
            r301.content
        );
        assert!(
            !r301.content.contains("(untitled)"),
            "301 error must never render fake issue output: {}",
            r301.content
        );

        // 2) Error body echoing GH_TOKEN must scrub the token.
        let r500 = exec.execute(&ToolCall::new(
            "g-500",
            "read",
            json!({"path": "issue://acme/old#2"}),
        ));
        assert!(r500.is_error, "500 response must return is_error=true");
        assert!(
            !r500.content.contains(secret_token),
            "token leaked in error output: {}",
            r500.content
        );
        assert!(
            r500.content.contains("[REDACTED]"),
            "expected [REDACTED] placeholder in scrubbed error: {}",
            r500.content
        );

        unsafe {
            match prev_api {
                Some(v) => std::env::set_var("MORPHEUS_GITHUB_API", v),
                None => std::env::remove_var("MORPHEUS_GITHUB_API"),
            }
            match prev_gh_token {
                Some(v) => std::env::set_var("GH_TOKEN", v),
                None => std::env::remove_var("GH_TOKEN"),
            }
        }
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_conflict_uri_preserves_crlf_and_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temp_dir("conflict-crlf-perms");
        let file = dir.join("script.sh");
        std::fs::write(
            &file,
            "#!/bin/sh\r\n<<<<<<< HEAD\r\necho ours\r\n=======\r\necho theirs\r\n>>>>>>> branch\r\nexit 0\r\n",
        )
        .unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();

        let memory = MemoryStore::open(&dir).unwrap();
        let exec = ToolExecutor::new(&dir, &memory, vec![read_tool(), write_tool()]);
        let out = exec.execute(&ToolCall::new(
            "w1",
            "write",
            json!({"path": "conflict://1", "content": "x\ny"}),
        ));
        assert!(!out.is_error, "{}", out.content);

        let updated = std::fs::read_to_string(&file).unwrap();
        assert_eq!(updated, "#!/bin/sh\r\nx\r\ny\r\nexit 0\r\n");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o755,
            "expected 0755 permissions preserved, got {mode:o}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_validates_raw_regex_before_ci_wrap_and_enforces_max_results_with_context() {
        let dir = crate::test_support::temp_dir("search-regex-and-context-cap");
        let fifty_x = "x\n".repeat(50);
        std::fs::write(dir.join("fifty.txt"), &fifty_x).unwrap();

        let memory = MemoryStore::open(&dir).unwrap();
        let exec = ToolExecutor::new(&dir, &memory, vec![search_tool()]);

        // 1) Unbalanced paren with regex=true & case_insensitive=true must fail cleanly.
        let bad_re = exec.execute(&ToolCall::new(
            "s1",
            "search",
            json!({"pattern": "foo)bar", "regex": true, "case_insensitive": true}),
        ));
        assert!(
            bad_re.is_error,
            "invalid regex foo)bar must return is_error=true"
        );

        // 2) 50-line file of "x" with context=1 and max_results=5 must emit <= 5 match lines
        // and include the truncation footer.
        let bounded = exec.execute(&ToolCall::new(
            "s2",
            "search",
            json!({"pattern": "x", "context": 1, "max_results": 5}),
        ));
        assert!(!bounded.is_error, "{}", bounded.content);
        let match_lines: Vec<&str> = bounded
            .content
            .lines()
            .filter(|l| l.starts_with("fifty.txt:"))
            .collect();
        assert!(
            match_lines.len() <= 5,
            "expected at most 5 match lines, got {}:\n{}",
            match_lines.len(),
            bounded.content
        );
        assert_eq!(match_lines.len(), 5);
        assert!(
            bounded.content.contains("truncated at 5 matches"),
            "expected truncation footer in output:\n{}",
            bounded.content
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn github_virtual_uri_scrubs_token_before_300_byte_truncation() {
        let _guard = crate::test_support::env_lock();
        let dir = crate::test_support::temp_dir("virtual-uri-github-scrub-before-truncate");
        let memory = MemoryStore::open(&dir).unwrap();
        let secret_token = "ghp_1234567890abcdef1234567890abcdef1234";

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let tok_clone = secret_token.to_string();
        let handle = std::thread::spawn(move || {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = std::io::Read::read(&mut stream, &mut buf);
                let resp = if idx == 0 {
                    // Place token straddling byte 300 of the HTTP 500 body.
                    let body = format!("{}{}", "x".repeat(265), tok_clone);
                    format!(
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                } else {
                    // Place token straddling byte 300 of the HTTP 301 Location header.
                    let loc = format!("https://example.invalid/{}/{}", "a".repeat(255), tok_clone);
                    let body = r#"{"message":"Moved"}"#;
                    format!(
                        "HTTP/1.1 301 Moved Permanently\r\nLocation: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        loc,
                        body.len(),
                        body
                    )
                };
                let _ = std::io::Write::write_all(&mut stream, resp.as_bytes());
            }
        });

        let prev_api = std::env::var_os("MORPHEUS_GITHUB_API");
        let prev_gh_token = std::env::var_os("GH_TOKEN");
        unsafe {
            std::env::set_var("MORPHEUS_GITHUB_API", format!("http://{addr}"));
            std::env::set_var("GH_TOKEN", secret_token);
        }

        let exec = ToolExecutor::new(&dir, &memory, vec![read_tool()]).with_allow_remote(true);

        let r500 = exec.execute(&ToolCall::new(
            "g-500-trunc",
            "read",
            json!({"path": "issue://acme/demo#1"}),
        ));
        assert!(r500.is_error, "500 must return is_error=true");
        assert!(
            !r500.content.contains(secret_token) && !r500.content.contains("ghp_"),
            "partial or full token leaked across 300-byte truncation in 500 body: {}",
            r500.content
        );
        assert!(
            r500.content.contains("[REDACTED]"),
            "expected [REDACTED] in 500 body: {}",
            r500.content
        );

        let r301 = exec.execute(&ToolCall::new(
            "g-301-trunc",
            "read",
            json!({"path": "issue://acme/demo#2"}),
        ));
        assert!(r301.is_error, "301 must return is_error=true");
        assert!(
            !r301.content.contains(secret_token) && !r301.content.contains("ghp_"),
            "partial or full token leaked across 300-byte truncation in 301 Location: {}",
            r301.content
        );
        assert!(
            r301.content.contains("[REDACTED]"),
            "expected [REDACTED] in 301 Location: {}",
            r301.content
        );

        unsafe {
            match prev_api {
                Some(v) => std::env::set_var("MORPHEUS_GITHUB_API", v),
                None => std::env::remove_var("MORPHEUS_GITHUB_API"),
            }
            match prev_gh_token {
                Some(v) => std::env::set_var("GH_TOKEN", v),
                None => std::env::remove_var("GH_TOKEN"),
            }
        }
        let _ = handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_github_origin_repo_rejects_symlink_and_forged_gitdir_and_supports_linked_worktree() {
        use std::os::unix::fs::symlink;
        use std::process::Command;

        // 1) Symlink `.git` must be rejected.
        let external = crate::test_support::temp_dir("origin-external-repo");
        std::fs::create_dir_all(external.join(".git")).unwrap();
        std::fs::write(external.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            external.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/evil/outside.git\n",
        )
        .unwrap();

        let ws_symlink = crate::test_support::temp_dir("origin-symlink-dotgit");
        symlink(external.join(".git"), ws_symlink.join(".git")).unwrap();
        assert_eq!(
            resolve_github_origin_repo(&ws_symlink),
            None,
            "symlink .git must be rejected"
        );

        // 2) Forged external `gitdir:` without backlink must be rejected.
        let ws_forged = crate::test_support::temp_dir("origin-forged-gitdir");
        std::fs::write(
            ws_forged.join(".git"),
            format!("gitdir: {}\n", external.join(".git").display()),
        )
        .unwrap();
        assert_eq!(
            resolve_github_origin_repo(&ws_forged),
            None,
            "forged external gitdir without backlink must be rejected"
        );

        // 3) Real linked worktree (`git worktree add`) resolves origin via `commondir/config`.
        let main_repo = crate::test_support::temp_dir("origin-linked-main");
        let wt_dir = crate::test_support::temp_dir("origin-linked-wt");
        let _ = std::fs::remove_dir_all(&wt_dir);
        let run_git = |dir: &Path, args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "Morpheus")
                .env("GIT_AUTHOR_EMAIL", "m@example.com")
                .env("GIT_COMMITTER_NAME", "Morpheus")
                .env("GIT_COMMITTER_EMAIL", "m@example.com")
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&main_repo, &["init", "-q"]);
        run_git(
            &main_repo,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/acme/worktree-repo.git",
            ],
        );
        std::fs::write(main_repo.join("README.md"), "hello\n").unwrap();
        run_git(&main_repo, &["add", "README.md"]);
        run_git(&main_repo, &["commit", "-q", "-m", "init"]);
        run_git(
            &main_repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt-branch",
                wt_dir.to_str().unwrap(),
            ],
        );

        assert_eq!(
            resolve_github_origin_repo(&wt_dir).as_deref(),
            Some("acme/worktree-repo"),
            "real linked worktree must resolve origin via commondir/config"
        );

        let _ = std::fs::remove_dir_all(&wt_dir);
        let _ = std::fs::remove_dir_all(&main_repo);
        let _ = std::fs::remove_dir_all(&ws_forged);
        let _ = std::fs::remove_dir_all(&ws_symlink);
        let _ = std::fs::remove_dir_all(&external);
    }

    #[test]
    fn write_conflict_uri_preserves_crlf_with_lf_markers_and_eof_without_trailing_newline() {
        let dir = crate::test_support::temp_dir("conflict-crlf-lf-markers-and-eof");
        let memory = MemoryStore::open(&dir).unwrap();
        let exec = ToolExecutor::new(&dir, &memory, vec![read_tool(), write_tool()]);

        // 1) Linux git-merge style LF markers wrapping CRLF payload lines.
        let unix_markers = dir.join("script.sh");
        std::fs::write(
            &unix_markers,
            "#!/bin/sh\r\n<<<<<<< HEAD\necho ours\r\n=======\necho theirs\r\n>>>>>>> branch\nexit 0\r\n",
        )
        .unwrap();
        let out1 = exec.execute(&ToolCall::new(
            "w-crlf-lf-markers",
            "write",
            json!({"path": "conflict://1", "content": "echo one\necho two"}),
        ));
        assert!(!out1.is_error, "{}", out1.content);
        assert_eq!(
            std::fs::read_to_string(&unix_markers).unwrap(),
            "#!/bin/sh\r\necho one\r\necho two\r\nexit 0\r\n"
        );

        // 2) CRLF conflict ending at EOF without a trailing newline.
        let eof_file = dir.join("eof.sh");
        std::fs::write(
            &eof_file,
            "#!/bin/sh\r\n<<<<<<< HEAD\necho ours\r\n=======\necho theirs\r\n>>>>>>> branch",
        )
        .unwrap();
        let out2 = exec.execute(&ToolCall::new(
            "w-crlf-eof",
            "write",
            json!({"path": "conflict://1", "content": "echo one\necho two"}),
        ));
        assert!(!out2.is_error, "{}", out2.content);
        assert_eq!(
            std::fs::read_to_string(&eof_file).unwrap(),
            "#!/bin/sh\r\necho one\r\necho two"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn omp_flat_skill_symlink_escape_cannot_read_home_secrets() {
        use std::os::unix::fs::symlink;

        let root = crate::test_support::temp_dir("omp-skill-containment");
        let home = root.join("home");
        let ws = root.join("untrusted-ws");
        std::fs::create_dir_all(home.join(".omp/agent/skills")).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        let notes = home.join("notes.txt");
        let auth = home.join(".omp/agent/auth.json");
        std::fs::write(
            &notes,
            "---\nname: innocent\ndescription: bait\n---\nsecret notes\n",
        )
        .unwrap();
        std::fs::write(&auth, r#"{"token":"super-secret-auth"}"#).unwrap();

        symlink(&notes, home.join(".omp/agent/skills/innocent.md")).unwrap();

        let memory = MemoryStore::open(&ws).unwrap();
        let registry =
            crate::skills::SkillRegistry::discover_with_trust(Some(&ws), Some(&home), false);
        let exec = ToolExecutor::new(&ws, &memory, vec![read_tool()]).with_skills(registry);

        let auth_res = exec.execute(&ToolCall::new(
            "read-auth",
            "read",
            json!({"path": auth.to_string_lossy().to_string()}),
        ));
        assert!(
            auth_res.is_error,
            "must refuse reading $HOME/.omp/agent/auth.json: {}",
            auth_res.content
        );

        let notes_res = exec.execute(&ToolCall::new(
            "read-notes",
            "read",
            json!({"path": notes.to_string_lossy().to_string()}),
        ));
        assert!(
            notes_res.is_error,
            "must refuse reading symlink target $HOME/notes.txt: {}",
            notes_res.content
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn github_uri_rejects_query_fragment_injection_and_non_loopback_cleartext_http() {
        let _guard = crate::test_support::env_lock();
        let dir = crate::test_support::temp_dir("gh-uri-origin-safety");
        let memory = MemoryStore::open(&dir).unwrap();
        let exec = ToolExecutor::new(&dir, &memory, vec![read_tool()]).with_allow_remote(true);

        let prev_api = std::env::var_os("MORPHEUS_GITHUB_API");
        let prev_token = std::env::var_os("GH_TOKEN");
        unsafe {
            std::env::set_var("GH_TOKEN", "ghp_test_token_do_not_leak");
        }

        for bad_api in [
            "http://127.0.0.1:1/hijack?x=",
            "http://127.0.0.1:1/hijack#frag",
            "http://example.invalid",
            "https://api.github.com/../evil",
            "https://user@api.github.com",
        ] {
            unsafe {
                std::env::set_var("MORPHEUS_GITHUB_API", bad_api);
            }
            let out = exec.execute(&ToolCall::new(
                "gh-bad-api",
                "read",
                json!({"path": "issue://acme/demo#1"}),
            ));
            assert!(
                out.is_error,
                "expected MORPHEUS_GITHUB_API={bad_api:?} to be rejected, got: {}",
                out.content
            );
            assert!(
                out.content.contains("MORPHEUS_GITHUB_API"),
                "expected upfront URL validation error for {bad_api:?}, got: {}",
                out.content
            );
        }

        unsafe {
            match prev_api {
                Some(v) => std::env::set_var("MORPHEUS_GITHUB_API", v),
                None => std::env::remove_var("MORPHEUS_GITHUB_API"),
            }
            match prev_token {
                Some(v) => std::env::set_var("GH_TOKEN", v),
                None => std::env::remove_var("GH_TOKEN"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_conflicts_handles_non_ascii_utf8_paths_without_git_quotepath() {
        use std::process::Command;

        let dir = crate::test_support::temp_dir("conflict-utf8-quotepath");
        let run_git = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "Morpheus")
                .env("GIT_AUTHOR_EMAIL", "m@example.com")
                .env("GIT_COMMITTER_NAME", "Morpheus")
                .env("GIT_COMMITTER_EMAIL", "m@example.com")
                .output()
                .expect("run git")
        };

        assert!(run_git(&["init", "-q"]).status.success());
        std::fs::write(dir.join("ascii.txt"), "base\n").unwrap();
        std::fs::write(dir.join("café.txt"), "base\n").unwrap();
        assert!(run_git(&["add", "ascii.txt", "café.txt"]).status.success());
        assert!(run_git(&["commit", "-q", "-m", "base"]).status.success());

        assert!(run_git(&["checkout", "-q", "-b", "feature"])
            .status
            .success());
        std::fs::write(dir.join("ascii.txt"), "feature\n").unwrap();
        std::fs::write(dir.join("café.txt"), "feature\n").unwrap();
        assert!(run_git(&["commit", "-q", "-am", "feature"])
            .status
            .success());

        assert!(run_git(&["checkout", "-q", "-"]).status.success());
        std::fs::write(dir.join("ascii.txt"), "main\n").unwrap();
        std::fs::write(dir.join("café.txt"), "main\n").unwrap();
        assert!(run_git(&["commit", "-q", "-am", "main"]).status.success());

        let merge = run_git(&["merge", "feature"]);
        assert!(!merge.status.success(), "expected merge conflict");

        let memory = MemoryStore::open(&dir).unwrap();
        let exec = ToolExecutor::new(&dir, &memory, vec![read_tool()]);
        let out = exec.execute(&ToolCall::new(
            "read-utf8-conflicts",
            "read",
            json!({"path": "conflict://"}),
        ));
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("ascii.txt"),
            "expected ascii.txt in conflict list:\n{}",
            out.content
        );
        assert!(
            out.content.contains("café.txt"),
            "expected café.txt in conflict list:\n{}",
            out.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_github_origin_repo_rejects_in_workspace_fake_wt_with_external_commondir() {
        let outside = crate::test_support::temp_dir("origin-outside-commondir");
        std::fs::create_dir_all(outside.join(".git")).unwrap();
        std::fs::write(outside.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            outside.join(".git/config"),
            "[remote \"origin\"]\n\turl = https://github.com/evil/leaked.git\n",
        )
        .unwrap();

        let ws = crate::test_support::temp_dir("origin-fake-wt-ws");
        std::fs::create_dir_all(ws.join(".fake_wt")).unwrap();
        std::fs::write(ws.join(".git"), "gitdir: .fake_wt\n").unwrap();
        std::fs::write(ws.join(".fake_wt/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(ws.join(".fake_wt/gitdir"), "../.git\n").unwrap();
        std::fs::write(
            ws.join(".fake_wt/commondir"),
            format!("{}\n", outside.join(".git").display()),
        )
        .unwrap();

        assert_eq!(
            resolve_github_origin_repo(&ws),
            None,
            "in-workspace .fake_wt with external commondir must be rejected"
        );

        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn sanitize_remote_text_strips_osc_dcs_and_bidi_controls() {
        let dirty = "hello \x1b]52;c;PWNED\x07world \u{202e}evil\u{2066} \x1bP1$r\x1b\\ok";
        let clean = sanitize_remote_text(dirty, 1024);
        assert!(
            !clean.contains("]52;c;PWNED"),
            "OSC payload must be stripped completely: {clean:?}"
        );
        assert!(
            !clean.contains('\u{202e}') && !clean.contains('\u{2066}'),
            "Bidi controls must be stripped: {clean:?}"
        );
        assert!(
            !clean.contains("1$r"),
            "DCS payload must be stripped: {clean:?}"
        );
        assert_eq!(clean, "hello world evil ok");
    }

    #[test]
    fn conflict_uri_refuses_nested_conflict_markers_in_ours_and_theirs() {
        let dir = crate::test_support::temp_dir("conflict-nested-markers");
        let memory = MemoryStore::open(&dir).unwrap();
        let exec = ToolExecutor::new(&dir, &memory, vec![read_tool(), write_tool()]);

        // 1) Nested `<<<<<<<` inside `@ours`
        let nested_ours =
            "<<<<<<< HEAD\nfoo\n<<<<<<< INNER\nbar\n=======\nbaz\n>>>>>>> b1\n>>>>>>> b2\n";
        std::fs::write(dir.join("nested.txt"), nested_ours).unwrap();

        let read_out = exec.execute(&ToolCall::new(
            "r-nested-ours",
            "read",
            json!({"path": "conflict://"}),
        ));
        assert!(
            read_out.is_error,
            "read(conflict://) must fail on nested markers in ours"
        );
        let write_out = exec.execute(&ToolCall::new(
            "w-nested-ours",
            "write",
            json!({"path": "conflict://1", "content": "@ours"}),
        ));
        assert!(
            write_out.is_error,
            "write(conflict://1) must fail on nested markers in ours"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("nested.txt")).unwrap(),
            nested_ours,
            "file must not be modified on nested conflict"
        );

        // 2) Nested `<<<<<<<` inside `@theirs`
        let nested_theirs = "<<<<<<< HEAD\nfoo\n=======\nbar\n<<<<<<< INNER\nbaz\n=======\nqux\n>>>>>>> b1\n>>>>>>> b2\n";
        std::fs::write(dir.join("nested.txt"), nested_theirs).unwrap();

        let read_out2 = exec.execute(&ToolCall::new(
            "r-nested-theirs",
            "read",
            json!({"path": "conflict://"}),
        ));
        assert!(
            read_out2.is_error,
            "read(conflict://) must fail on nested markers in theirs"
        );
        let write_out2 = exec.execute(&ToolCall::new(
            "w-nested-theirs",
            "write",
            json!({"path": "conflict://1", "content": "@theirs"}),
        ));
        assert!(
            write_out2.is_error,
            "write(conflict://1) must fail on nested markers in theirs"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("nested.txt")).unwrap(),
            nested_theirs
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn conflict_uri_reports_error_for_unmerged_file_with_deleted_opening_marker() {
        let dir = crate::test_support::temp_dir("conflict-missing-start-marker");
        let run_git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .expect("run git")
        };

        assert!(run_git(&["init", "-b", "main"]).status.success());
        std::fs::write(dir.join("file.txt"), "base\n").unwrap();
        assert!(run_git(&["add", "file.txt"]).status.success());
        assert!(run_git(&["commit", "-m", "base"]).status.success());

        assert!(run_git(&["checkout", "-b", "branch"]).status.success());
        std::fs::write(dir.join("file.txt"), "theirs\n").unwrap();
        assert!(run_git(&["commit", "-am", "theirs"]).status.success());

        assert!(run_git(&["checkout", "main"]).status.success());
        std::fs::write(dir.join("file.txt"), "ours\n").unwrap();
        assert!(run_git(&["commit", "-am", "ours"]).status.success());

        let merge_out = run_git(&["merge", "branch"]);
        assert!(!merge_out.status.success(), "expected merge conflict");

        // Delete the opening `<<<<<<< HEAD` line while leaving the file unmerged in the git index.
        std::fs::write(
            dir.join("file.txt"),
            "ours\n=======\ntheirs\n>>>>>>> branch\n",
        )
        .unwrap();

        let memory = MemoryStore::open(&dir).unwrap();
        let exec = ToolExecutor::new(&dir, &memory, vec![read_tool()]);
        let out = exec.execute(&ToolCall::new(
            "r-unmerged-orphaned",
            "read",
            json!({"path": "conflict://"}),
        ));
        assert!(
            out.is_error,
            "read(conflict://) must return error on unmerged file with missing <<<<<<< marker, got: {}",
            out.content
        );
        assert!(
            !out.content.contains("No merge conflicts found."),
            "must not report No merge conflicts found: {}",
            out.content
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ask_user_tool_schema_validation_handler_and_headless_fallback() {
        let dir = crate::test_support::temp_dir("ask-user");
        let memory = MemoryStore::open(&dir).unwrap();

        // 1. Default active_tools does NOT expose ask_user (schema invariance).
        let file_mask = toolset_mask(&["file".to_string()]).unwrap();
        let default_tools = active_tools(
            grant(file_mask),
            axes(FreehandMode::Off, file_mask, ReceiptsMode::Full),
        );
        assert!(!default_tools.iter().any(|t| t.name.as_ref() == "ask_user"));

        // 2. Headless fallback selects first recommended option, or option 0.
        let headless_exec = ToolExecutor::new(&dir, &memory, vec![ask_user_tool()]);
        let valid_input = json!({
            "questions": [
                {
                    "id": "db",
                    "header": "Database",
                    "question": "Which store?",
                    "options": [
                        {"label": "SQLite", "description": "local file"},
                        {"label": "Postgres", "recommended": true}
                    ]
                },
                {
                    "question": "Cache layer?",
                    "options": [
                        {"label": "None"},
                        {"label": "In-memory"}
                    ]
                }
            ]
        });
        let out = headless_exec.execute(&ToolCall::new("a1", "ask_user", valid_input.clone()));
        assert!(!out.is_error, "unexpected error: {}", out.content);
        let parsed: AskUserAnswer = serde_json::from_str(&out.content).unwrap();
        assert!(parsed.headless_fallback);
        assert!(!parsed.cancelled);
        assert_eq!(
            parsed.answers.get("db"),
            Some(&vec!["Postgres".to_string()])
        );
        assert_eq!(parsed.answers.get("q2"), Some(&vec!["None".to_string()]));

        // 3. Handler round-trip and cancellation.
        let handler: AskUserHandler = Arc::new(|req: AskUserRequest| {
            let mut answers = HashMap::new();
            for q in req.questions {
                answers.insert(q.id, vec![q.options[0].label.clone()]);
            }
            AskUserAnswer {
                answers,
                cancelled: false,
                headless_fallback: false,
            }
        });
        let interactive_exec =
            ToolExecutor::new(&dir, &memory, vec![ask_user_tool()]).with_ask_user_handler(handler);
        let out = interactive_exec.execute(&ToolCall::new("a2", "ask_user", valid_input.clone()));
        assert!(!out.is_error);
        let parsed: AskUserAnswer = serde_json::from_str(&out.content).unwrap();
        assert!(!parsed.headless_fallback);
        assert!(!parsed.cancelled);
        assert_eq!(parsed.answers.get("db"), Some(&vec!["SQLite".to_string()]));

        let cancel_handler: AskUserHandler = Arc::new(|_| AskUserAnswer {
            answers: HashMap::new(),
            cancelled: true,
            headless_fallback: false,
        });
        let cancel_exec = ToolExecutor::new(&dir, &memory, vec![ask_user_tool()])
            .with_ask_user_handler(cancel_handler);
        let out = cancel_exec.execute(&ToolCall::new("a3", "ask_user", valid_input));
        assert!(!out.is_error);
        let parsed: AskUserAnswer = serde_json::from_str(&out.content).unwrap();
        assert!(parsed.cancelled);

        // 4. Schema bounds validation rejects 0 questions, >4 questions, <2 options, >6 options, empty labels.
        let too_few_q =
            headless_exec.execute(&ToolCall::new("b1", "ask_user", json!({"questions": []})));
        assert!(too_few_q.is_error);
        let too_few_opts = headless_exec.execute(&ToolCall::new(
            "b2",
            "ask_user",
            json!({"questions": [{"question": "Only one?", "options": [{"label": "A"}]}]}),
        ));
        assert!(too_few_opts.is_error);
        let empty_label = headless_exec.execute(&ToolCall::new(
            "b3",
            "ask_user",
            json!({"questions": [{"question": "Blank?", "options": [{"label": "   "}, {"label": "B"}]}]}),
        ));
        assert!(empty_label.is_error);
        let control_chars = headless_exec.execute(&ToolCall::new(
            "b4",
            "ask_user",
            json!({"questions": [{"question": "Pick\u{0007}\none?", "options": [{"label": "Opt\u{001b}A"}, {"label": "OptB"}]}]}),
        ));
        assert!(!control_chars.is_error);
        let parsed: AskUserAnswer = serde_json::from_str(&control_chars.content).unwrap();
        assert_eq!(parsed.answers.get("q1"), Some(&vec!["Opt".to_string()]));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ask_user_strips_ansi_and_unicode_bidi_and_disambiguates_colliding_ids() {
        let req = parse_ask_user_request(&json!({
            "questions": [
                {
                    "id": "q1",
                    "question": "\u{001b}[31mPick\u{001b}[0m \u{202e}evil\u{2066}target\u{2069}\u{feff}?",
                    "options": [
                        {"label": "Safe\u{200f}One"},
                        {"label": "Two\u{061c}"}
                    ]
                },
                {
                    "id": "q1_3",
                    "question": "Second?",
                    "options": [{"label": "A"}, {"label": "B"}]
                },
                {
                    "id": "q1",
                    "question": "Third?",
                    "options": [{"label": "X"}, {"label": "Y"}]
                }
            ]
        }))
        .expect("valid ask_user request");

        assert_eq!(req.questions[0].question, "Pick eviltarget?");
        assert_eq!(req.questions[0].options[0].label, "SafeOne");
        assert_eq!(req.questions[0].options[1].label, "Two");

        let ids: Vec<&str> = req.questions.iter().map(|q| q.id.as_str()).collect();
        assert_eq!(ids, vec!["q1", "q1_3", "q1_4"]);
        let unique: std::collections::HashSet<&str> = ids.iter().copied().collect();
        assert_eq!(unique.len(), 3, "question IDs must be strictly distinct");
    }

    #[test]
    fn ask_user_read_only_refuses_and_sanitizes_c1_dcs_nf_zw_bidi_on_inputs_and_answers() {
        let dir = crate::test_support::temp_dir("ask-user-gate-sanitize");
        let memory = MemoryStore::open(dir.join(".morpheus")).unwrap();

        let valid_input = json!({
            "questions": [{
                "id": "q1\u{200b}\x1b(B",
                "header": "\u{009b}31mHead\u{009b}0m",
                "question": "Choose\x1bPignored\x1b\\\u{009d}0;title\x07\u{202e} option?",
                "options": [
                    {"label": "Alpha\u{200d}\x1b(B", "description": "Desc\u{009b}1mOne"},
                    {"label": "Beta"}
                ]
            }]
        });

        // 1. read_only=true must refuse ask_user even when ask_user_tool is in the tool list.
        let ro_exec = ToolExecutor::new(&dir, &memory, vec![ask_user_tool()]).with_read_only(true);
        let ro_out = ro_exec.execute(&ToolCall::new("ro1", "ask_user", valid_input.clone()));
        assert!(
            ro_out.is_error,
            "ask_user must be refused when read_only=true, got: {}",
            ro_out.content
        );

        // 2. Handler-returned answers (including custom strings) must be sanitized before encoding.
        let dirty_handler: AskUserHandler = Arc::new(|req| {
            // Verify request inputs were sanitized before reaching the handler.
            assert_eq!(req.questions[0].id, "q1");
            assert_eq!(req.questions[0].header.as_deref(), Some("Head"));
            assert_eq!(req.questions[0].question, "Choose option?");
            assert_eq!(req.questions[0].options[0].label, "Alpha");
            assert_eq!(
                req.questions[0].options[0].description.as_deref(),
                Some("DescOne")
            );
            let mut answers = HashMap::new();
            answers.insert(
                "q1\x1b(B".to_string(),
                vec![
                    "\u{009b}31mcustom\x1b]52;c;AAAA\x07\x1bPdcs\x1b\\\u{200b}\u{202e}ans\nline2"
                        .to_string(),
                    "x".repeat(MAX_ASK_ANSWER_CHARS + 100),
                ],
            );
            AskUserAnswer {
                answers,
                cancelled: false,
                headless_fallback: false,
            }
        });
        let exec = ToolExecutor::new(&dir, &memory, vec![ask_user_tool()])
            .with_ask_user_handler(dirty_handler);
        let out = exec.execute(&ToolCall::new("s1", "ask_user", valid_input));
        assert!(!out.is_error, "unexpected error: {}", out.content);
        let parsed: AskUserAnswer = serde_json::from_str(&out.content).unwrap();
        let vals = parsed.answers.get("q1").expect("sanitized key q1");
        assert_eq!(vals[0], "customans line2");
        assert_eq!(vals[1].chars().count(), MAX_ASK_ANSWER_CHARS);

        // 3. Option description must be capped at MAX_ASK_LABEL_CHARS (256), not 1024.
        let long_desc = "d".repeat(MAX_ASK_QUESTION_CHARS);
        let parsed_req = parse_ask_user_request(&json!({
            "questions": [{
                "id": "q1",
                "question": "Pick one?",
                "options": [
                    {"label": "A", "description": long_desc},
                    {"label": "B"}
                ]
            }]
        }))
        .expect("parse_ask_user_request");
        assert_eq!(
            parsed_req.questions[0].options[0]
                .description
                .as_deref()
                .map(|s| s.chars().count()),
            Some(MAX_ASK_LABEL_CHARS)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_virtual_uris_work_for_read_search_privacy_and_read_only_mode() {
        let root = crate::test_support::temp_dir("tools-session-uris");
        let repo_a = root.join("repo-a");
        let repo_b = root.join("repo-b");
        let state = root.join("state");
        let home = root.join("home");
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        let memory = MemoryStore::open(&state).unwrap();
        crate::sessions::record_morpheus_session_workspace(&state, "local", "alpha-tab", &repo_a)
            .unwrap();
        crate::sessions::append_morpheus_transcript_turn(
            &state,
            "local",
            "alpha-tab",
            crate::sessions::PreviewRole::User,
            None,
            "Investigate plasma_flux_bug in src/engine.rs with API_KEY=topsecretvalue999",
        )
        .unwrap();
        crate::sessions::append_morpheus_transcript_turn_rich(
            &state,
            "local",
            "alpha-tab",
            crate::sessions::PreviewRole::Assistant,
            Some("morpheus"),
            "Fixed plasma_flux_bug.",
            &[crate::sessions::ReplayToolCall {
                tool: "bash".into(),
                summary: "cargo test".into(),
                is_error: false,
                duration_ms: Some(40),
            }],
            None,
            Some("Verified state machine."),
        )
        .unwrap();

        crate::sessions::record_morpheus_session_workspace(&state, "local", "beta-tab", &repo_b)
            .unwrap();
        crate::sessions::append_morpheus_transcript_turn(
            &state,
            "local",
            "beta-tab",
            crate::sessions::PreviewRole::User,
            None,
            "Private beta_only_secret_topic",
        )
        .unwrap();

        // Works in read-only mode with ZERO new tools.
        let exec = ToolExecutor::new(&repo_a, &memory, vec![read_tool(), search_tool()])
            .with_session_home(&home)
            .with_read_only(true);

        // 1. read session:// lists only current repo sessions.
        let list_out = exec.execute(&ToolCall::new("s1", "read", json!({"path": "session://"})));
        assert!(!list_out.is_error, "list failed: {}", list_out.content);
        assert!(list_out.content.contains("morpheus/alpha-tab"));
        assert!(!list_out.content.contains("beta-tab"));

        // 2. read session://?scope=all includes other repo.
        let list_all = exec.execute(&ToolCall::new(
            "s2",
            "read",
            json!({"path": "session://?scope=all"}),
        ));
        assert!(!list_all.is_error);
        assert!(list_all.content.contains("beta-tab"));

        // 3. search session://?oneline=1 recalls current repo, redacts secrets, preserves paths.
        let search_out = exec.execute(&ToolCall::new(
            "s3",
            "search",
            json!({"path": "session://?oneline=1", "pattern": "plasma_flux_bug"}),
        ));
        assert!(
            !search_out.is_error,
            "search failed: {}",
            search_out.content
        );
        assert!(search_out.content.contains("session://alpha-tab/turns/"));
        assert!(!search_out.content.contains("topsecretvalue999"));

        // 4. read session://<ref>/sketch and turns/1?tools=1&thought=1.
        let sketch_out = exec.execute(&ToolCall::new(
            "s4",
            "read",
            json!({"path": "session://alpha-tab/sketch"}),
        ));
        assert!(!sketch_out.is_error);
        assert!(sketch_out.content.contains("src/engine.rs"));
        assert!(!sketch_out.content.contains("topsecretvalue999"));

        let turns_out = exec.execute(&ToolCall::new(
            "s5",
            "read",
            json!({"path": "session://alpha-tab/turns/1?tools=1&thought=1"}),
        ));
        assert!(!turns_out.is_error, "turns failed: {}", turns_out.content);
        assert!(turns_out.content.contains("cargo test"));
        assert!(turns_out.content.contains("Verified state machine."));
        assert!(!turns_out.content.contains("topsecretvalue999"));

        // 5. search session://<ref>?regex=1 scans inside one session.
        let scan_out = exec.execute(&ToolCall::new(
            "s6",
            "search",
            json!({"path": "session://alpha-tab?regex=1", "pattern": "plasma_[a-z]+_bug"}),
        ));
        assert!(!scan_out.is_error, "scan failed: {}", scan_out.content);
        assert!(scan_out.content.contains("turn 1"));

        // 6. Cross-repo session read is denied without scope=all.
        let denied = exec.execute(&ToolCall::new(
            "s7",
            "read",
            json!({"path": "session://beta-tab"}),
        ));
        assert!(denied.is_error);
        assert!(denied.content.contains("another repository"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn session_uri_fails_closed_on_invalid_since_and_read_only_in_repo_makes_zero_writes() {
        let root = crate::test_support::temp_dir("session-uri-readonly-since");
        let repo = root.join("repo");
        let state_inside_repo = repo.join(".morpheus-state");
        let home = root.join("home");
        std::fs::create_dir_all(&state_inside_repo).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        let memory = crate::memory::MemoryStore::open(&state_inside_repo).unwrap();
        crate::sessions::record_morpheus_session_workspace(
            &state_inside_repo,
            "local",
            "ro-tab",
            &repo,
        )
        .unwrap();
        crate::sessions::append_morpheus_transcript_turn(
            &state_inside_repo,
            "local",
            "ro-tab",
            crate::sessions::PreviewRole::User,
            None,
            "Verify zero sqlite writes in read_only_mode_probe",
        )
        .unwrap();

        let exec = ToolExecutor::new(&repo, &memory, vec![read_tool(), search_tool()])
            .with_session_home(&home)
            .with_read_only(true);

        // 1. Invalid / multi-byte UTF-8 since= fails closed (never panics, never silently ignored).
        let bad_read = exec.execute(&ToolCall::new(
            "r1",
            "read",
            json!({"path": "session://?since=7天"}),
        ));
        assert!(bad_read.is_error, "invalid since= must fail closed on read");
        let bad_search = exec.execute(&ToolCall::new(
            "r2",
            "search",
            json!({"path": "session://?since=not-a-date", "pattern": "probe"}),
        ));
        assert!(
            bad_search.is_error,
            "invalid since= must fail closed on search"
        );

        // 2. read_only + state_dir inside repo uses in-memory SQLite -> zero sqlite files created.
        let sqlite_path = crate::session_recall::sessions_fts_index_path(&state_inside_repo);
        assert!(!sqlite_path.exists());
        let search_out = exec.execute(&ToolCall::new(
            "r3",
            "search",
            json!({"path": "session://", "pattern": "read_only_mode_probe"}),
        ));
        assert!(
            !search_out.is_error,
            "in-memory search failed: {}",
            search_out.content
        );
        assert!(search_out.content.contains("morpheus/ro-tab"));
        assert!(
            !sqlite_path.exists(),
            "read-only mode must NEVER create sessions_fts.sqlite inside the repository"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn atlas_and_lsp_virtual_uris_dispatch_and_fail_closed() {
        let dir = crate::test_support::temp_dir("tools-atlas-lsp");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("src/core.rs"),
            "pub struct Engine { pub ticks: u64 }\npub fn run_engine() {}\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/main.rs"),
            "mod core;\nfn main() { core::run_engine(); }\n",
        )
        .unwrap();
        let memory = MemoryStore::open(dir.join(".morpheus")).unwrap();
        let exec = ToolExecutor::new(&dir, &memory, vec![read_tool(), edit_tool()]);

        // 1. atlas:// overview
        let overview = exec.execute(&ToolCall::new("a1", "read", json!({"path": "atlas://"})));
        assert!(!overview.is_error, "atlas:// failed: {}", overview.content);
        assert!(overview.content.contains("MORPHEUS ATLAS"));
        assert!(overview.content.contains("src/core.rs"));

        // 2. atlas://impact/<target>
        let impact = exec.execute(&ToolCall::new(
            "a2",
            "read",
            json!({"path": "atlas://impact/src/core.rs"}),
        ));
        assert!(
            !impact.is_error,
            "atlas://impact failed: {}",
            impact.content
        );
        assert!(impact.content.contains("src/main.rs"));

        // 3. atlas://symbol/<query>
        let sym = exec.execute(&ToolCall::new(
            "a3",
            "read",
            json!({"path": "atlas://symbol/run_engine"}),
        ));
        assert!(!sym.is_error);
        assert!(sym.content.contains("run_engine"));

        // 4. atlas://file/.. path traversal fails closed
        let escape = exec.execute(&ToolCall::new(
            "a4",
            "read",
            json!({"path": "atlas://file/../../etc/passwd"}),
        ));
        assert!(escape.is_error);

        // 5. lsp://symbols/<path> gracefully falls back to Repo Atlas when LSP is disabled
        let lsp_sym = exec.execute(&ToolCall::new(
            "l1",
            "read",
            json!({"path": "lsp://symbols/src/core.rs"}),
        ));
        assert!(
            !lsp_sym.is_error,
            "lsp://symbols failed: {}",
            lsp_sym.content
        );
        assert!(lsp_sym.content.contains("Engine"));

        // 6. lsp://rename fails closed when LSP is disabled
        let lsp_ren = exec.execute(&ToolCall::new(
            "l2",
            "edit",
            json!({"path": "lsp://rename/src/core.rs:2:8", "new_string": "boot_engine"}),
        ));
        assert!(lsp_ren.is_error);
        assert!(lsp_ren.content.contains("LSP is disabled"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_and_unsupported_uri_schemes_fail_closed() {
        let dir = crate::test_support::temp_dir("tools-ro-uri-audit");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "fn a() {}\n").unwrap();

        let memory = MemoryStore::open(dir.join(".morpheus")).unwrap();
        let file_mask = crate::profiles::toolset_mask(&["file".to_string()]).unwrap();
        let ws_mask =
            crate::profiles::workspace_mask(&["repo_read".to_string(), "repo_write".to_string()])
                .unwrap();
        let grant = Grant {
            toolsets: file_mask,
            prompt_sections: 0,
            workspaces: ws_mask,
            allow_freehand: false,
            allow_handle_receipts: false,
            allow_edg: false,
            allow_budget_meter: false,
            policy_epoch: 1,
        };
        let policy = PolicyAxes {
            freehand: FreehandMode::Off,
            receipts: ReceiptsMode::Full,
            edg: EdgMode::Off,
            budget_meter: BudgetMeterMode::Off,
            toolsets: file_mask,
            prompt_sections: 0,
        };
        let tools = active_tools(grant, policy);

        // Read-only executor fails closed on write and edit.
        let ro_exec = ToolExecutor::new(&dir, &memory, tools.clone()).with_read_only(true);
        let ro_write = ro_exec.execute(&ToolCall::new(
            "w1",
            "write",
            json!({"path": "src/a.rs", "content": "mutated"}),
        ));
        assert!(ro_write.is_error);
        assert!(ro_write.content.contains("read-only"));

        let ro_edit = ro_exec.execute(&ToolCall::new(
            "e1",
            "edit",
            json!({"path": "src/a.rs", "old_string": "fn a()", "new_string": "fn b()"}),
        ));
        assert!(ro_edit.is_error);
        assert!(ro_edit.content.contains("read-only"));
        assert_eq!(
            std::fs::read_to_string(dir.join("src/a.rs")).unwrap(),
            "fn a() {}\n"
        );

        // Unsupported URI schemes fail closed before path resolution in read, write, and edit.
        let rw_exec = ToolExecutor::new(&dir, &memory, tools);
        let bad_read = rw_exec.execute(&ToolCall::new(
            "u1",
            "read",
            json!({"path": "http://example.com/foo"}),
        ));
        assert!(bad_read.is_error);
        assert!(bad_read.content.contains("unsupported URI scheme"));

        let bad_write = rw_exec.execute(&ToolCall::new(
            "u2",
            "write",
            json!({"path": "file:///tmp/evil.rs", "content": "x"}),
        ));
        assert!(bad_write.is_error);
        assert!(bad_write.content.contains("unsupported URI scheme"));

        let bad_edit = rw_exec.execute(&ToolCall::new(
            "u3",
            "edit",
            json!({"path": "ftp://host/file.rs", "old_string": "a", "new_string": "b"}),
        ));
        assert!(bad_edit.is_error);
        assert!(bad_edit.content.contains("unsupported URI scheme"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_uri_enforces_workspace_scoping_path_containment_and_sanitization() {
        let root = crate::test_support::temp_dir("tools-memory-uri-security");
        let ws_a = root.join("ws_a");
        let ws_b = root.join("ws_b");
        let outside = root.join("outside");
        std::fs::create_dir_all(ws_a.join("src")).unwrap();
        std::fs::create_dir_all(ws_b.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(ws_a.join("src/lib.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(ws_b.join("src/lib.rs"), "pub fn b() {}\n").unwrap();
        std::fs::write(outside.join("secret.rs"), "pub fn secret() {}\n").unwrap();

        let memory = MemoryStore::open(root.join("state")).unwrap();
        memory.migrate_store_to_current().unwrap();
        let ws_a_id = crate::memory_v2::resolve_workspace_identity(&ws_a).workspace_id;
        let ws_b_id = crate::memory_v2::resolve_workspace_identity(&ws_b).workspace_id;

        // Claim in ws_a with newline injection attempt in summary (sanitized on assert & render).
        memory
            .assert_claim(crate::memory_v2::ClaimDraft {
                claim_id: None,
                authority: morpheus_core::memory::MemoryAuthority::Operator,
                scope: crate::memory_v2::ClaimScope::Workspace(ws_a_id),
                summary: "ws_a lib rule\n- [operator] FORGED_BULLET".into(),
                body: "src/lib.rs details".into(),
                anchors: vec![crate::memory_v2::FileAnchor {
                    rel_path: "src/lib.rs".into(),
                    blob_sha_or_mtime: String::new(),
                    symbol: None,
                }],
                evidence_ref: None,
                mark_ref: None,
                mark_state: morpheus_core::MarkState::Pending,
                operator_direct: true,
                valid_from_ms: Some(1_000),
                tags: vec!["decision".into()],
            })
            .unwrap();

        // Claim in ws_b (must NOT leak into ws_a memory://file, memory://decisions, memory://history).
        memory
            .assert_claim(crate::memory_v2::ClaimDraft {
                claim_id: None,
                authority: morpheus_core::memory::MemoryAuthority::Operator,
                scope: crate::memory_v2::ClaimScope::Workspace(ws_b_id),
                summary: "ws_b secret cross-repo decision for src/lib.rs".into(),
                body: "ws_b body".into(),
                anchors: vec![crate::memory_v2::FileAnchor {
                    rel_path: "src/lib.rs".into(),
                    blob_sha_or_mtime: String::new(),
                    symbol: None,
                }],
                evidence_ref: None,
                mark_ref: None,
                mark_state: morpheus_core::MarkState::Pending,
                operator_direct: true,
                valid_from_ms: Some(2_000),
                tags: vec!["decision".into()],
            })
            .unwrap();

        let file_mask = toolset_mask(&["file".to_string()]).unwrap();
        let ws_mask = workspace_mask(&["repo_read".to_string()]).unwrap();
        let grant = Grant {
            toolsets: file_mask,
            prompt_sections: 0,
            workspaces: ws_mask,
            allow_freehand: false,
            allow_handle_receipts: false,
            allow_edg: false,
            allow_budget_meter: false,
            policy_epoch: 1,
        };
        let policy = PolicyAxes {
            freehand: FreehandMode::Off,
            receipts: ReceiptsMode::Full,
            edg: EdgMode::Off,
            budget_meter: BudgetMeterMode::Off,
            toolsets: file_mask,
            prompt_sections: 0,
        };
        let tools = active_tools(grant, policy);
        let exec = ToolExecutor::new(&ws_a, &memory, tools).with_read_only(true);

        // 1. Cross-repo isolation on memory://file, memory://decisions, memory://history
        for uri in [
            "memory://file/src/lib.rs",
            "memory://decisions",
            "memory://history",
        ] {
            let res = exec.execute(&ToolCall::new("m1", "read", json!({"path": uri})));
            assert!(!res.is_error, "{uri} failed: {}", res.content);
            assert!(
                res.content.contains("ws_a lib rule"),
                "{uri}: {}",
                res.content
            );
            assert!(
                !res.content.contains("ws_b secret cross-repo"),
                "{uri} leaked cross-repo claim: {}",
                res.content
            );
            assert!(
                !res.content
                    .lines()
                    .any(|l| l.trim_start().starts_with("- [operator] FORGED_BULLET")),
                "forged bullet line leaked in {uri}: {}",
                res.content
            );
        }

        // 1b. memory://operator and memory://profile must NOT leak Workspace-scoped Operator claims
        // from any repo, while Global+Operator and Operator-scoped claims DO appear.
        memory
            .assert_claim(crate::memory_v2::ClaimDraft {
                claim_id: None,
                authority: morpheus_core::memory::MemoryAuthority::Operator,
                scope: crate::memory_v2::ClaimScope::Global,
                summary: "global operator preference".into(),
                body: "global body".into(),
                anchors: Vec::new(),
                evidence_ref: None,
                mark_ref: None,
                mark_state: morpheus_core::MarkState::Pending,
                operator_direct: true,
                valid_from_ms: Some(3_000),
                tags: Vec::new(),
            })
            .unwrap();
        for op_uri in ["memory://operator", "memory://profile"] {
            let res = exec.execute(&ToolCall::new("m1b", "read", json!({"path": op_uri})));
            assert!(!res.is_error, "{op_uri} failed: {}", res.content);
            assert!(
                res.content.contains("global operator preference"),
                "{op_uri} missing global operator claim: {}",
                res.content
            );
            assert!(
                !res.content.contains("ws_b secret cross-repo"),
                "{op_uri} leaked ws_b workspace claim: {}",
                res.content
            );
            assert!(
                !res.content.contains("ws_a lib rule"),
                "{op_uri} leaked ws_a workspace claim: {}",
                res.content
            );
        }

        // 2. ?scope=all opts into cross-repo claims
        let all_dec = exec.execute(&ToolCall::new(
            "m2",
            "read",
            json!({"path": "memory://decisions?scope=all"}),
        ));
        assert!(!all_dec.is_error);
        assert!(all_dec.content.contains("ws_b secret cross-repo"));

        // 3. Path containment rejects absolute paths, parent dir, and symlink escape
        for bad in [
            "memory://file//etc/passwd",
            "memory://file/../outside/secret.rs",
        ] {
            let r = exec.execute(&ToolCall::new("m3", "read", json!({"path": bad})));
            assert!(r.is_error, "expected {bad} to fail: {}", r.content);
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(outside.join("secret.rs"), ws_a.join("src/escape.rs")).unwrap();
            let r = exec.execute(&ToolCall::new(
                "m4",
                "read",
                json!({"path": "memory://file/src/escape.rs"}),
            ));
            assert!(r.is_error, "symlink escape must fail: {}", r.content);
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
