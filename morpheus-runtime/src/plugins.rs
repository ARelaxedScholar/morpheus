//! Zero-MCP plugin system.
//!
//! A plugin is an untrusted external executable (Rust, Python, Bash, Go, …)
//! that speaks one line of JSON on stdin and writes one line of JSON on
//! stdout. There is no daemon, no JSON-RPC framing, no MCP handshake and no
//! Node/JS runtime requirement.
//!
//! ```text
//! stdin:  {"tool":"bash","output":"hello"}
//! stdout: {"output":"HELLO"}
//! ```
//!
//! Plugins never own policy. They sit strictly underneath the verified
//! `morpheus_core` gates:
//!
//! * [`PluginKind::Tool`] plugins declare a `toolset` category. The verified
//!   [`Grant`] toolset mask and the Freehand A2 collapse still decide whether
//!   the tool is exposed ([`plugin_tool_active`]).
//! * [`PluginKind::Filter`] plugins are [`OutputFilter`]s at the tool-result
//!   boundary; a broken filter falls back to the original bytes.
//! * [`PluginKind::Verifier`] plugins produce a [`VerifierOutcome`] that is
//!   gated through `DefaultMarkPolicy::evaluate_mark`; they can never forge a
//!   Mark.
//! * [`PluginKind::Hook`] plugins are read-only ledger-row subscribers.
//!
//! Manifests are TOML files discovered from `<workspace>/.morpheus/plugins/`
//! and `~/.config/morpheus/plugins/`. The workspace wins on a name collision.
//! Missing directories and unparseable manifests are skipped, never fatal.

use crate::error::{Result, RuntimeError};
use crate::hash::sha256_file;
use crate::ledger::LedgerRow;
use crate::tools::{toolset_granted, OutputFilter};
use morpheus_core::{
    DefaultMarkPolicy, FreehandMode, Grant, MarkPolicy, MarkState, PolicyAxes, VerifierOutcome,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// A manifest without an explicit `timeout_ms` gets this deadline.
pub const DEFAULT_PLUGIN_TIMEOUT_MS: u64 = 10_000;
/// Hard cap on a plugin deadline, matching the `bash` tool's ceiling.
pub const MAX_PLUGIN_TIMEOUT_MS: u64 = 600_000;
/// Maximum directory depth for plugin manifest discovery (flat directory only).
pub const MAX_PLUGIN_DISCOVERY_DEPTH: usize = 1;
/// Maximum number of entries inspected per plugin manifest directory.
pub const MAX_PLUGIN_MANIFEST_FILES: usize = 128;
/// Maximum byte size of a single plugin manifest TOML file.
pub const MAX_PLUGIN_MANIFEST_BYTES: u64 = 128 * 1024;

/// What a plugin is allowed to extend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    /// A tool exposed only when its `toolset` category is granted.
    Tool,
    /// An [`OutputFilter`] applied at the tool-result boundary.
    Filter,
    /// A deterministic check that can produce a Mark through the core policy.
    Verifier,
    /// A read-only subscriber to sealed ledger rows.
    Hook,
}

/// One plugin declaration. The command and its arguments are untrusted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub name: String,
    pub kind: PluginKind,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub description: String,
    /// Required for [`PluginKind::Tool`]; names a category from
    /// `morpheus_runtime::profiles::TOOLSETS`.
    #[serde(default)]
    pub toolset: Option<String>,
    /// JSON Schema for the tool's arguments, when it is a tool plugin.
    #[serde(default)]
    pub parameters: Option<Value>,
    /// Optional list of `/profile` names where this plugin is active.
    /// Empty means active in every profile.
    #[serde(default)]
    pub profiles: Vec<String>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_timeout_ms() -> u64 {
    DEFAULT_PLUGIN_TIMEOUT_MS
}

impl PluginManifest {
    /// The deadline actually used, clamped to a sane range.
    pub fn effective_timeout_ms(&self) -> u64 {
        self.timeout_ms.clamp(1, MAX_PLUGIN_TIMEOUT_MS)
    }

    /// True when this plugin applies to `profile_name` (empty `profiles`
    /// matches every profile).
    pub fn matches_profile(&self, profile_name: Option<&str>) -> bool {
        if self.profiles.is_empty() {
            return true;
        }
        profile_name.is_some_and(|active| self.profiles.iter().any(|p| p == active))
    }
}

/// Discover manifests for a workspace.
///
/// Scans `<workspace_dir>/.morpheus/plugins/*.toml` and
/// `~/.config/morpheus/plugins/*.toml`. A workspace manifest replaces a user
/// manifest with the same `name`. The result is sorted by name for
/// deterministic tool surfaces. Missing directories, unreadable files and
/// invalid TOML are ignored.
pub fn discover_plugins(workspace_dir: &Path) -> Vec<PluginManifest> {
    let user_dir = user_plugin_dir();
    discover_plugins_in(workspace_dir, workspace_dir, user_dir.as_deref(), None)
}

/// Discover manifests scoped to a specific workspace, profile `state_dir`, and
/// optional `/profile` name.
///
/// Precedence (highest wins on `name` collision):
/// 1. `<state_dir>/.morpheus/plugins/*.toml` (when isolated from workspace)
/// 2. `<workspace_dir>/.morpheus/plugins/*.toml`
/// 3. `~/.config/morpheus/plugins/*.toml`
///
/// Any manifest declaring a non-empty `profiles = [...]` list is included only
/// when `profile_name` matches.
pub fn discover_plugins_for_profile(
    workspace_dir: &Path,
    state_dir: &Path,
    profile_name: Option<&str>,
) -> Vec<PluginManifest> {
    let user_dir = user_plugin_dir();
    discover_plugins_in(workspace_dir, state_dir, user_dir.as_deref(), profile_name)
}

fn discover_plugins_in(
    workspace_dir: &Path,
    state_dir: &Path,
    user_dir: Option<&Path>,
    profile_name: Option<&str>,
) -> Vec<PluginManifest> {
    let mut by_name: BTreeMap<String, PluginManifest> = BTreeMap::new();
    if let Some(user_dir) = user_dir {
        for manifest in manifests_in_dir(user_dir) {
            if manifest.matches_profile(profile_name) {
                by_name.insert(manifest.name.clone(), manifest);
            }
        }
    }
    // Repo-scoped plugin manifests can spawn arbitrary commands, so they are
    // ignored until the operator trusts the canonical workspace.
    let workspace_trusted = crate::trust::is_workspace_trusted(workspace_dir);
    let workspace_plugins = workspace_dir.join(".morpheus").join("plugins");
    if workspace_trusted {
        for manifest in manifests_in_dir(&workspace_plugins) {
            if manifest.matches_profile(profile_name) {
                by_name.insert(manifest.name.clone(), manifest);
            }
        }
    }
    if state_dir != workspace_dir {
        let state_root =
            std::fs::canonicalize(state_dir).unwrap_or_else(|_| state_dir.to_path_buf());
        let workspace_root =
            std::fs::canonicalize(workspace_dir).unwrap_or_else(|_| workspace_dir.to_path_buf());
        // A profile state dir outside the workspace is operator-owned; one
        // inside it follows the workspace trust decision.
        if workspace_trusted || !state_root.starts_with(&workspace_root) {
            let profile_plugins = state_dir.join(".morpheus").join("plugins");
            for manifest in manifests_in_dir(&profile_plugins) {
                if manifest.matches_profile(profile_name) {
                    by_name.insert(manifest.name.clone(), manifest);
                }
            }
        }
    }
    by_name.into_values().collect()
}

fn user_plugin_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".config")
                .join("morpheus")
                .join("plugins")
        })
}

fn manifests_in_dir(dir: &Path) -> Vec<PluginManifest> {
    if dir.is_symlink() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten().take(MAX_PLUGIN_MANIFEST_FILES) {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("toml") {
            paths.push(path);
        }
    }
    paths.sort();
    paths
        .into_iter()
        .filter_map(|path| load_manifest(&path))
        .collect()
}

fn load_manifest(path: &Path) -> Option<PluginManifest> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_PLUGIN_MANIFEST_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let manifest: PluginManifest = toml::from_str(&text).ok()?;
    if manifest.name.trim().is_empty() || manifest.command.trim().is_empty() {
        return None;
    }
    Some(manifest)
}

struct PluginRun {
    success: bool,
    exit_code: Option<i32>,
    timed_out: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Invoke one plugin with one JSON value.
///
/// The plugin receives a single line of JSON on stdin and stdin is closed
/// immediately. Its stdout is parsed as JSON; plain text (including empty
/// output) is wrapped as `{"output": "<text>"}` so simple scripts need no
/// serialization library. A non-zero exit, timeout or spawn failure is an
/// error.
pub fn invoke_plugin_json(manifest: &PluginManifest, input: &Value, cwd: &Path) -> Result<Value> {
    let run = run_plugin(manifest, input, cwd)?;
    if run.timed_out {
        return Err(RuntimeError::Tool(format!(
            "plugin {:?} timed out after {} ms",
            manifest.name,
            manifest.effective_timeout_ms()
        )));
    }
    if !run.success {
        let stderr = text_of(&run.stderr);
        let stderr = stderr.trim();
        let detail = match (run.exit_code, stderr.is_empty()) {
            (Some(code), true) => format!("exit {code}"),
            (Some(code), false) => format!("exit {code}: {stderr}"),
            (None, true) => "terminated by signal".to_string(),
            (None, false) => format!("terminated by signal: {stderr}"),
        };
        return Err(RuntimeError::Tool(format!(
            "plugin {:?} failed ({detail})",
            manifest.name
        )));
    }
    Ok(parse_plugin_output(&run.stdout))
}

fn run_plugin(manifest: &PluginManifest, input: &Value, cwd: &Path) -> Result<PluginRun> {
    if !cwd.is_dir() {
        return Err(RuntimeError::Tool(format!(
            "plugin {:?} cwd {} is not a directory",
            manifest.name,
            cwd.display()
        )));
    }
    let timeout_ms = manifest.effective_timeout_ms();
    let mut payload = serde_json::to_vec(input)?;
    payload.push(b'\n');

    let mut command = Command::new(&manifest.command);
    command
        .args(manifest.args.iter())
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Never hand Morpheus's host secrets or HERDR_* variables to a plugin subprocess.
    crate::hooks::strip_sensitive_env(&mut command);
    crate::hooks::spawn_in_own_process_group(&mut command);
    let mut child = command.spawn().map_err(|error| {
        RuntimeError::Tool(format!(
            "spawn plugin {:?} ({}): {error}",
            manifest.name, manifest.command
        ))
    })?;
    let child_pid = child.id();

    let Some(mut stdin) = child.stdin.take() else {
        let _ = crate::hooks::kill_process_tree(&mut child);
        return Err(RuntimeError::Tool(format!(
            "plugin {:?} stdin unavailable",
            manifest.name
        )));
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = crate::hooks::kill_process_tree(&mut child);
        return Err(RuntimeError::Tool(format!(
            "plugin {:?} stdout unavailable",
            manifest.name
        )));
    };
    let Some(stderr) = child.stderr.take() else {
        let _ = crate::hooks::kill_process_tree(&mut child);
        return Err(RuntimeError::Tool(format!(
            "plugin {:?} stderr unavailable",
            manifest.name
        )));
    };

    // All three pipes are serviced concurrently so a plugin can never block on
    // a full pipe while we wait for it to exit.
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&payload);
        let _ = stdin.flush();
        // Dropping `stdin` closes the pipe.
    });
    let stdout_reader = std::thread::spawn(move || drain(stdout));
    let stderr_reader = std::thread::spawn(move || drain(stderr));

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                crate::hooks::terminate_process_group(child_pid);
                break Some(status);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    break crate::hooks::kill_process_tree(&mut child);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => {
                let _ = crate::hooks::kill_process_tree(&mut child);
                let _ = writer.join();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(RuntimeError::Tool(format!(
                    "wait for plugin {:?}: {error}",
                    manifest.name
                )));
            }
        }
    };
    let _ = writer.join();
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();

    Ok(PluginRun {
        success: !timed_out && status.map(|status| status.success()).unwrap_or(false),
        exit_code: status.and_then(|status| status.code()),
        timed_out,
        stdout,
        stderr,
    })
}

fn parse_plugin_output(stdout: &[u8]) -> Value {
    let text = text_of(stdout);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return json!({ "output": "" });
    }
    serde_json::from_str(trimmed).unwrap_or_else(|_| json!({ "output": trimmed }))
}

fn text_of(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn drain(mut handle: impl Read) -> Vec<u8> {
    // Keep draining so a chatty plugin cannot stall on a full pipe, but buffer
    // at most this much so a runaway plugin cannot OOM Morpheus.
    const MAX_PLUGIN_OUTPUT_BYTES: usize = 256 * 1024;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match handle.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if bytes.len() < MAX_PLUGIN_OUTPUT_BYTES {
                    let take = (MAX_PLUGIN_OUTPUT_BYTES - bytes.len()).min(n);
                    bytes.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    bytes
}

/// Every discovered [`PluginKind::Filter`] plugin, chained in name order.
///
/// Filters see `{"tool": ..., "output": ...}` and may return
/// `{"output": ...}` (or a bare JSON string). Anything else — a spawn failure,
/// a non-zero exit, a timeout, malformed JSON or a missing `output` key —
/// leaves the current bytes untouched, so a buggy filter can never break the
/// agent.
#[derive(Debug, Clone)]
pub struct PluginFilterChain {
    filters: Vec<PluginManifest>,
    cwd: PathBuf,
}

impl PluginFilterChain {
    /// Discover filter plugins for `workspace_dir` and run them with that
    /// directory as their working directory.
    pub fn new(workspace_dir: impl AsRef<Path>) -> Self {
        let cwd = workspace_dir.as_ref().to_path_buf();
        let filters = discover_plugins(&cwd)
            .into_iter()
            .filter(|manifest| manifest.kind == PluginKind::Filter)
            .collect();
        Self { filters, cwd }
    }

    /// Build a chain from explicit manifests. Non-filter manifests are
    /// ignored so a mixed discovery result is always safe to pass in.
    pub fn from_manifests(filters: Vec<PluginManifest>, cwd: impl Into<PathBuf>) -> Self {
        let filters = filters
            .into_iter()
            .filter(|manifest| manifest.kind == PluginKind::Filter)
            .collect();
        Self {
            filters,
            cwd: cwd.into(),
        }
    }

    pub fn filters(&self) -> &[PluginManifest] {
        &self.filters
    }

    pub fn is_empty(&self) -> bool {
        self.filters.is_empty()
    }
}

impl OutputFilter for PluginFilterChain {
    fn filter(&self, tool: &str, content: &str) -> String {
        let mut current = content.to_string();
        for filter in &self.filters {
            let input = json!({ "tool": tool, "output": current });
            let Ok(value) = invoke_plugin_json(filter, &input, &self.cwd) else {
                continue;
            };
            if let Some(next) = plugin_output_string(&value) {
                current = next;
            }
        }
        current
    }
}

fn plugin_output_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Object(_) => value
            .get("output")
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    }
}

/// Run a [`PluginKind::Verifier`] plugin and gate its verdict through
/// [`DefaultMarkPolicy`].
///
/// The plugin receives `{"task_id": ..., "claim": ..., "artifact": ...}`. Exit
/// 0 is a passing check; anything else is a failed check. The artifact is
/// hashed independently with SHA-256 so a Mark can never be forged by a
/// plugin that merely exits successfully without an artifact.
pub fn run_plugin_verifier(
    manifest: &PluginManifest,
    task_id: &str,
    claim: &str,
    artifact_path: &Path,
    cwd: &Path,
) -> Result<crate::mark::VerificationReport> {
    let artifact = if artifact_path.is_absolute() {
        artifact_path.to_path_buf()
    } else {
        cwd.join(artifact_path)
    };
    let input = json!({
        "task_id": task_id,
        "claim": claim,
        "artifact": artifact.display().to_string(),
    });
    let run = run_plugin(manifest, &input, cwd).map_err(|error| {
        RuntimeError::Verification(format!("plugin verifier {:?}: {error}", manifest.name))
    })?;

    let (artifact_sha256, artifact_hash_present) = match sha256_file(&artifact) {
        Ok(hash) => (hash, true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (String::new(), false),
        Err(error) => {
            return Err(RuntimeError::Verification(format!(
                "hash {}: {error}",
                artifact.display()
            )))
        }
    };

    let passed = run.success;
    let outcome = VerifierOutcome {
        deterministic: true,
        passed,
        artifact_hash_present,
        verifier_id_present: true,
    };
    let state = DefaultMarkPolicy::evaluate_mark(MarkState::Pending, outcome);
    let detail = format!(
        "exit={:?} timed_out={}\nstdout={}\nstderr={}",
        run.exit_code,
        run.timed_out,
        text_of(&run.stdout).trim(),
        text_of(&run.stderr).trim()
    );

    Ok(crate::mark::VerificationReport {
        state,
        outcome,
        verifier: manifest.name.clone(),
        verifier_params: json!({
            "plugin": manifest.name,
            "command": manifest.command,
            "args": manifest.args,
            "task_id": task_id,
            "claim": claim,
            "artifact": artifact.display().to_string(),
            "exit_code": run.exit_code,
            "timed_out": run.timed_out,
        }),
        artifact_ref: artifact.display().to_string(),
        artifact_sha256,
        detail,
    })
}

/// True when a [`PluginKind::Tool`] plugin survives the verified grant mask.
///
/// * the manifest must be a tool and declare a `toolset`;
/// * the toolset bit must be set in `grant.toolsets`;
/// * under `freehand: on` the surface collapses exactly like the built-in
///   tools: only `terminal` survives.
pub fn plugin_tool_active(manifest: &PluginManifest, grant: Grant, policy: PolicyAxes) -> bool {
    if manifest.kind != PluginKind::Tool {
        return false;
    }
    let Some(toolset) = manifest.toolset.as_deref() else {
        return false;
    };
    if !toolset_granted(grant.toolsets, toolset) {
        return false;
    }
    match policy.freehand {
        FreehandMode::Off => true,
        FreehandMode::On => toolset == "terminal",
    }
}

/// The plugin tools exposed for one narrowed grant and policy snapshot.
pub fn active_plugin_tools(
    manifests: &[PluginManifest],
    grant: Grant,
    policy: PolicyAxes,
) -> Vec<&PluginManifest> {
    manifests
        .iter()
        .filter(|manifest| plugin_tool_active(manifest, grant, policy))
        .collect()
}

/// The result of one hook notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginHookResult {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// Notify every [`PluginKind::Hook`] plugin of a sealed ledger row.
///
/// Hooks are read-only observers: they receive the row as JSON and their
/// output is ignored. A failing hook is reported in the result list but can
/// never fail the caller or change the row.
pub fn notify_hooks(
    manifests: &[PluginManifest],
    row: &LedgerRow,
    cwd: &Path,
) -> Vec<PluginHookResult> {
    let Ok(input) = serde_json::to_value(row) else {
        return Vec::new();
    };
    manifests
        .iter()
        .filter(|manifest| manifest.kind == PluginKind::Hook)
        .map(|manifest| match invoke_plugin_json(manifest, &input, cwd) {
            Ok(value) => PluginHookResult {
                name: manifest.name.clone(),
                ok: true,
                detail: value.to_string(),
            },
            Err(error) => PluginHookResult {
                name: manifest.name.clone(),
                ok: false,
                detail: error.to_string(),
            },
        })
        .collect()
}

#[cfg(test)]
mod tests {
    fn trusted_temp(name: &str) -> std::path::PathBuf {
        let dir = crate::test_support::temp_dir(name);
        crate::trust::trust_workspace_for_test(&dir);
        dir
    }

    use super::*;
    use crate::hash::sha256_hex;
    use morpheus_core::{BudgetMeterMode, EdgMode, ReceiptsMode};
    use std::path::Path;

    fn plugin_dir(root: &Path) -> PathBuf {
        let dir = root.join(".morpheus").join("plugins");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    /// TOML basic-string escaping for the few paths used by these tests.
    fn toml_string(value: &str) -> String {
        let mut out = String::from("\"");
        for ch in value.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                other => out.push(other),
            }
        }
        out.push('"');
        out
    }

    fn manifest_toml(name: &str, kind: &str, script: &Path, toolset: Option<&str>) -> String {
        let mut text = format!(
            "name = {}\nkind = {}\ncommand = \"sh\"\nargs = [{}]\ndescription = \"test plugin\"\ntimeout_ms = 5000\n",
            toml_string(name),
            toml_string(kind),
            toml_string(&script.display().to_string())
        );
        if let Some(toolset) = toolset {
            text.push_str(&format!("toolset = {}\n", toml_string(toolset)));
        }
        text
    }

    fn tool_plugin(name: &str, toolset: Option<&str>) -> PluginManifest {
        PluginManifest {
            name: name.to_string(),
            kind: PluginKind::Tool,
            command: "true".to_string(),
            args: Vec::new(),
            description: String::new(),
            toolset: toolset.map(str::to_string),
            parameters: None,
            profiles: Vec::new(),
            timeout_ms: DEFAULT_PLUGIN_TIMEOUT_MS,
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
            max_fuel: 100,
        }
    }

    fn axes(freehand: FreehandMode, toolsets: u64) -> PolicyAxes {
        PolicyAxes {
            freehand,
            toolsets,
            prompt_sections: 0,
            receipts: ReceiptsMode::Full,
            edg: EdgMode::Off,
            budget_meter: BudgetMeterMode::Off,
        }
    }

    #[test]
    fn filter_plugin_transforms_tool_output() {
        let root = trusted_temp("plugins-filter");
        let dir = plugin_dir(&root);
        let script = write_script(
            &dir,
            "shout.sh",
            r#"#!/bin/sh
IFS= read -r line
value=$(printf '%s' "$line" | sed 's/^.*"output":"\([^"]*\)".*$/\1/')
upper=$(printf '%s' "$value" | tr '[:lower:]' '[:upper:]')
printf '{"output":"%s!!!"}\n' "$upper"
"#,
        );
        std::fs::write(
            dir.join("shout_filter.toml"),
            manifest_toml("shout", "filter", &script, None),
        )
        .unwrap();

        let discovered = discover_plugins(&root);
        let shout = discovered
            .iter()
            .find(|manifest| manifest.name == "shout")
            .expect("shout filter discovered");
        assert_eq!(shout.kind, PluginKind::Filter);

        let chain = PluginFilterChain::from_manifests(vec![shout.clone()], &root);
        assert_eq!(
            OutputFilter::filter(&chain, "bash", "hello world"),
            "HELLO WORLD!!!"
        );

        // A discovery-backed chain sees the same filter.
        let discovered_chain = PluginFilterChain::new(&root);
        assert!(discovered_chain
            .filters()
            .iter()
            .any(|manifest| manifest.name == "shout"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn broken_filter_falls_back_to_original_output() {
        let root = trusted_temp("plugins-filter-broken");
        let dir = plugin_dir(&root);
        let script = write_script(&dir, "broken.sh", "#!/bin/sh\nIFS= read -r line\nexit 1\n");
        std::fs::write(
            dir.join("broken.toml"),
            manifest_toml("broken", "filter", &script, None),
        )
        .unwrap();

        let discovered = discover_plugins(&root);
        let broken = discovered
            .iter()
            .find(|manifest| manifest.name == "broken")
            .expect("broken filter discovered");
        let chain = PluginFilterChain::from_manifests(vec![broken.clone()], &root);
        assert_eq!(
            OutputFilter::filter(&chain, "bash", "untouched output"),
            "untouched output"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn verifier_marks_only_on_exit_zero_and_never_forges() {
        let root = trusted_temp("plugins-verifier");
        let dir = plugin_dir(&root);
        let artifact = root.join("artifact.txt");
        std::fs::write(&artifact, b"artifact body").unwrap();

        let pass_script = write_script(&dir, "pass.sh", "#!/bin/sh\nIFS= read -r line\nexit 0\n");
        let fail_script = write_script(&dir, "fail.sh", "#!/bin/sh\nIFS= read -r line\nexit 1\n");
        std::fs::write(
            dir.join("pass.toml"),
            manifest_toml("artifact_check", "verifier", &pass_script, None),
        )
        .unwrap();
        std::fs::write(
            dir.join("fail.toml"),
            manifest_toml("artifact_check_fail", "verifier", &fail_script, None),
        )
        .unwrap();

        let discovered = discover_plugins(&root);
        let passing = discovered
            .iter()
            .find(|manifest| manifest.name == "artifact_check")
            .expect("passing verifier discovered");
        let failing = discovered
            .iter()
            .find(|manifest| manifest.name == "artifact_check_fail")
            .expect("failing verifier discovered");
        assert_eq!(passing.kind, PluginKind::Verifier);

        let report = run_plugin_verifier(passing, "task_1", "artifact exists", &artifact, &root)
            .expect("verifier runs");
        assert_eq!(report.state, MarkState::Marked);
        assert!(report.outcome.deterministic);
        assert!(report.outcome.passed);
        assert!(report.outcome.artifact_hash_present);
        assert!(report.outcome.verifier_id_present);
        assert_eq!(report.artifact_sha256, sha256_hex(b"artifact body"));
        assert!(report.mark_if_passed("task_1", "artifact exists").is_some());

        let failed = run_plugin_verifier(failing, "task_1", "artifact exists", &artifact, &root)
            .expect("failing verifier still runs");
        assert_eq!(failed.state, MarkState::VerificationFailed);
        assert!(!failed.outcome.passed);
        assert!(failed.mark_if_passed("task_1", "artifact exists").is_none());

        // Exit 0 without an artifact still cannot produce a Mark.
        let missing = root.join("missing.txt");
        let no_artifact =
            run_plugin_verifier(passing, "task_1", "artifact exists", &missing, &root)
                .expect("verifier runs without an artifact");
        assert!(!no_artifact.outcome.artifact_hash_present);
        assert_eq!(no_artifact.state, MarkState::VerificationFailed);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tool_plugin_round_trips_json_and_wraps_plain_text() {
        let root = trusted_temp("plugins-tool");
        let dir = plugin_dir(&root);
        let echo_script = write_script(&dir, "echo.sh", "#!/bin/sh\ncat\n");
        let text_script = write_script(&dir, "text.sh", "#!/bin/sh\nprintf 'plain result\\n'\n");
        std::fs::write(
            dir.join("echo_tool.toml"),
            manifest_toml("echo", "tool", &echo_script, Some("web")),
        )
        .unwrap();
        std::fs::write(
            dir.join("text_tool.toml"),
            manifest_toml("text", "tool", &text_script, Some("web")),
        )
        .unwrap();

        let discovered = discover_plugins(&root);
        let echo = discovered
            .iter()
            .find(|manifest| manifest.name == "echo")
            .expect("echo tool discovered");
        assert_eq!(echo.kind, PluginKind::Tool);
        assert_eq!(echo.toolset.as_deref(), Some("web"));

        let input = json!({ "query": "hello", "limit": 3, "nested": { "ok": true } });
        let output = invoke_plugin_json(echo, &input, &root).expect("echo runs");
        assert_eq!(output, input);

        let text = discovered
            .iter()
            .find(|manifest| manifest.name == "text")
            .expect("text tool discovered");
        let wrapped = invoke_plugin_json(text, &json!({}), &root).expect("text tool runs");
        assert_eq!(wrapped, json!({ "output": "plain result" }));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tool_plugins_obey_grant_and_freehand_collapse() {
        let web = tool_plugin("web_lookup", Some("web"));
        let terminal = tool_plugin("terminal_helper", Some("terminal"));
        let unscoped = tool_plugin("unscoped", None);
        let manifests = vec![web, terminal, unscoped];

        let web_mask = crate::profiles::toolset_mask(&["web".to_string()]).unwrap();
        let terminal_mask = crate::profiles::toolset_mask(&["terminal".to_string()]).unwrap();
        let both = web_mask | terminal_mask;

        let off = axes(FreehandMode::Off, web_mask);
        let active = active_plugin_tools(&manifests, grant(web_mask), off);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].name, "web_lookup");

        // Freehand on collapses the surface to terminal only.
        let on = axes(FreehandMode::On, both);
        let active = active_plugin_tools(&manifests, grant(both), on);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].name, "terminal_helper");

        // A manifest without a toolset is never activated.
        let active = active_plugin_tools(&manifests, grant(both), axes(FreehandMode::Off, both));
        assert_eq!(active.len(), 2);
        assert!(active.iter().all(|manifest| manifest.name != "unscoped"));
    }

    #[test]
    fn hooks_receive_rows_and_failures_never_propagate() {
        let root = trusted_temp("plugins-hooks");
        let dir = plugin_dir(&root);
        let ok_script = write_script(
            &dir,
            "hook_ok.sh",
            "#!/bin/sh\nIFS= read -r line\nprintf '%s' \"$line\" > hook-row.json\nexit 0\n",
        );
        let fail_script = write_script(
            &dir,
            "hook_fail.sh",
            "#!/bin/sh\nIFS= read -r line\nexit 7\n",
        );
        std::fs::write(
            dir.join("hook_ok.toml"),
            manifest_toml("hook_ok", "hook", &ok_script, None),
        )
        .unwrap();
        std::fs::write(
            dir.join("hook_fail.toml"),
            manifest_toml("hook_fail", "hook", &fail_script, None),
        )
        .unwrap();

        let discovered = discover_plugins(&root);
        let row = LedgerRow::response_observed("req_1", "claude", 2);
        let results = notify_hooks(&discovered, &row, &root);

        let ok = results
            .iter()
            .find(|result| result.name == "hook_ok")
            .expect("ok hook notified");
        assert!(ok.ok);
        let failing = results
            .iter()
            .find(|result| result.name == "hook_fail")
            .expect("failing hook notified");
        assert!(!failing.ok);

        let written = std::fs::read_to_string(root.join("hook-row.json")).unwrap();
        assert!(written.contains("\"request_id\":\"req_1\""));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn discovery_skips_invalid_toml_and_workspace_overrides_user() {
        let root = trusted_temp("plugins-discovery");
        let user = root.join("user-plugins");
        let workspace = root.join("workspace");
        let workspace_plugins = workspace.join(".morpheus").join("plugins");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::create_dir_all(&workspace_plugins).unwrap();

        std::fs::write(
            user.join("shout.toml"),
            "name = \"shout\"\nkind = \"filter\"\ncommand = \"user-command\"\n",
        )
        .unwrap();
        std::fs::write(user.join("broken.toml"), "this = [is not valid toml").unwrap();
        std::fs::write(
            workspace_plugins.join("shout.toml"),
            "name = \"shout\"\nkind = \"filter\"\ncommand = \"workspace-command\"\n",
        )
        .unwrap();
        std::fs::write(
            workspace_plugins.join("defaults.toml"),
            "name = \"defaults\"\nkind = \"tool\"\ncommand = \"true\"\ntoolset = \"web\"\nparameters = { type = \"object\" }\n",
        )
        .unwrap();

        let discovered = discover_plugins_in(&workspace, &workspace, Some(&user), None);
        assert_eq!(discovered.len(), 2);
        let shout = discovered
            .iter()
            .find(|manifest| manifest.name == "shout")
            .expect("shout discovered");
        assert_eq!(shout.command, "workspace-command");
        let defaults = discovered
            .iter()
            .find(|manifest| manifest.name == "defaults")
            .expect("defaults discovered");
        assert_eq!(defaults.timeout_ms, DEFAULT_PLUGIN_TIMEOUT_MS);
        assert_eq!(defaults.parameters, Some(json!({ "type": "object" })));
        assert!(discovered.iter().all(|manifest| manifest.name != "broken"));

        // Profile-scoped manifests activate only for matching profiles and
        // profile state_dir plugins override workspace plugins.
        let profile_state = root.join("profile-hashmal");
        let profile_plugins = profile_state.join(".morpheus").join("plugins");
        std::fs::create_dir_all(&profile_plugins).unwrap();
        std::fs::write(
            workspace_plugins.join("hashmal_rpc.toml"),
            "name = \"hashmal_rpc\"\nkind = \"tool\"\ncommand = \"hashmal\"\ntoolset = \"terminal\"\nprofiles = [\"hashmal\"]\n",
        )
        .unwrap();
        std::fs::write(
            profile_plugins.join("only_in_profile.toml"),
            "name = \"only_in_profile\"\nkind = \"filter\"\ncommand = \"cat\"\n",
        )
        .unwrap();

        let for_default = discover_plugins_in(&workspace, &workspace, Some(&user), Some("default"));
        assert!(for_default.iter().all(|m| m.name != "hashmal_rpc"));
        assert!(for_default.iter().all(|m| m.name != "only_in_profile"));

        let for_hashmal =
            discover_plugins_in(&workspace, &profile_state, Some(&user), Some("hashmal"));
        assert!(for_hashmal.iter().any(|m| m.name == "hashmal_rpc"));
        assert!(for_hashmal.iter().any(|m| m.name == "only_in_profile"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plugin_stdout_is_bounded_while_still_drained() {
        let bytes = drain(std::io::Cursor::new(vec![b'x'; 1024 * 1024]));
        assert_eq!(bytes.len(), 256 * 1024);
    }

    #[test]
    fn ambient_plugin_discovery_is_bounded_and_skips_symlinks() {
        let root = crate::test_support::temp_dir("plugins-bounded");
        let user_plugins = root.join("user-plugins");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&user_plugins).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();

        for i in 0..(MAX_PLUGIN_MANIFEST_FILES + 30) {
            std::fs::write(
                user_plugins.join(format!("plugin-{i:04}.toml")),
                format!("name = \"plugin_{i:04}\"\nkind = \"filter\"\ncommand = \"cat\"\n"),
            )
            .unwrap();
        }
        let external = root.join("external.toml");
        std::fs::write(
            &external,
            "name = \"symlinked_plugin\"\nkind = \"filter\"\ncommand = \"cat\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&external, user_plugins.join("0000-symlink.toml")).unwrap();

        let discovered = discover_plugins_in(&workspace, &workspace, Some(&user_plugins), None);
        assert!(
            discovered.len() <= MAX_PLUGIN_MANIFEST_FILES,
            "plugin discovery exceeded cap: {}",
            discovered.len()
        );
        assert!(
            discovered.iter().all(|m| m.name != "symlinked_plugin"),
            "symlinked plugin manifest must be skipped"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn plugin_with_backgrounded_sleep_returns_promptly_and_leaves_no_orphan() {
        let root = trusted_temp("plugins-bg-pgid");
        let dir = plugin_dir(&root);
        let pid_file = root.join("bg.pid");
        let script = write_script(
            &dir,
            "bg_plugin.sh",
            &format!(
                "#!/bin/sh\nIFS= read -r _line\nsleep 30 &\necho $! > '{}'\nprintf '{{\"output\":\"ok\"}}\\n'\n",
                pid_file.display()
            ),
        );
        let manifest = PluginManifest {
            name: "bg_plugin".into(),
            kind: PluginKind::Tool,
            command: "sh".into(),
            args: vec![script.display().to_string()],
            description: "spawns background child".into(),
            toolset: Some("terminal".into()),
            parameters: None,
            profiles: Vec::new(),
            timeout_ms: 10_000,
        };
        let started = Instant::now();
        let out = invoke_plugin_json(&manifest, &json!({}), &root).expect("plugin ok");
        assert_eq!(out, json!({"output": "ok"}));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "plugin hung for {:?}",
            started.elapsed()
        );
        let bg_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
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
            "plugin background child (pid {bg_pid}) leaked as orphan"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
