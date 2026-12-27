//! A clean, newline-delimited JSON-RPC 2.0 client for the Agent Client
//! Protocol (ACP).
//!
//! `agy acp` and future ACP agents speak JSON-RPC over stdio: one JSON object
//! per line. This module owns that transport directly, with no interception of
//! the agent's own protocol, and deliberately keeps policy outside itself.
//! `NativeCli::run` performs the verified sight gate and records the ledger
//! rows *before* handing the prompt to [`run_acp_prompt`], so ACP delivery is
//! attributable exactly like every other native CLI run.
//!
//! The headless flow is:
//!
//! 1. `initialize` (`id: 1`)
//! 2. `session/new` (`id: 2`) -> `result.sessionId`
//! 3. `session/prompt` (`id: 3`), collecting streaming `session/update`
//!    notifications until the matching response arrives.
//!
//! ACP lets the agent ask the client for permission
//! (`session/request_permission`) in the middle of a turn. Headless Morpheus
//! never approves a tool behind the operator's back: it answers with a
//! cancelled outcome (or a structured JSON-RPC error for unknown requests), so
//! the agent can finish instead of blocking the session forever.
//!
//! [`run_acp_prompt`] performs one complete cold-start turn. Harnesses that
//! serve many turns should use [`AcpSession`] instead: it keeps the child and
//! the ACP session alive, so every turn after the first reuses a warm process.

use crate::adapters::PermissionPosture;
use crate::error::{Result, RuntimeError};
use crate::providers::ImagePart;
use morpheus_core::ShapedMetrics;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// The ACP protocol version Morpheus advertises in `initialize`.
pub const ACP_PROTOCOL_VERSION: u64 = 1;
/// Client identity reported to the agent.
pub const ACP_CLIENT_NAME: &str = "morpheus";
/// Client version reported to the agent.
pub const ACP_CLIENT_VERSION: &str = "0.1.0";

/// JSON-RPC ids used by the initial ACP handshake requests.
const INITIALIZE_ID: u64 = 1;
const SESSION_NEW_ID: u64 = 2;

/// Maximum bytes retained in the rolling stderr buffer for an ACP child.
const MAX_STDERR_BYTES: usize = 64 * 1024;
/// Maximum bytes appended from trimmed stderr into an EOF error message.
const MAX_EOF_STDERR_EXCERPT_BYTES: usize = 2048;
/// Bounded poll window for observing a child's real exit status after stdout EOF.
const EOF_EXIT_POLL_ATTEMPTS: usize = 20;
const EOF_EXIT_POLL_STEP: Duration = Duration::from_millis(10);
/// Bounded wait for the stderr drainer to flush after child exit (never hangs if
/// a grandchild inherited the stderr pipe).
const EOF_STDERR_FLUSH_WAIT: Duration = Duration::from_millis(100);
const NORMAL_STDERR_FLUSH_WAIT: Duration = Duration::from_millis(200);

/// Build the ordered candidate model ids for ACP `session/set_model`.
///
/// Mirrors the TUI candidate order: when `thinking_effort` is non-empty and
/// `model` does not already end with `-{effort}`, try `{model}-{effort}` first
/// and fall back to `{model}`; otherwise try `{model}` alone.
pub(crate) fn model_candidates(model: &str, thinking_effort: Option<&str>) -> Vec<String> {
    let model = model.trim();
    if model.is_empty() {
        return Vec::new();
    }
    if let Some(effort) = thinking_effort.map(str::trim).filter(|e| !e.is_empty()) {
        let suffix = format!("-{effort}");
        if !model.ends_with(&suffix) {
            return vec![format!("{model}-{effort}"), model.to_string()];
        }
    }
    vec![model.to_string()]
}

/// A defensive cap: a misbehaving agent that asks for permission forever is
/// stopped instead of pinning the process open.
const MAX_PERMISSION_REQUESTS: usize = 128;

/// One structured live event from an ACP turn, delivered through
/// [`AcpSession::prompt_events`].
///
/// `Text` is the assistant's user-visible output; `Thought` is the agent's
/// private reasoning stream and never contributes to the assembled reply.
/// `Commands` carries slash commands advertised by the harness via
/// `available_commands_update`, as `(name, description)` pairs (the name has
/// any leading `/` stripped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpEvent {
    Text(String),
    Thought(String),
    ToolStart {
        name: String,
        title: String,
    },
    ToolEnd {
        name: String,
        ok: bool,
    },
    Commands(Vec<(String, String)>),
    /// Context-window accounting from the harness (`thread/tokenUsage/updated`
    /// on Codex; ACP harnesses that report usage can emit it too).
    Usage(ContextUsage),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ContextUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    pub total_tokens: u64,
    /// Model context window when the harness reports one. `None` means unknown;
    /// never invent a denominator.
    pub window_tokens: Option<u64>,
    /// Cumulative thread totals when the harness reports monotonic totals
    /// across multi-step turns (e.g. Codex `tokenUsage.total`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_total: Option<crate::usage::TokenTotals>,
}

impl ContextUsage {
    /// Tokens the request occupied under explicit input-token accounting, or
    /// the harness total when it gives one.
    pub fn used_tokens_with(&self, mode: crate::usage::InputTokenAccounting) -> u64 {
        if self.total_tokens > 0 {
            self.total_tokens
        } else {
            crate::usage::TokenTotals {
                input_tokens: self.input_tokens,
                output_tokens: self.output_tokens,
                cached_input_tokens: self.cached_input_tokens,
                cache_creation_input_tokens: self.cache_creation_input_tokens,
            }
            .total_tokens_with(mode)
        }
    }

    /// Tokens the request occupied, or the harness total when it gives one.
    pub fn used_tokens(&self) -> u64 {
        self.used_tokens_with(crate::usage::InputTokenAccounting::CacheInclusive)
    }
}

/// A `session/request_permission` request from the agent.
///
/// ACP uses the same request for tool approvals and for user questions (the
/// `ask` tool), so the caller decides what to render. `options` are the agent's
/// answer choices; selecting one is the only way to approve a tool or answer a
/// question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpPermissionRequest {
    pub title: String,
    /// The requesting tool's own name (`bash`, `ask`, ...). Informational.
    pub tool_name: Option<String>,
    pub tool_kind: Option<String>,
    pub options: Vec<AcpPermissionOption>,
}

impl AcpPermissionRequest {
    /// Whether the request is a user question (`ask`) rather than a tool
    /// approval. Reasonix names the tool `ask` for question cards.
    pub fn is_question(&self) -> bool {
        self.tool_name.as_deref() == Some("ask")
    }

    /// The answer an `allow` posture gives without a human: the first option
    /// that grants the call. Questions are never auto-answered — headless
    /// callers cancel them, while interactive callers surface them.
    pub fn first_allow_answer(&self) -> AcpPermissionAnswer {
        if self.is_question() {
            return AcpPermissionAnswer::Cancelled;
        }
        self.options
            .iter()
            .find(|option| option.is_allow())
            .map(|option| AcpPermissionAnswer::Selected(option.option_id.clone()))
            .unwrap_or(AcpPermissionAnswer::Cancelled)
    }

    /// The answer a `reject` / read-only posture gives without a human: the
    /// first explicit `reject_*` option when the agent offers one, falling back
    /// to [`AcpPermissionAnswer::Cancelled`] for questions or option-less cards.
    pub fn first_reject_answer(&self) -> AcpPermissionAnswer {
        if self.is_question() {
            return AcpPermissionAnswer::Cancelled;
        }
        self.options
            .iter()
            .find(|option| option.is_reject())
            .map(|option| AcpPermissionAnswer::Selected(option.option_id.clone()))
            .unwrap_or(AcpPermissionAnswer::Cancelled)
    }
}

/// Prompt sent once on a live [`AcpSession`] when an ACP agent (such as `agy acp`)
/// ends a turn with zero assistant text immediately after a read-only / `Reject`
/// tool permission denial.
pub const ACP_READ_ONLY_DENIAL_RECOVERY_PROMPT: &str =
    "[MORPHEUS READ-ONLY]: Tool permission was denied because this session runs in \
     strict read-only / reject-approvals mode with shell and mutating tool approvals disabled. \
     Do NOT invoke shell/command tools (such as `run_command` or `bash`) or any mutating tool. \
     Answer the user's request directly using only dedicated read-only file/search tools \
     (such as `read_file`) or the context already in this conversation.";

/// One selectable answer on an [`AcpPermissionRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpPermissionOption {
    pub option_id: String,
    pub name: String,
    /// ACP option kind: `allow_once`, `allow_session`, `allow_always`,
    /// `reject_once`, `reject_always`, ...
    pub kind: Option<String>,
}

impl AcpPermissionOption {
    /// Whether choosing this option grants the agent the tool call.
    pub fn is_allow(&self) -> bool {
        self.kind
            .as_deref()
            .is_some_and(|kind| kind.starts_with("allow"))
    }

    /// Whether choosing this option explicitly rejects/denies the tool call.
    pub fn is_reject(&self) -> bool {
        self.kind
            .as_deref()
            .is_some_and(|kind| kind.starts_with("reject"))
    }
}

/// How the client answers an [`AcpPermissionRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpPermissionAnswer {
    /// Choose one of the request's `options` by id.
    Selected(String),
    /// Refuse the request. For a tool this is a declined call; for a question
    /// the agent dismisses it (and may end the turn).
    Cancelled,
}

/// Everything one ACP prompt run produced.
#[derive(Debug, Clone)]
pub struct AcpRunResult {
    pub request_id: String,
    pub session_id: String,
    /// The clean assistant text reassembled from streaming chunks (or the
    /// final response when the agent did not stream).
    pub text: String,
    /// Every parsed JSON-RPC message received from the agent, in order.
    pub raw_events: Vec<Value>,
    pub status_code: Option<i32>,
    pub stderr: String,
    pub metrics: ShapedMetrics,
}

impl AcpRunResult {
    /// Inspect ACP error events and stderr for a rate-limit, quota, overload,
    /// auth-block, or stall-timeout failover trigger.
    pub fn detect_failover(&self) -> Option<crate::failover::FailoverReason> {
        for event in &self.raw_events {
            if let Some(error) = event.get("error").filter(|e| !e.is_null()) {
                let formatted = format_acp_rpc_error("session/prompt", error);
                if let Some(reason) = crate::failover::detect_failover_trigger(&formatted, None) {
                    return Some(reason);
                }
            }
        }
        if (self.status_code != Some(0) || self.text.trim().is_empty())
            && !self.stderr.trim().is_empty()
        {
            if let Some(reason) = crate::failover::detect_failover_trigger(&self.stderr, None) {
                return Some(reason);
            }
        }
        None
    }
}

/// Format a JSON-RPC `error` object while preserving structured `error.data`
/// details (such as Gemini `RESOURCE_EXHAUSTED`, HTTP 429/529 status, or
/// vendor quota messages) so failover detection matches reliably.
fn format_acp_rpc_error(method: &str, error: &Value) -> String {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
    let base = format!("ACP {method} failed ({code}): {message}");
    let Some(data) = error.get("data").filter(|v| !v.is_null()) else {
        return base;
    };
    let raw_data = match data {
        Value::String(s) => s.trim().to_string(),
        other => other.to_string(),
    };
    if raw_data.is_empty() || message.contains(&raw_data) {
        return base;
    }
    const MAX_DATA_EXCERPT: usize = 400;
    let excerpt = if raw_data.len() <= MAX_DATA_EXCERPT {
        raw_data
    } else {
        let mut end = MAX_DATA_EXCERPT;
        while end > 0 && !raw_data.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &raw_data[..end])
    };
    format!("{base} ({excerpt})")
}

/// Spawn an ACP agent, run one prompt turn, and return the clean assistant
/// text. The caller is responsible for the sight gate and the ledger rows.
///
/// `program` and `args` are already the documented command (for example
/// `agy` / `["acp"]`); this transport never rewrites them.
pub fn run_acp_prompt(
    program: &str,
    args: &[String],
    cwd: &Path,
    prompt: &str,
    request_id: &str,
    metrics: ShapedMetrics,
    permission: PermissionPosture,
) -> Result<AcpRunResult> {
    run_acp_prompt_with_hook(
        program, args, cwd, prompt, request_id, metrics, permission, None,
    )
}

/// Like [`run_acp_prompt`], but invokes `on_turn_accepted` exactly once, right
/// after `session/prompt` has been written on a live session. The transport
/// has accepted the turn at that point, so a caller that must not spend a
/// one-shot note on a spawn or handshake failure can commit it here.
#[allow(clippy::too_many_arguments)]
pub fn run_acp_prompt_with_hook(
    program: &str,
    args: &[String],
    cwd: &Path,
    prompt: &str,
    request_id: &str,
    metrics: ShapedMetrics,
    permission: PermissionPosture,
    on_turn_accepted: Option<&dyn Fn()>,
) -> Result<AcpRunResult> {
    run_acp_prompt_streaming(
        program,
        args,
        cwd,
        prompt,
        request_id,
        metrics,
        permission,
        &[],
        on_turn_accepted,
        |_| {},
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_acp_prompt_streaming(
    program: &str,
    args: &[String],
    cwd: &Path,
    prompt: &str,
    request_id: &str,
    metrics: ShapedMetrics,
    permission: PermissionPosture,
    model_candidates: &[String],
    on_turn_accepted: Option<&dyn Fn()>,
    emit: impl FnMut(&str),
) -> Result<AcpRunResult> {
    run_acp_prompt_streaming_with_images(
        program,
        args,
        cwd,
        prompt,
        &[],
        request_id,
        metrics,
        permission,
        model_candidates,
        on_turn_accepted,
        emit,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_acp_prompt_streaming_with_images(
    program: &str,
    args: &[String],
    cwd: &Path,
    prompt: &str,
    images: &[ImagePart],
    request_id: &str,
    metrics: ShapedMetrics,
    permission: PermissionPosture,
    model_candidates: &[String],
    on_turn_accepted: Option<&dyn Fn()>,
    mut emit: impl FnMut(&str),
) -> Result<AcpRunResult> {
    let mut wire = Wire::spawn(program, args, cwd, permission)?;
    let mut next_id = INITIALIZE_ID;

    let init_id = next_id;
    next_id += 1;
    wire.send_or_eof(
        init_id,
        "initialize",
        &json!({
            "jsonrpc": "2.0",
            "id": init_id,
            "method": "initialize",
            "params": {
                "protocolVersion": ACP_PROTOCOL_VERSION,
                "clientCapabilities": {},
                "clientInfo": {
                    "name": ACP_CLIENT_NAME,
                    "version": ACP_CLIENT_VERSION,
                },
            },
        }),
    )?;
    let init_response = wire.expect_response(init_id, "initialize")?;
    let mcp_caps = extract_mcp_capabilities(&init_response);
    let mcp_servers = discover_acp_mcp_servers(cwd, mcp_caps);

    let abs_cwd = absolute(cwd)?;
    let new_id = next_id;
    next_id += 1;
    wire.send_or_eof(
        new_id,
        "session/new",
        &json!({
            "jsonrpc": "2.0",
            "id": new_id,
            "method": "session/new",
            "params": {
                "cwd": abs_cwd,
                "mcpServers": mcp_servers,
            },
        }),
    )?;
    let session_response = wire.expect_response(new_id, "session/new")?;
    let session_id = extract_session_id(&session_response).ok_or_else(|| {
        RuntimeError::Adapter("ACP session/new response has no result.sessionId".into())
    })?;

    for candidate in model_candidates {
        let set_model_id = next_id;
        next_id += 1;
        if wire.try_set_model(set_model_id, &session_id, candidate)? {
            break;
        }
    }

    let prompt_id = next_id;
    let prompt_blocks = build_acp_prompt_blocks(prompt, images);
    wire.send_or_eof(
        prompt_id,
        "session/prompt",
        &json!({
            "jsonrpc": "2.0",
            "id": prompt_id,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id,
                "prompt": prompt_blocks,
            },
        }),
    )?;
    if let Some(hook) = on_turn_accepted {
        hook();
    }
    // Forward updates while the one-shot child is alive. Keep the final
    // assistant text separate from the transport events used by the monitor.
    let mut active = HashMap::new();
    let prompt_response = wire.expect_response_streaming(prompt_id, "session/prompt", |params| {
        if extract_session_update_error(params).is_some() {
            return;
        }
        if let Some(update) = params.get("update") {
            let kind = update["sessionUpdate"].as_str();
            if matches!(kind, Some("tool_call" | "tool_call_update")) {
                let id = tool_call_id(update, params);
                let name = tool_field(update, params, "name").or_else(|| tool_field(update, params, "kind")).unwrap_or_else(|| "tool".into());
                if kind == Some("tool_call") {
                    if let Some(key) = &id { active.insert(key.clone(), name.clone()); }
                    emit(&json!({"type":"tool_execution_start","name":name,"title":tool_field(update, params, "title")}).to_string());
                }
                if let Some(ok) = tool_terminal_status(update) {
                    let name = id.and_then(|key| active.remove(&key)).unwrap_or(name);
                    emit(&json!({"type":"tool_execution_end","name":name,"is_error":!ok}).to_string());
                }
                return;
            }
        }
        if let Some(text) = extract_update_text(params) {
            if detect_acp_executor_error(&text).is_none() {
                emit(&json!({"type":"delta","text":text}).to_string());
            }
        }
    })?;

    // Most ACP agents stream every token as `session/update`; a few return the
    // final text only in the response. Prefer what was streamed, then fall
    // back to the response.
    if let Some(result) = prompt_response.get("result") {
        if wire.text.is_empty() && wire.turn_error.is_none() {
            if let Some(text) = extract_final_text(result) {
                if let Some(exec_err) = detect_acp_executor_error(&text) {
                    wire.turn_error = Some(exec_err);
                } else {
                    emit(&json!({"type":"delta","text":text}).to_string());
                    wire.text = text;
                }
            }
        }
        if wire.turn_error.is_none() {
            wire.turn_error = extract_prompt_result_error(result);
        }
    }
    if wire.turn_error.is_none() {
        wire.turn_error = detect_acp_executor_error(&wire.text);
    }

    wire.close_stdin();
    let status = wire.wait()?;
    let stderr = wire.finish_stderr();

    if let Some(err) = wire.turn_error {
        return Err(RuntimeError::Adapter(err));
    }

    Ok(AcpRunResult {
        request_id: request_id.to_string(),
        session_id,
        text: wire.text,
        raw_events: wire.raw_events,
        status_code: status.code(),
        stderr,
        metrics,
    })
}

/// Spawn an ACP agent (for example `agy acp`), complete `initialize`, and
/// invoke the ACP `logout` JSON-RPC method so the user can sign out cleanly
/// without leaving Morpheus.
pub fn run_acp_logout(program: &str, args: &[String], cwd: &Path) -> Result<()> {
    let mut wire = Wire::spawn(program, args, cwd, PermissionPosture::Ask)?;

    wire.send_or_eof(
        INITIALIZE_ID,
        "initialize",
        &json!({
            "jsonrpc": "2.0",
            "id": INITIALIZE_ID,
            "method": "initialize",
            "params": {
                "protocolVersion": ACP_PROTOCOL_VERSION,
                "clientCapabilities": {},
                "clientInfo": {
                    "name": ACP_CLIENT_NAME,
                    "version": ACP_CLIENT_VERSION,
                },
            },
        }),
    )?;
    wire.expect_response(INITIALIZE_ID, "initialize")?;

    wire.send_or_eof(
        2,
        "logout",
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "logout",
            "params": {},
        }),
    )?;
    wire.expect_response(2, "logout")?;

    wire.close_stdin();
    let _ = wire.wait();
    let _ = wire.finish_stderr();
    Ok(())
}

/// Thread-safe handle for cancelling an in-flight [`AcpSession`] turn without
/// blocking on the session's stdout reader.
#[derive(Clone)]
pub struct AcpCancelHandle {
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    session_id: String,
    child_pid: u32,
    exited: Arc<AtomicBool>,
}

impl AcpCancelHandle {
    /// Send an ACP `session/cancel` JSON-RPC notification so the agent aborts
    /// the current turn cleanly while keeping the warm session alive.
    pub fn cancel(&self) -> bool {
        if self.session_id.is_empty() {
            return false;
        }
        let Ok(mut guard) = self.stdin.lock() else {
            return false;
        };
        let Some(stdin) = guard.as_mut() else {
            return false;
        };
        write_message(
            stdin,
            &json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": {
                    "sessionId": self.session_id,
                },
            }),
        )
        .is_ok()
    }

    /// Close stdin and terminate the underlying child process if it ignored
    /// `session/cancel` so any blocked reader unblocks immediately.
    pub fn terminate(&self) {
        if let Ok(mut guard) = self.stdin.lock() {
            guard.take();
        }
        // Guard against PID reuse: never signal after the child was already reaped.
        if self.exited.load(Ordering::Acquire) {
            return;
        }
        #[cfg(unix)]
        {
            let pgid = self.child_pid as libc::pid_t;
            if pgid > 0 {
                // SAFETY: ACP children are spawned in their own process group
                // (`process_group(0)`), and `self.exited` guards against PID reuse.
                let _ = unsafe { libc::kill(-pgid, libc::SIGTERM) };
            }
        }
    }
}

/// Result of opening a saved conversation on an ACP connection.
#[derive(Debug, PartialEq, Eq)]
pub enum AcpResume {
    Loaded,
    Unsupported,
    Failed(String),
}

/// A persistent, multi-turn ACP client.
///
/// [`AcpSession::spawn`] starts the agent once and performs the
/// `initialize` / `session/new` handshake. Every subsequent
/// [`AcpSession::prompt_streaming`] turn reuses the same child process and
/// session id, so there is no cold-spawn latency after turn one.
///
/// stderr is drained on a background thread into shared memory, so an agent
/// that logs heavily can never fill the pipe buffer and deadlock the session.
pub struct AcpSession {
    child: Child,
    reader: BufReader<ChildStdout>,
    line_buf: Vec<u8>,
    /// `None` once stdin is intentionally closed (including from [`Drop`]).
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    exited: Arc<AtomicBool>,
    observed_exit: Option<(Option<ExitStatus>, bool)>,
    session_id: String,
    next_id: u64,
    stderr: StderrDrain,
    permission_requests: usize,
    supports_images: bool,
    supports_load_session: bool,
    mcp_capabilities: AcpMcpCapabilities,
}

impl AcpSession {
    /// Spawn an ACP agent and complete the handshake: `initialize` with id 1,
    /// then `session/new` with id 2. The first prompt uses id 3.
    pub fn spawn(program: &str, args: &[String], cwd: &Path) -> Result<Self> {
        let mut session = Self::initialize(program, args, cwd)?;
        session.new_session(cwd)?;
        Ok(session)
    }

    /// Try loading before creating a new session so a native resume leaves
    /// no empty conversation in the agent's store.
    pub fn spawn_resuming(
        program: &str,
        args: &[String],
        cwd: &Path,
        session_id: &str,
    ) -> Result<(Self, AcpResume)> {
        let mut session = Self::initialize(program, args, cwd)?;
        let outcome = session.resume_or_new(session_id, cwd)?;
        Ok((session, outcome))
    }

    fn initialize(program: &str, args: &[String], cwd: &Path) -> Result<Self> {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::adapters::strip_herdr_env(&mut command);
        crate::hooks::spawn_in_own_process_group(&mut command);
        let mut child = spawn_with_etxtbsy_retry(command, program)?;

        let (stdin, stdout, stderr) =
            match (child.stdin.take(), child.stdout.take(), child.stderr.take()) {
                (Some(stdin), Some(stdout), Some(stderr)) => (stdin, stdout, stderr),
                _ => {
                    // Never leave a spawned child behind if its pipes could not
                    // be taken over.
                    let _ = crate::hooks::kill_process_tree(&mut child);
                    return Err(RuntimeError::Adapter(
                        "ACP child is missing a stdio pipe".into(),
                    ));
                }
            };

        // Drain stderr concurrently into a bounded ring tail so a chatty
        // long-running warm agent can neither deadlock the pipe nor leak RAM.
        let stderr_drain = StderrDrain::spawn(stderr);

        let mut session = Self {
            child,
            reader: BufReader::with_capacity(32 * 1024, stdout),
            line_buf: Vec::with_capacity(4096),
            stdin: Arc::new(Mutex::new(Some(stdin))),
            exited: Arc::new(AtomicBool::new(false)),
            observed_exit: None,
            session_id: String::new(),
            next_id: SESSION_NEW_ID,
            stderr: stderr_drain,
            permission_requests: 0,
            supports_images: false,
            supports_load_session: false,
            mcp_capabilities: AcpMcpCapabilities::default(),
        };

        session.send_or_eof(
            INITIALIZE_ID,
            "initialize",
            &json!({
                "jsonrpc": "2.0",
                "id": INITIALIZE_ID,
                "method": "initialize",
                "params": {
                    "protocolVersion": ACP_PROTOCOL_VERSION,
                    "clientCapabilities": {},
                    "clientInfo": {
                        "name": ACP_CLIENT_NAME,
                        "version": ACP_CLIENT_VERSION,
                    },
                },
            }),
        )?;
        let init_response = session.expect_response(INITIALIZE_ID, "initialize")?;
        session.supports_images = extract_supports_images(&init_response);
        session.supports_load_session = extract_supports_load_session(&init_response);
        session.mcp_capabilities = extract_mcp_capabilities(&init_response);
        Ok(session)
    }

    fn new_session(&mut self, cwd: &Path) -> Result<()> {
        let abs_cwd = absolute(cwd)?;
        let mcp_servers = discover_acp_mcp_servers(cwd, self.mcp_capabilities);
        let id = self.next_id;
        self.next_id += 1;
        self.send_or_eof(
            id,
            "session/new",
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/new",
                "params": {
                    "cwd": abs_cwd,
                    "mcpServers": mcp_servers,
                },
            }),
        )?;
        let response = self.expect_response(id, "session/new")?;
        self.session_id = extract_session_id(&response).ok_or_else(|| {
            RuntimeError::Adapter("ACP session/new response has no result.sessionId".into())
        })?;
        Ok(())
    }

    /// On a warm connection the current session may belong to another tab.
    /// Always allocate a fresh destination before accepting a handoff.
    pub fn resume_or_new(&mut self, session_id: &str, cwd: &Path) -> Result<AcpResume> {
        let outcome = match self.load_session(session_id, cwd) {
            Ok(true) => return Ok(AcpResume::Loaded),
            Ok(false) => AcpResume::Unsupported,
            Err(RuntimeError::Adapter(message)) => AcpResume::Failed(message),
            Err(err) => AcpResume::Failed(format!("session/load failed ({err})")),
        };
        if let Err(err) = self.new_session(cwd) {
            let reason = match outcome {
                AcpResume::Failed(message) => message,
                _ => "server does not advertise loadSession".into(),
            };
            return Err(RuntimeError::Adapter(format!(
                "{reason} · session/new failed ({err})"
            )));
        }
        Ok(outcome)
    }

    /// Run one prompt turn on the live session, invoking `on_chunk` for each
    /// streaming `session/update` text chunk as it arrives. Returns the full
    /// assembled assistant text.
    ///
    /// This is a thin wrapper over [`Self::prompt_events`]: only
    /// [`AcpEvent::Text`] chunks are forwarded, so thoughts and tool activity
    /// stay invisible to chunk-oriented callers.
    ///
    /// Permission requests are answered with a cancelled outcome so a headless
    /// caller never hangs waiting for an operator that is not there.
    pub fn prompt_streaming<F>(&mut self, prompt: &str, mut on_chunk: F) -> Result<String>
    where
        F: FnMut(&str),
    {
        self.prompt_events(prompt, |event| {
            if let AcpEvent::Text(chunk) = event {
                on_chunk(&chunk);
            }
        })
    }

    /// Whether the ACP agent advertised `promptCapabilities.image == true` during `initialize`.
    pub fn supports_images(&self) -> bool {
        self.supports_images
    }

    /// Whether the ACP agent advertised `agentCapabilities.loadSession == true`
    /// during `initialize`.
    pub fn supports_load_session(&self) -> bool {
        self.supports_load_session
    }

    /// Reload an existing ACP session natively via `session/load`.
    ///
    /// Returns `Ok(true)` when the agent accepted `session/load` and the active
    /// session id is now `session_id`. Returns `Ok(false)` when the agent did
    /// not advertise `loadSession`, letting the caller fall back to a sealed
    /// handoff packet without error.
    pub fn load_session(&mut self, session_id: &str, cwd: &Path) -> Result<bool> {
        if session_id.trim().is_empty() {
            return Err(RuntimeError::Adapter(
                "missing native ACP session id".into(),
            ));
        }
        if !self.supports_load_session {
            return Ok(false);
        }
        let abs_cwd = absolute(cwd)?;
        let mcp_servers = discover_acp_mcp_servers(cwd, self.mcp_capabilities);
        let id = self.next_id;
        self.next_id += 1;
        self.send_or_eof(
            id,
            "session/load",
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/load",
                "params": {
                    "sessionId": session_id,
                    "cwd": abs_cwd,
                    "mcpServers": mcp_servers,
                },
            }),
        )?;
        let response = self.expect_response(id, "session/load")?;
        // A load result can be empty. A malformed reply or a different
        // session id must never be reported as a successful attachment.
        let result = &response["result"];
        if !result.is_object()
            || ["sessionId", "session_id"].iter().any(|key| {
                result
                    .get(key)
                    .is_some_and(|id| id.as_str() != Some(session_id))
            })
        {
            return Err(RuntimeError::Adapter(
                "invalid ACP session/load result".into(),
            ));
        }
        self.session_id = session_id.to_string();
        Ok(true)
    }

    /// Obtain a thread-safe cancellation handle that can send `session/cancel`
    /// while a prompt turn is in flight.
    pub fn cancel_handle(&self) -> AcpCancelHandle {
        AcpCancelHandle {
            stdin: Arc::clone(&self.stdin),
            session_id: self.session_id.clone(),
            child_pid: self.child.id(),
            exited: Arc::clone(&self.exited),
        }
    }

    /// Run one prompt turn on the live session, invoking `on_event` for every
    /// structured live event as it arrives: assistant text, agent thoughts,
    /// and tool-call start/end markers.
    ///
    /// Returns the full assembled assistant text: only [`AcpEvent::Text`]
    /// chunks are appended, so thoughts never leak into the reply.
    ///
    /// Permission requests are answered with a cancelled outcome so a headless
    /// caller never hangs waiting for an operator that is not there.
    pub fn prompt_events<F>(&mut self, prompt: &str, on_event: F) -> Result<String>
    where
        F: FnMut(AcpEvent),
    {
        self.prompt_events_with_images(prompt, &[], on_event)
    }

    /// Run one multimodal prompt turn on the live session, attaching ACP
    /// `{"type": "image", "data": ..., "mimeType": ...}` content blocks
    /// alongside the prompt text.
    ///
    /// Permission requests are answered with a cancelled outcome so a headless
    /// caller never hangs waiting for an operator that is not there. Interactive
    /// callers use [`Self::prompt_events_with_images_answering`] instead.
    pub fn prompt_events_with_images<F>(
        &mut self,
        prompt: &str,
        images: &[ImagePart],
        on_event: F,
    ) -> Result<String>
    where
        F: FnMut(AcpEvent),
    {
        self.prompt_events_with_images_answering(prompt, images, on_event, |_| {
            AcpPermissionAnswer::Cancelled
        })
    }

    /// Issue one bounded read-only recovery turn on this live session when an
    /// ACP agent halted with empty output right after a denied tool approval.
    pub fn recover_read_only_denial<F>(&mut self, on_event: F) -> Result<String>
    where
        F: FnMut(AcpEvent),
    {
        self.prompt_events_with_images_answering(
            ACP_READ_ONLY_DENIAL_RECOVERY_PROMPT,
            &[],
            on_event,
            |request| request.first_reject_answer(),
        )
    }

    /// Run one multimodal prompt turn while letting `answer_permission` decide
    /// every `session/request_permission` the agent raises — tool approvals and
    /// `ask` questions alike.
    ///
    /// `answer_permission` runs on the turn's own thread while the ACP prompt
    /// stays open, so it may block waiting for an operator (the TUI does).
    pub fn prompt_events_with_images_answering<F, A>(
        &mut self,
        prompt: &str,
        images: &[ImagePart],
        mut on_event: F,
        mut answer_permission: A,
    ) -> Result<String>
    where
        F: FnMut(AcpEvent),
        A: FnMut(AcpPermissionRequest) -> AcpPermissionAnswer,
    {
        let id = self.next_id;
        self.next_id += 1;
        self.permission_requests = 0;

        let blocks = build_acp_prompt_blocks(prompt, images);

        let session_id = self.session_id.clone();
        self.send_or_eof(
            id,
            "session/prompt",
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "session/prompt",
                "params": {
                    "sessionId": session_id,
                    "prompt": blocks,
                },
            }),
        )?;

        let mut text = String::new();
        let mut turn_error: Option<String> = None;
        let mut active_tools: HashMap<String, String> = HashMap::new();
        loop {
            let Some(event) = self.next_event()? else {
                return Err(self.eof_error(id, "session/prompt"));
            };

            if response_id(&event) == Some(id) {
                if let Some(error) = event.get("error") {
                    return Err(RuntimeError::Adapter(format_acp_rpc_error(
                        "session/prompt",
                        error,
                    )));
                }
                if let Some(result) = event.get("result") {
                    // A few agents return the final text only in the response.
                    if text.is_empty() && turn_error.is_none() {
                        if let Some(final_text) = extract_final_text(result) {
                            if let Some(exec_err) = detect_acp_executor_error(&final_text) {
                                turn_error = Some(exec_err);
                            } else {
                                text = final_text;
                            }
                        }
                    }
                    if turn_error.is_none() {
                        turn_error = extract_prompt_result_error(result);
                    }
                }
                if turn_error.is_none() {
                    turn_error = detect_acp_executor_error(&text);
                }
                if let Some(err) = turn_error {
                    return Err(RuntimeError::Adapter(err));
                }
                return Ok(text);
            }

            let Some(method_name) = event.get("method").and_then(Value::as_str) else {
                continue;
            };
            if event.get("id").is_some() {
                self.answer_server_request_with(&event, method_name, Some(&mut answer_permission))?;
            } else if method_name == "session/update" {
                let Some(params) = event.get("params") else {
                    continue;
                };
                if let Some(err) = extract_session_update_error(params) {
                    if turn_error.is_none() {
                        turn_error = Some(err);
                    }
                    continue;
                }
                if let Some(update) = params.get("update") {
                    match update.get("sessionUpdate").and_then(Value::as_str) {
                        Some("agent_thought_chunk") => {
                            if let Some(chunk) = update_text(update) {
                                on_event(AcpEvent::Thought(chunk));
                            }
                            continue;
                        }
                        Some("tool_call") => {
                            let call_id = tool_call_id(update, params);
                            let name = tool_field(update, params, "name")
                                .or_else(|| tool_field(update, params, "kind"))
                                .unwrap_or_else(|| "tool".to_string());
                            let title = tool_display_title(update, params, &name);
                            let terminal_ok = tool_terminal_status(update);
                            let already_started = call_id
                                .as_deref()
                                .is_some_and(|cid| active_tools.contains_key(cid));
                            if !already_started {
                                if let Some(cid) = call_id.clone() {
                                    active_tools.insert(cid, name.clone());
                                }
                                on_event(AcpEvent::ToolStart {
                                    name: name.clone(),
                                    title,
                                });
                            }
                            if let Some(ok) = terminal_ok {
                                let resolved = call_id
                                    .as_deref()
                                    .and_then(|cid| active_tools.remove(cid))
                                    .unwrap_or(name);
                                on_event(AcpEvent::ToolEnd { name: resolved, ok });
                            }
                            continue;
                        }
                        Some("tool_call_update") => {
                            if let Some(ok) = tool_terminal_status(update) {
                                let call_id = tool_call_id(update, params);
                                let name = call_id
                                    .as_deref()
                                    .and_then(|cid| active_tools.remove(cid))
                                    .or_else(|| tool_field(update, params, "name"))
                                    .or_else(|| tool_field(update, params, "kind"))
                                    .unwrap_or_else(|| "tool".to_string());
                                on_event(AcpEvent::ToolEnd { name, ok });
                            }
                            continue;
                        }
                        Some("available_commands_update") => {
                            if let Some(commands) =
                                update.get("availableCommands").and_then(Value::as_array)
                            {
                                let cmds: Vec<(String, String)> = commands
                                    .iter()
                                    .filter_map(|command| {
                                        let name = command
                                            .get("name")
                                            .and_then(Value::as_str)?
                                            .trim()
                                            .trim_start_matches('/')
                                            .trim();
                                        if name.is_empty() {
                                            return None;
                                        }
                                        let description = command
                                            .get("description")
                                            .and_then(Value::as_str)
                                            .unwrap_or("")
                                            .to_string();
                                        Some((name.to_string(), description))
                                    })
                                    .collect();
                                if !cmds.is_empty() {
                                    on_event(AcpEvent::Commands(cmds));
                                }
                            }
                            continue;
                        }
                        Some("agent_message_chunk") => {}
                        // Every other documented kind (plan, usage_update,
                        // session_info_update, user_message_chunk, …) is not
                        // assistant output. Some agents mirror the whole
                        // message into those updates; appending it would
                        // re-stream the reply from the top.
                        Some(_) => continue,
                        // Legacy agents omit the kind and carry the text in
                        // `update.content` or `params.delta.text`.
                        None => {}
                    }
                }
                if let Some(chunk) = extract_update_text(params) {
                    if let Some(exec_err) = detect_acp_executor_error(&chunk) {
                        if turn_error.is_none() {
                            turn_error = Some(exec_err);
                        }
                        continue;
                    }
                    append_acp_text(&mut text, chunk, &mut on_event);
                }
            }
        }
    }

    /// Best-effort model switch for the live session.
    ///
    /// Sends the standard ACP `session/set_model` request and reads until its
    /// response arrives. Returns `true` when the agent acknowledged the switch,
    /// and `false` when it returned a JSON-RPC error (for example
    /// method-not-found). A failure is never fatal: the session stays warm and
    /// subsequent [`Self::prompt_streaming`] turns keep working.
    pub fn set_model(&mut self, model: &str) -> bool {
        self.try_set_model(model).unwrap_or(false)
    }

    /// Best-effort model switch for the live session that distinguishes a
    /// JSON-RPC rejection (`Ok(false)`) from a transport failure or stdout EOF
    /// (`Err`), surfacing exit status and stderr if the child died.
    pub fn try_set_model(&mut self, model: &str) -> Result<bool> {
        let id = self.next_id;
        self.next_id += 1;
        let session_id = self.session_id.clone();
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/set_model",
            "params": {
                "sessionId": session_id,
                "modelId": model,
            },
        });
        self.send_or_eof(id, "session/set_model", &message)?;

        loop {
            let Some(event) = self.next_event()? else {
                return Err(self.eof_error(id, "session/set_model"));
            };
            if response_id(&event) == Some(id) {
                return Ok(event.get("result").is_some() && event.get("error").is_none());
            }
            // Answer any server-to-client request so the agent cannot
            // stall waiting on us.
            if let Some(method_name) = event.get("method").and_then(Value::as_str) {
                if event.get("id").is_some() {
                    self.answer_server_request(&event, method_name)?;
                }
            }
        }
    }

    /// The ACP session id established by `session/new` or `session/load`.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Whether the child process is still running.
    pub fn is_alive(&mut self) -> bool {
        if self.exited.load(Ordering::Acquire) {
            return false;
        }
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                self.observed_exit = Some((Some(status), false));
                self.exited.store(true, Ordering::Release);
                false
            }
            Err(_) => {
                self.exited.store(true, Ordering::Release);
                false
            }
        }
    }

    /// A snapshot of everything drained from the child's stderr so far.
    pub fn stderr(&self) -> String {
        self.stderr.snapshot()
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let mut guard = self
            .stdin
            .lock()
            .map_err(|_| RuntimeError::Adapter("ACP stdin mutex poisoned".into()))?;
        let stdin = guard
            .as_mut()
            .ok_or_else(|| RuntimeError::Adapter("ACP stdin is closed".into()))?;
        write_message(stdin, message)
    }

    fn send_or_eof(&mut self, id: u64, method: &str, message: &Value) -> Result<()> {
        match self.send(message) {
            Ok(()) => Ok(()),
            Err(err)
                if is_broken_pipe(&err)
                    || (self.exited.load(Ordering::Acquire)
                        && matches!(&err, RuntimeError::Adapter(msg) if msg == "ACP stdin is closed")) =>
            {
                Err(self.eof_error(id, method))
            }
            Err(err) => Err(err),
        }
    }

    fn eof_error(&mut self, id: u64, method: &str) -> RuntimeError {
        if let Ok(mut guard) = self.stdin.lock() {
            guard.take();
        }
        let (status, killed) = if let Some(observed) = self.observed_exit {
            observed
        } else if self.exited.load(Ordering::Acquire) {
            (self.child.try_wait().ok().flatten(), false)
        } else {
            let observed = wait_briefly_or_kill(&mut self.child);
            self.observed_exit = Some(observed);
            self.exited.store(true, Ordering::Release);
            observed
        };
        let stderr = self.stderr.flush_bounded(EOF_STDERR_FLUSH_WAIT);
        RuntimeError::Adapter(format_eof_error(method, id, status, killed, &stderr))
    }

    fn next_event(&mut self) -> Result<Option<Value>> {
        read_json_event_buf(&mut self.reader, &mut self.line_buf)
    }

    /// Read until the response whose `id` matches, answering any server-to-
    /// client request on the way.
    fn expect_response(&mut self, id: u64, method: &str) -> Result<Value> {
        loop {
            let Some(event) = self.next_event()? else {
                return Err(self.eof_error(id, method));
            };

            if response_id(&event) == Some(id) {
                if let Some(error) = event.get("error") {
                    return Err(RuntimeError::Adapter(format_acp_rpc_error(method, error)));
                }
                return Ok(event);
            }

            let Some(method_name) = event.get("method").and_then(Value::as_str) else {
                continue;
            };
            if event.get("id").is_some() {
                self.answer_server_request(&event, method_name)?;
            }
        }
    }

    fn answer_server_request(&mut self, event: &Value, method: &str) -> Result<()> {
        self.answer_server_request_with(event, method, None)
    }

    fn answer_server_request_with(
        &mut self,
        event: &Value,
        method: &str,
        answer_permission: Option<&mut dyn FnMut(AcpPermissionRequest) -> AcpPermissionAnswer>,
    ) -> Result<()> {
        let mut guard = self
            .stdin
            .lock()
            .map_err(|_| RuntimeError::Adapter("ACP stdin mutex poisoned".into()))?;
        let stdin = guard
            .as_mut()
            .ok_or_else(|| RuntimeError::Adapter("ACP stdin is closed".into()))?;
        answer_server_request(
            stdin,
            &mut self.permission_requests,
            event,
            method,
            answer_permission,
        )
    }
}

impl Drop for AcpSession {
    fn drop(&mut self) {
        // Close stdin first: a well-behaved agent sees EOF and exits cleanly.
        if let Ok(mut guard) = self.stdin.lock() {
            guard.take();
        }

        if !self.exited.load(Ordering::Acquire) {
            let observed = wait_briefly_or_kill(&mut self.child);
            self.observed_exit = Some(observed);
            self.exited.store(true, Ordering::Release);
        }

        let _ = self.stderr.flush_bounded(EOF_STDERR_FLUSH_WAIT);
    }
}

/// Write one JSON object followed by a newline in a single syscall, then flush.
fn write_message(stdin: &mut ChildStdin, message: &Value) -> Result<()> {
    let mut payload = serde_json::to_vec(message)?;
    payload.push(b'\n');
    stdin.write_all(&payload)?;
    stdin.flush()?;
    Ok(())
}

/// Read the next parsed JSON-RPC message using a reusable byte buffer,
/// skipping blank, non-UTF-8, and non-JSON lines.
fn read_json_event_buf(
    reader: &mut BufReader<ChildStdout>,
    buf: &mut Vec<u8>,
) -> Result<Option<Value>> {
    loop {
        buf.clear();
        let read = reader.read_until(b'\n', buf)?;
        if read == 0 {
            return Ok(None);
        }
        let line = String::from_utf8_lossy(buf);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(trimmed) {
            Ok(value) => return Ok(Some(value)),
            Err(_) => continue,
        }
    }
}

fn read_json_event(reader: &mut BufReader<ChildStdout>) -> Result<Option<Value>> {
    let mut buf = Vec::with_capacity(4096);
    read_json_event_buf(reader, &mut buf)
}

/// Answer a server-to-client JSON-RPC request. Permission requests go to
/// `answer_permission` when a resolver is installed, and are otherwise refused
/// with the ACP `cancelled` outcome; unknown methods get a JSON-RPC error so the
/// agent can continue instead of hanging.
fn answer_server_request(
    stdin: &mut ChildStdin,
    permission_requests: &mut usize,
    event: &Value,
    method: &str,
    answer_permission: Option<&mut dyn FnMut(AcpPermissionRequest) -> AcpPermissionAnswer>,
) -> Result<()> {
    let id = event.get("id").cloned().unwrap_or(Value::Null);
    match method {
        "session/request_permission" => {
            *permission_requests += 1;
            if *permission_requests > MAX_PERMISSION_REQUESTS {
                return Err(RuntimeError::Adapter(format!(
                    "ACP agent exceeded {MAX_PERMISSION_REQUESTS} permission requests"
                )));
            }
            let request = parse_permission_request(event);
            let answer = match answer_permission {
                Some(resolve) => resolve(request),
                // Headless Morpheus never auto-approves a tool. Cancelling is
                // the ACP-defined refusal outcome; the agent decides whether to
                // continue without the tool or end the turn.
                None => AcpPermissionAnswer::Cancelled,
            };
            write_message(
                stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": permission_outcome(&answer),
                }),
            )
        }
        other => write_message(
            stdin,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("method not supported by morpheus: {other}"),
                },
            }),
        ),
    }
}

fn permission_outcome(answer: &AcpPermissionAnswer) -> Value {
    match answer {
        AcpPermissionAnswer::Selected(option_id) => json!({
            "outcome": {"outcome": "selected", "optionId": option_id},
        }),
        AcpPermissionAnswer::Cancelled => json!({
            "outcome": {"outcome": "cancelled"},
        }),
    }
}

/// Parse the `session/request_permission` payload into the small shape the TUI
/// renders. Agents have shipped slightly different nesting over time, so the
/// parser accepts the fields on `params.toolCall` first and falls back to
/// `params`.
fn parse_permission_request(event: &Value) -> AcpPermissionRequest {
    let params = event.get("params").unwrap_or(&Value::Null);
    let tool_call = params.get("toolCall").unwrap_or(params);
    let field = |source: &Value, key: &str| {
        source
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let title = field(tool_call, "title")
        .or_else(|| field(params, "title"))
        .unwrap_or_else(|| "permission requested".to_string());
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(|option| {
                    let option_id = field(option, "optionId")?;
                    Some(AcpPermissionOption {
                        name: field(option, "name").unwrap_or_else(|| option_id.clone()),
                        kind: field(option, "kind"),
                        option_id,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    AcpPermissionRequest {
        title,
        tool_name: field(tool_call, "name").or_else(|| field(params, "toolName")),
        tool_kind: field(tool_call, "kind"),
        options,
    }
}

fn absolute(cwd: &Path) -> Result<String> {
    let path = if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        std::env::current_dir()?.join(cwd)
    };
    Ok(path.to_string_lossy().into_owned())
}

fn is_broken_pipe(err: &RuntimeError) -> bool {
    matches!(err, RuntimeError::Io(io_err) if io_err.kind() == std::io::ErrorKind::BrokenPipe)
}

fn append_bounded_stderr(sink: &Arc<Mutex<String>>, chunk: &str) {
    if chunk.is_empty() {
        return;
    }
    if let Ok(mut text) = sink.lock() {
        text.push_str(chunk);
        if text.len() > MAX_STDERR_BYTES {
            let mut cut = text.len().saturating_sub(MAX_STDERR_BYTES * 3 / 4);
            while cut < text.len() && !text.is_char_boundary(cut) {
                cut += 1;
            }
            text.drain(..cut);
        }
    }
}

/// Bounded background stderr drainer that can flush briefly on shutdown or EOF
/// without ever hanging if a grandchild process inherited the stderr pipe.
struct StderrDrain {
    text: Arc<Mutex<String>>,
    done: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
    detached: bool,
}

impl StderrDrain {
    fn spawn(mut stderr: ChildStderr) -> Self {
        let text = Arc::new(Mutex::new(String::new()));
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let sink = Arc::clone(&text);
        let done_flag = Arc::clone(&done);
        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut pending = Vec::new();
            loop {
                match stderr.read(&mut buf) {
                    Ok(0) => {
                        if !pending.is_empty() {
                            let tail = String::from_utf8_lossy(&pending);
                            append_bounded_stderr(&sink, &tail);
                        }
                        break;
                    }
                    Ok(n) => {
                        pending.extend_from_slice(&buf[..n]);
                        loop {
                            match std::str::from_utf8(&pending) {
                                Ok(valid) => {
                                    append_bounded_stderr(&sink, valid);
                                    pending.clear();
                                    break;
                                }
                                Err(err) => {
                                    let valid_up_to = err.valid_up_to();
                                    if valid_up_to > 0 {
                                        if let Some(prefix) = pending.get(..valid_up_to) {
                                            if let Ok(valid) = std::str::from_utf8(prefix) {
                                                append_bounded_stderr(&sink, valid);
                                            }
                                        }
                                    }
                                    if let Some(error_len) = err.error_len() {
                                        append_bounded_stderr(&sink, "\u{FFFD}");
                                        let drain_end = valid_up_to
                                            .saturating_add(error_len)
                                            .min(pending.len());
                                        pending.drain(..drain_end);
                                    } else {
                                        pending.drain(..valid_up_to.min(pending.len()));
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    Err(_) => {
                        if !pending.is_empty() {
                            let tail = String::from_utf8_lossy(&pending);
                            append_bounded_stderr(&sink, &tail);
                        }
                        break;
                    }
                }
            }
            let (lock, cvar) = &*done_flag;
            let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
            *finished = true;
            cvar.notify_all();
        });
        Self {
            text,
            done,
            handle: Some(handle),
            detached: false,
        }
    }

    fn snapshot(&self) -> String {
        self.text
            .lock()
            .map(|text| text.clone())
            .unwrap_or_default()
    }

    fn flush_bounded(&mut self, timeout: Duration) -> String {
        if self.handle.is_some() && !self.detached {
            let (lock, cvar) = &*self.done;
            let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            let finished = if *guard {
                true
            } else {
                let (guard, _) = cvar
                    .wait_timeout_while(guard, timeout, |done| !*done)
                    .unwrap_or_else(|e| e.into_inner());
                *guard
            };
            if finished {
                if let Some(handle) = self.handle.take() {
                    let _ = handle.join();
                }
            } else {
                self.detached = true;
            }
        }
        self.snapshot()
    }
}

impl Drop for StderrDrain {
    fn drop(&mut self) {
        let _ = self.flush_bounded(EOF_STDERR_FLUSH_WAIT);
    }
}

/// Poll `child.try_wait()` briefly to observe the child's real exit code or
/// Unix signal, killing and reaping it only if it is still running after the
/// bounded poll window.
fn wait_briefly_or_kill(child: &mut Child) -> (Option<ExitStatus>, bool) {
    let child_pid = child.id();
    for attempt in 0..=EOF_EXIT_POLL_ATTEMPTS {
        match child.try_wait() {
            Ok(Some(status)) => {
                crate::hooks::terminate_process_group(child_pid);
                return (Some(status), false);
            }
            Ok(None) => {
                if attempt < EOF_EXIT_POLL_ATTEMPTS {
                    std::thread::sleep(EOF_EXIT_POLL_STEP);
                }
            }
            Err(_) => return (None, false),
        }
    }
    let _ = crate::hooks::kill_process_tree(child);
    (None, true)
}

fn format_exit_status(status: Option<ExitStatus>, killed: bool) -> Option<String> {
    if let Some(status) = status {
        if let Some(code) = status.code() {
            return Some(format!("exit code {code}"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(sig) = status.signal() {
                return Some(format!("signal {sig}"));
            }
        }
        return Some(format!("status {status}"));
    }
    if killed {
        return Some("still running; terminated".to_string());
    }
    None
}

fn bounded_stderr_excerpt(stderr: &str, max_bytes: usize) -> Option<String> {
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() <= max_bytes {
        return Some(trimmed.to_string());
    }
    let keep = max_bytes.saturating_sub(3);
    let mut start = trimmed.len().saturating_sub(keep);
    while start < trimmed.len() && !trimmed.is_char_boundary(start) {
        start += 1;
    }
    let tail = trimmed.get(start..).unwrap_or_default();
    Some(format!("...{tail}"))
}

fn format_eof_error(
    method: &str,
    id: u64,
    status: Option<ExitStatus>,
    killed: bool,
    stderr: &str,
) -> String {
    let mut msg = format!("ACP agent closed stdout before responding to {method} (id {id})");
    if let Some(detail) = format_exit_status(status, killed) {
        msg.push_str(&format!(" ({detail})"));
    }
    if let Some(excerpt) = bounded_stderr_excerpt(stderr, MAX_EOF_STDERR_EXCERPT_BYTES) {
        msg.push_str(&format!("; stderr: {excerpt}"));
    }
    msg
}

fn extract_session_id(response: &Value) -> Option<String> {
    let result = response.get("result")?;
    for key in ["sessionId", "session_id"] {
        if let Some(id) = result.get(key).and_then(Value::as_str) {
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
    }
    None
}

fn extract_supports_images(response: &Value) -> bool {
    let Some(result) = response.get("result") else {
        return false;
    };
    let caps = result
        .get("agentCapabilities")
        .or_else(|| result.get("agent_capabilities"));
    let Some(caps) = caps else {
        return false;
    };
    let prompt_caps = caps
        .get("promptCapabilities")
        .or_else(|| caps.get("prompt_capabilities"));
    prompt_caps
        .and_then(|pc| pc.get("image"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn extract_supports_load_session(response: &Value) -> bool {
    let Some(result) = response.get("result") else {
        return false;
    };
    let caps = result
        .get("agentCapabilities")
        .or_else(|| result.get("agent_capabilities"));
    caps.and_then(|c| c.get("loadSession").or_else(|| c.get("load_session")))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct AcpMcpCapabilities {
    http: Option<bool>,
    sse: Option<bool>,
}

impl AcpMcpCapabilities {
    fn allows_transport(self, transport: crate::mcp::McpTransport) -> bool {
        match transport {
            crate::mcp::McpTransport::Stdio => true,
            crate::mcp::McpTransport::Http => self.http.unwrap_or(true),
            crate::mcp::McpTransport::Sse => self.sse.unwrap_or(true),
        }
    }
}

fn extract_mcp_capabilities(response: &Value) -> AcpMcpCapabilities {
    let Some(result) = response.get("result") else {
        return AcpMcpCapabilities::default();
    };
    let caps = result
        .get("agentCapabilities")
        .or_else(|| result.get("agent_capabilities"));
    let Some(mcp_caps) = caps.and_then(|c| {
        c.get("mcpCapabilities")
            .or_else(|| c.get("mcp_capabilities"))
    }) else {
        return AcpMcpCapabilities::default();
    };
    AcpMcpCapabilities {
        http: Some(
            mcp_caps
                .get("http")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
        sse: Some(
            mcp_caps
                .get("sse")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
    }
}

/// Convert one enabled, reachable [`crate::mcp::McpServer`] into the ACP v1
/// `McpServer` JSON object expected by `session/new` and `session/load`.
///
/// Per the ACP specification:
/// - Stdio servers serialize as `{name, command, args, env: [{name, value}]}`.
/// - HTTP servers serialize as `{type: "http", name, url, headers: [{name, value}]}`.
/// - SSE servers serialize as `{type: "sse", name, url, headers: [{name, value}]}`.
pub fn acp_mcp_server_to_json(server: &crate::mcp::McpServer) -> Option<Value> {
    if !server.enabled || !server.is_reachable_definition() {
        return None;
    }
    let name = server.name.trim();
    if name.is_empty() {
        return None;
    }
    match server.effective_transport() {
        crate::mcp::McpTransport::Stdio => {
            let command = server.command.as_deref()?.trim();
            if command.is_empty() {
                return None;
            }
            let env: Vec<Value> = server
                .env
                .iter()
                .map(|(k, v)| json!({"name": k, "value": v}))
                .collect();
            Some(json!({
                "name": name,
                "command": command,
                "args": server.args,
                "env": env,
            }))
        }
        transport @ (crate::mcp::McpTransport::Http | crate::mcp::McpTransport::Sse) => {
            let url = server.url.as_deref()?.trim();
            if url.is_empty() {
                return None;
            }
            let headers: Vec<Value> = server
                .headers
                .iter()
                .map(|(k, v)| json!({"name": k, "value": v}))
                .collect();
            let kind = match transport {
                crate::mcp::McpTransport::Http => "http",
                crate::mcp::McpTransport::Sse => "sse",
                crate::mcp::McpTransport::Stdio => unreachable!(),
            };
            Some(json!({
                "type": kind,
                "name": name,
                "url": url,
                "headers": headers,
            }))
        }
    }
}

/// Convert every enabled, reachable server in `registry` into ACP `mcpServers`
/// entries.
pub fn acp_mcp_servers_from_registry(registry: &crate::mcp::McpRegistry) -> Vec<Value> {
    acp_mcp_servers_from_registry_with_caps(registry, AcpMcpCapabilities::default())
}

fn acp_mcp_servers_from_registry_with_caps(
    registry: &crate::mcp::McpRegistry,
    caps: AcpMcpCapabilities,
) -> Vec<Value> {
    registry
        .enabled()
        .filter(|server| caps.allows_transport(server.effective_transport()))
        .filter_map(acp_mcp_server_to_json)
        .collect()
}

fn discover_acp_mcp_servers(cwd: &Path, caps: AcpMcpCapabilities) -> Vec<Value> {
    let registry = crate::mcp::McpRegistry::discover_for(Some(cwd));
    acp_mcp_servers_from_registry_with_caps(&registry, caps)
}

fn build_acp_prompt_blocks(prompt: &str, images: &[ImagePart]) -> Vec<Value> {
    let mut blocks = Vec::with_capacity(images.len() + 1);
    if !prompt.is_empty() || images.is_empty() {
        blocks.push(json!({"type": "text", "text": prompt}));
    }
    for image in images {
        blocks.push(json!({
            "type": "image",
            "data": image.base64_data,
            "mimeType": image.media_type,
        }));
    }
    blocks
}

/// The text of one streaming update, across the shapes seen in the wild:
///
/// - `params.update.content.text` (the standard `agent_message_chunk`)
/// - `params.update.text`
/// - `params.delta.text`
/// - `params.text`
///
/// Non-message updates (for example `agent_thought_chunk`) are deliberately
/// excluded when they use the structured `sessionUpdate` shape.
fn extract_update_text(params: &Value) -> Option<String> {
    if let Some(update) = params.get("update") {
        let kind = update.get("sessionUpdate").and_then(Value::as_str);
        let is_message = kind.is_none() || kind == Some("agent_message_chunk");
        if is_message {
            if let Some(content) = update.get("content") {
                if let Some(text) = blocks_text(content) {
                    return Some(text);
                }
            }
            if let Some(text) = update.get("text").and_then(Value::as_str) {
                return Some(text.to_string());
            }
        }
    }
    if let Some(text) = params
        .get("delta")
        .and_then(|delta| delta.get("text"))
        .and_then(Value::as_str)
    {
        return Some(text.to_string());
    }
    if let Some(text) = params.get("text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    None
}

/// Append one streamed assistant chunk, tolerating agents that resend the
/// message as a cumulative snapshot instead of a delta.
///
/// A snapshot that repeats what was already collected contributes nothing; a
/// snapshot that extends it contributes only the new suffix. Without this, a
/// snapshot-style update makes the whole reply stream again from the top.
fn append_acp_text<F>(text: &mut String, chunk: String, on_event: &mut F)
where
    F: FnMut(AcpEvent),
{
    if chunk.is_empty() {
        return;
    }
    if !text.is_empty() {
        if chunk == *text {
            return;
        }
        // A chunk that starts with everything collected so far is a cumulative
        // snapshot. Emitting only the suffix assembles the same final text as
        // appending the whole chunk, without re-streaming the reply from the
        // top in the UI.
        if chunk.len() > text.len() && chunk.starts_with(text.as_str()) {
            let suffix = chunk[text.len()..].to_string();
            text.push_str(&suffix);
            on_event(AcpEvent::Text(suffix));
            return;
        }
    }
    text.push_str(&chunk);
    on_event(AcpEvent::Text(chunk));
}

/// The text of an `agent_thought_chunk` update: `content.text` or `text`.
fn update_text(update: &Value) -> Option<String> {
    if let Some(content) = update.get("content") {
        if let Some(text) = blocks_text(content) {
            return Some(text);
        }
    }
    update
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn tool_call_id(update: &Value, params: &Value) -> Option<String> {
    for key in ["toolCallId", "tool_call_id", "id"] {
        if let Some(id) = tool_field(update, params, key) {
            if !id.is_empty() {
                return Some(id);
            }
        }
    }
    None
}

fn tool_terminal_status(update: &Value) -> Option<bool> {
    match update.get("status").and_then(Value::as_str) {
        Some("completed" | "done" | "success") => Some(true),
        Some("failed" | "error" | "cancelled") => Some(false),
        _ => None,
    }
}

/// A string field carried by a tool-call update, falling back to the same
/// field on `params` for agents that flatten the payload.
fn tool_field(update: &Value, params: &Value, key: &str) -> Option<String> {
    update
        .get(key)
        .and_then(Value::as_str)
        .or_else(|| params.get(key).and_then(Value::as_str))
        .map(str::to_string)
}

fn compact_tool_path(raw: &str) -> String {
    let normalized = raw.trim().replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    let tail = if parts.len() > 3 {
        parts[parts.len() - 3..].join("/")
    } else if !parts.is_empty() {
        parts.join("/")
    } else {
        normalized
    };
    if tail.chars().count() <= 96 {
        tail
    } else {
        let mut out: String = tail.chars().take(93).collect();
        out.push_str("...");
        out
    }
}

fn extract_line_number_hint(obj: &Value) -> Option<u64> {
    for key in ["StartLine", "start_line", "line", "offset"] {
        if let Some(val) = obj.get(key) {
            if let Some(n) = val.as_u64() {
                if n > 1 {
                    return Some(n);
                }
            } else if let Some(s) = val.as_str().and_then(|s| s.trim().parse::<u64>().ok()) {
                if s > 1 {
                    return Some(s);
                }
            }
        }
    }
    None
}

fn tool_target_hint(update: &Value, params: &Value) -> Option<String> {
    if let Some(locs) = update
        .get("locations")
        .or_else(|| params.get("locations"))
        .and_then(Value::as_array)
    {
        if let Some(first) = locs.first() {
            if let Some(path) = first.get("path").and_then(Value::as_str) {
                if !path.trim().is_empty() {
                    let short = compact_tool_path(path);
                    return Some(match extract_line_number_hint(first) {
                        Some(line) => format!("{short}:L{line}"),
                        None => short,
                    });
                }
            }
        }
    }

    for key in ["rawInput", "raw_input", "input", "arguments", "args"] {
        let Some(val) = update.get(key).or_else(|| params.get(key)) else {
            continue;
        };
        let parsed_owned;
        let obj = match val {
            Value::Object(_) => val,
            Value::String(raw) => {
                let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
                    continue;
                };
                parsed_owned = parsed;
                &parsed_owned
            }
            _ => continue,
        };
        for path_key in ["Path", "path", "file_path", "file", "TargetFile"] {
            if let Some(raw_path) = obj.get(path_key).and_then(Value::as_str) {
                let cleaned = raw_path.trim().trim_matches('"');
                if !cleaned.is_empty() {
                    let short = compact_tool_path(cleaned);
                    return Some(match extract_line_number_hint(obj) {
                        Some(line) => format!("{short}:L{line}"),
                        None => short,
                    });
                }
            }
        }
        for query_key in ["pattern", "query", "url", "command", "CommandLine"] {
            if let Some(raw_q) = obj.get(query_key).and_then(Value::as_str) {
                let single_line = raw_q.lines().next().unwrap_or("").trim();
                if !single_line.is_empty() {
                    let mut clamped: String = single_line.chars().take(72).collect();
                    if single_line.chars().count() > 72 {
                        clamped.push_str("...");
                    }
                    return Some(clamped);
                }
            }
        }
    }
    None
}

/// Human-informative tool title for ACP `tool_call` notifications, preserving
/// explicit agent titles when distinct from `name` and falling back to
/// structured `locations` / `rawInput` file or query targets when `title` is
/// absent or merely echoes `name` (as in `agy acp` `read_file` calls).
fn tool_display_title(update: &Value, params: &Value, name: &str) -> String {
    let raw_title = tool_field(update, params, "title");
    if let Some(ref t) = raw_title {
        let trimmed = t.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case(name) {
            return trimmed.to_string();
        }
    }
    if let Some(hint) = tool_target_hint(update, params) {
        return hint;
    }
    raw_title.unwrap_or_else(|| name.to_string())
}

/// Text from a content block or an array of content blocks.
fn blocks_text(value: &Value) -> Option<String> {
    match value {
        Value::Object(_) => value
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string),
        Value::Array(items) => {
            let mut out = String::new();
            for item in items {
                if let Some(text) = blocks_text(item) {
                    out.push_str(&text);
                }
            }
            if out.is_empty() {
                None
            } else {
                Some(out)
            }
        }
        _ => None,
    }
}

/// Final assistant text carried by a `session/prompt` response, when the agent
/// did not stream it.
fn extract_final_text(result: &Value) -> Option<String> {
    if let Some(content) = result.get("content") {
        if let Some(text) = blocks_text(content) {
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    if let Some(message) = result.get("message") {
        if let Some(content) = message.get("content") {
            if let Some(text) = blocks_text(content) {
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
    }
    for key in ["text", "output_text", "final_text"] {
        if let Some(text) = result.get(key).and_then(Value::as_str) {
            if !text.is_empty() {
                return Some(text.to_string());
            }
        }
    }
    None
}

/// Detect fatal executor or quota failure banners streamed as plain
/// `agent_message_chunk` text by ACP servers (such as `agy acp` emitting
/// `"⚠ agent executor error: building toolbox: ..."` or
/// `"⚠ Individual quota reached. Please upgrade your subscription..."` and
/// closing with `end_turn`).
fn detect_acp_executor_error(text: &str) -> Option<String> {
    let mut rest = text.trim_start();
    if rest.is_empty() {
        return None;
    }
    let mut had_warning = false;
    while let Some(after) = rest.strip_prefix('\u{26a0}') {
        had_warning = true;
        rest = after.trim_start_matches('\u{fe0f}').trim_start();
    }
    let lower = rest.to_ascii_lowercase();
    if lower.starts_with("agent executor error:")
        || lower.starts_with("acp executor error:")
        || lower.starts_with("fatal executor error:")
    {
        return Some(text.trim().to_string());
    }
    if had_warning
        && !rest.trim_end().contains('\n')
        && ((lower.starts_with("individual quota reached")
            && (lower.contains("resets in")
                || lower.contains("upgrade your subscription")
                || lower.contains("increase your limits")))
            || lower.starts_with(
                "there was a network issue connecting to the server, please try again",
            ))
    {
        return Some(text.trim().to_string());
    }
    None
}

/// Extract an error reported via a `session/update` notification
/// (`sessionUpdate == "error"` / `"agent_error"` / `"turn_error"` / `"fatal_error"`,
/// or a top-level `params.error` payload).
fn extract_session_update_error(params: &Value) -> Option<String> {
    if let Some(update) = params.get("update") {
        let kind = update.get("sessionUpdate").and_then(Value::as_str);
        if matches!(
            kind,
            Some("error" | "agent_error" | "turn_error" | "fatal_error")
        ) {
            if let Some(err_obj) = update.get("error").filter(|v| !v.is_null()) {
                if let Some(s) = err_obj.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    return Some(format!("ACP session/update error: {s}"));
                }
                if err_obj.is_object() {
                    return Some(format_acp_rpc_error("session/update", err_obj));
                }
            }
            for key in ["message", "detail", "reason"] {
                if let Some(s) = update
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(format!("ACP session/update error: {s}"));
                }
            }
            if let Some(s) = update_text(update)
                .map(|t| t.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                return Some(format!("ACP session/update error: {s}"));
            }
            return Some("ACP session/update reported an error".to_string());
        }
    } else if let Some(err_obj) = params.get("error").filter(|v| !v.is_null()) {
        if let Some(s) = err_obj.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(format!("ACP session/update error: {s}"));
        }
        if err_obj.is_object() {
            return Some(format_acp_rpc_error("session/update", err_obj));
        }
        return Some("ACP session/update reported an error".to_string());
    }
    None
}

/// Detect error completions carried inside `session/prompt`'s `result` object
/// (`stopReason: "error"`, `isError: true`, `status: "error"`, or `result.error`).
fn extract_prompt_result_error(result: &Value) -> Option<String> {
    let stop = result
        .get("stopReason")
        .or_else(|| result.get("stop_reason"))
        .and_then(Value::as_str)
        .map(str::trim);
    let stop_is_error = stop.is_some_and(|s| {
        matches!(
            s.to_ascii_lowercase().as_str(),
            "error" | "failed" | "failure" | "executor_error" | "internal_error"
        )
    });
    let flag_is_error = result
        .get("isError")
        .or_else(|| result.get("is_error"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let status_is_error = result
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "error" | "failed"));
    let err_field = result
        .get("error")
        .filter(|v| !v.is_null() && *v != &Value::Bool(false));

    if !stop_is_error && !flag_is_error && !status_is_error && err_field.is_none() {
        return None;
    }

    if let Some(err_val) = err_field {
        if let Some(s) = err_val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(format!("ACP session/prompt failed: {s}"));
        }
        if err_val.is_object() {
            return Some(format_acp_rpc_error("session/prompt", err_val));
        }
    }
    for key in ["message", "detail", "errorMessage", "error_message"] {
        if let Some(s) = result
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(format!("ACP session/prompt failed: {s}"));
        }
    }
    if let Some(final_text) = extract_final_text(result) {
        let trimmed = final_text.trim();
        if !trimmed.is_empty() {
            return Some(format!("ACP session/prompt failed: {trimmed}"));
        }
    }
    Some(format!(
        "ACP session/prompt failed (stopReason={}, isError={flag_is_error})",
        stop.unwrap_or("error")
    ))
}

/// One live stdio wire. Reads are line-oriented; writes are one JSON object
/// per line, flushed immediately.
///
/// Field drop order is deliberate: stdin and stdout close first, then
/// `ChildGuard` reaps the child if still running, and finally `StderrDrain`
/// flushes and joins its drainer thread within a bounded window.
struct Wire {
    stdin: Option<ChildStdin>,
    reader: BufReader<std::process::ChildStdout>,
    guard: ChildGuard,
    stderr: StderrDrain,
    raw_events: Vec<Value>,
    text: String,
    turn_error: Option<String>,
    permission_requests: usize,
    permission: PermissionPosture,
}

impl Wire {
    fn spawn(
        program: &str,
        args: &[String],
        cwd: &Path,
        permission: PermissionPosture,
    ) -> Result<Self> {
        let mut guard = ChildGuard::spawn(program, args, cwd)?;
        let child = guard
            .child_mut()
            .ok_or_else(|| RuntimeError::Adapter("ACP child was already reaped".into()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| RuntimeError::Adapter("ACP child has no stdin pipe".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RuntimeError::Adapter("ACP child has no stdout pipe".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| RuntimeError::Adapter("ACP child has no stderr pipe".into()))?;
        let stderr_drain = StderrDrain::spawn(stderr);
        Ok(Self {
            stdin: Some(stdin),
            reader: BufReader::new(stdout),
            guard,
            stderr: stderr_drain,
            raw_events: Vec::new(),
            text: String::new(),
            turn_error: None,
            permission_requests: 0,
            permission,
        })
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| RuntimeError::Adapter("ACP stdin is closed".into()))?;
        write_message(stdin, message)
    }

    fn send_or_eof(&mut self, id: u64, method: &str, message: &Value) -> Result<()> {
        match self.send(message) {
            Ok(()) => Ok(()),
            Err(err) if is_broken_pipe(&err) => Err(self.eof_error(id, method)),
            Err(err) => Err(err),
        }
    }

    fn close_stdin(&mut self) {
        self.stdin.take();
    }

    fn wait(&mut self) -> Result<ExitStatus> {
        self.guard.wait()
    }

    fn finish_stderr(&mut self) -> String {
        self.stderr.flush_bounded(NORMAL_STDERR_FLUSH_WAIT)
    }

    fn eof_error(&mut self, id: u64, method: &str) -> RuntimeError {
        self.close_stdin();
        let (status, killed) = self.guard.wait_briefly_or_kill();
        let stderr = self.stderr.flush_bounded(EOF_STDERR_FLUSH_WAIT);
        RuntimeError::Adapter(format_eof_error(method, id, status, killed, &stderr))
    }

    /// Best-effort `session/set_model` on a one-shot wire. Returns `Ok(true)`
    /// if acknowledged, `Ok(false)` on a JSON-RPC error response, and `Err`
    /// (with enriched exit status and stderr) if stdout closes before a reply.
    fn try_set_model(&mut self, id: u64, session_id: &str, model: &str) -> Result<bool> {
        let message = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/set_model",
            "params": {
                "sessionId": session_id,
                "modelId": model,
            },
        });
        self.send_or_eof(id, "session/set_model", &message)?;
        loop {
            let Some(event) = self.next_event()? else {
                return Err(self.eof_error(id, "session/set_model"));
            };
            if response_id(&event) == Some(id) {
                return Ok(event.get("result").is_some() && event.get("error").is_none());
            }
            if let Some(method_name) = event.get("method").and_then(Value::as_str) {
                if event.get("id").is_some() {
                    self.answer_server_request(&event, method_name)?;
                }
            }
        }
    }

    /// Read the next parsed JSON-RPC message, skipping blank and non-JSON
    /// lines (some agents log progress to stdout).
    fn next_event(&mut self) -> Result<Option<Value>> {
        let event = read_json_event(&mut self.reader)?;
        if let Some(value) = &event {
            self.raw_events.push(value.clone());
        }
        Ok(event)
    }

    /// Read until the response whose `id` matches, answering any server-to-
    /// client request (permission prompts in particular) on the way.
    fn expect_response(&mut self, id: u64, method: &str) -> Result<Value> {
        self.expect_response_streaming(id, method, |_| {})
    }

    fn expect_response_streaming(
        &mut self,
        id: u64,
        method: &str,
        mut notify: impl FnMut(&Value),
    ) -> Result<Value> {
        loop {
            let Some(event) = self.next_event()? else {
                return Err(self.eof_error(id, method));
            };

            if response_id(&event) == Some(id) {
                if let Some(error) = event.get("error") {
                    return Err(RuntimeError::Adapter(format_acp_rpc_error(method, error)));
                }
                return Ok(event);
            }

            let Some(method_name) = event.get("method").and_then(Value::as_str) else {
                continue;
            };
            if event.get("id").is_some() {
                self.answer_server_request(&event, method_name)?;
            } else {
                if method_name == "session/update" {
                    if let Some(params) = event.get("params") {
                        notify(params);
                    }
                }
                self.collect_notification(method_name, &event);
            }
        }
    }

    fn answer_server_request(&mut self, event: &Value, method: &str) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| RuntimeError::Adapter("ACP stdin is closed".into()))?;
        if self.permission == PermissionPosture::Allow {
            let mut resolve = |request: AcpPermissionRequest| request.first_allow_answer();
            answer_server_request(
                stdin,
                &mut self.permission_requests,
                event,
                method,
                Some(&mut resolve),
            )
        } else {
            answer_server_request(stdin, &mut self.permission_requests, event, method, None)
        }
    }

    fn collect_notification(&mut self, method: &str, event: &Value) {
        if method != "session/update" {
            return;
        }
        let Some(params) = event.get("params") else {
            return;
        };
        if let Some(err) = extract_session_update_error(params) {
            if self.turn_error.is_none() {
                self.turn_error = Some(err);
            }
            return;
        }
        if let Some(text) = extract_update_text(params) {
            if let Some(exec_err) = detect_acp_executor_error(&text) {
                if self.turn_error.is_none() {
                    self.turn_error = Some(exec_err);
                }
                return;
            }
            self.text.push_str(&text);
        }
    }
}

fn response_id(event: &Value) -> Option<u64> {
    if event.get("method").is_some() {
        return None;
    }
    match event.get("id") {
        Some(Value::Number(number)) => number.as_u64(),
        // JSON-RPC permits string ids; some agents stringify the client's
        // numeric id. Accept a numeric string so the turn still completes.
        Some(Value::String(text)) => text.parse().ok(),
        _ => None,
    }
}

/// Owns the child and kills it if the transport returns early with an error.
struct ChildGuard {
    child: Option<Child>,
    observed_exit: Option<(Option<ExitStatus>, bool)>,
}

/// `ETXTBSY` can appear when a freshly written script is exec'd while a
/// concurrent fork inherited the write handle (common in threaded test runs).
/// Retry briefly rather than failing the session.
fn spawn_with_etxtbsy_retry(mut command: Command, program: &str) -> Result<Child> {
    let mut attempt = 0u32;
    loop {
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(error) if attempt < 4 && is_etxtbsy(&error) => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(25 * u64::from(attempt)));
            }
            Err(error) => {
                return Err(RuntimeError::Adapter(format!(
                    "spawn ACP agent {program}: {error}"
                )))
            }
        }
    }
}

fn is_etxtbsy(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::ETXTBSY)
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

impl ChildGuard {
    fn spawn(program: &str, args: &[String], cwd: &Path) -> Result<Self> {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::adapters::strip_herdr_env(&mut command);
        crate::hooks::spawn_in_own_process_group(&mut command);
        let child = spawn_with_etxtbsy_retry(command, program)?;
        Ok(Self {
            child: Some(child),
            observed_exit: None,
        })
    }

    fn child_mut(&mut self) -> Option<&mut Child> {
        self.child.as_mut()
    }

    fn wait_briefly_or_kill(&mut self) -> (Option<ExitStatus>, bool) {
        if let Some(observed) = self.observed_exit {
            return observed;
        }
        let Some(mut child) = self.child.take() else {
            return (None, false);
        };
        let observed = wait_briefly_or_kill(&mut child);
        self.observed_exit = Some(observed);
        observed
    }

    fn wait(&mut self) -> Result<std::process::ExitStatus> {
        let mut child = self
            .child
            .take()
            .ok_or_else(|| RuntimeError::Adapter("ACP child was already reaped".into()))?;
        let child_pid = child.id();
        let status = child
            .wait()
            .map_err(|error| RuntimeError::Adapter(format!("wait ACP agent: {error}")))?;
        crate::hooks::terminate_process_group(child_pid);
        self.observed_exit = Some((Some(status), false));
        Ok(status)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = crate::hooks::kill_process_tree(&mut child);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{CliPrompt, HarnessSpec, NativeCli, NativeCliSpec};
    use crate::ledger::{RowKind, SightLedger};
    use morpheus_core::{
        AdapterCapabilities, AdapterTier, BudgetMeterMode, EdgMode, FreehandMode, Grant, ModelTier,
        PolicyAxes, ReceiptsMode,
    };
    use serde_json::json;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::Duration;

    const ACP_CAPS: AdapterCapabilities = AdapterCapabilities {
        supports_freehand: false,
        supports_handle_receipts: false,
        supports_edg: false,
        supports_budget_meter: false,
        supports_toolset_restriction: false,
        supports_prompt_section_restriction: false,
    };

    fn metrics() -> ShapedMetrics {
        ShapedMetrics {
            output_prefix_tokens: 12,
            next_fuel: 4,
            elided_tokens: 0,
        }
    }

    fn open_axes() -> PolicyAxes {
        PolicyAxes {
            freehand: FreehandMode::Off,
            toolsets: 0,
            prompt_sections: 0,
            receipts: ReceiptsMode::Full,
            edg: EdgMode::Off,
            budget_meter: BudgetMeterMode::Off,
        }
    }

    fn grant(epoch: u64) -> Grant {
        Grant {
            toolsets: u64::MAX,
            prompt_sections: u64::MAX,
            workspaces: u64::MAX,
            allow_freehand: true,
            allow_handle_receipts: true,
            allow_edg: true,
            allow_budget_meter: true,
            policy_epoch: epoch,
            max_fuel: 100,
        }
    }

    fn write_mock_acp(dir: &Path) -> PathBuf {
        let script = dir.join("mock_acp.py");
        let marker = dir.join("permission_ack");
        let source = r#"#!/usr/bin/env python3
import json
import sys

MARKER = __MARKER__


def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def session_update(text):
    emit({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sess_mock",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": text},
            },
        },
    })


for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    try:
        message = json.loads(raw)
    except ValueError:
        continue
    method = message.get("method")
    request_id = message.get("id")
    if method == "initialize":
        emit({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {"protocolVersion": 1, "agentCapabilities": {}},
        })
    elif method == "session/new":
        emit({"jsonrpc": "2.0", "id": request_id, "result": {"sessionId": "sess_mock"}})
    elif method == "session/prompt":
        session_update("Hello, ")
        emit({
            "jsonrpc": "2.0",
            "id": 100,
            "method": "session/request_permission",
            "params": {
                "sessionId": "sess_mock",
                "toolCall": {"toolCallId": "call_1"},
                "options": [
                    {"optionId": "allow-once", "name": "Allow once", "kind": "allow_once"},
                ],
            },
        })
        while True:
            reply_raw = sys.stdin.readline()
            if not reply_raw:
                sys.exit(1)
            reply_raw = reply_raw.strip()
            if not reply_raw:
                continue
            reply = json.loads(reply_raw)
            if reply.get("id") != 100:
                continue
            outcome = reply.get("result", {}).get("outcome", {})
            if isinstance(outcome, dict) and outcome.get("outcome") == "cancelled":
                with open(MARKER, "w", encoding="utf-8") as handle:
                    handle.write("cancelled")
                session_update("world!")
                emit({"jsonrpc": "2.0", "id": request_id, "result": {"stopReason": "end_turn"}})
                sys.exit(0)
            sys.exit(2)
    elif request_id is not None:
        emit({
            "jsonrpc": "2.0",
            "id": request_id,
            "error": {"code": -32601, "message": "method not found"},
        })
"#
        .replace(
            "__MARKER__",
            &format!("{:?}", marker.to_string_lossy().as_ref()),
        );
        std::fs::write(&script, source).unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();
        script
    }

    fn wait_for(path: &Path) -> bool {
        for _ in 0..100 {
            if path.exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        path.exists()
    }

    /// A warm, multi-turn ACP mock: it records its PID and keeps serving
    /// `session/prompt` requests over the same process until stdin closes.
    fn write_multi_turn_mock(dir: &Path) -> PathBuf {
        let script = dir.join("mock_multi_turn_acp.py");
        let pid_file = dir.join("mock_multi_turn_pid");
        let source = r#"#!/usr/bin/env python3
import json
import os
import sys

PID_FILE = __PID_FILE__


def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def session_update(text):
    emit({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sess_multi",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": text},
            },
        },
    })


with open(PID_FILE, "w", encoding="utf-8") as handle:
    handle.write(str(os.getpid()))

turn = 0
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    try:
        message = json.loads(raw)
    except ValueError:
        continue
    method = message.get("method")
    request_id = message.get("id")
    if method == "initialize":
        emit({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {"protocolVersion": 1, "agentCapabilities": {}},
        })
    elif method == "session/new":
        emit({"jsonrpc": "2.0", "id": request_id, "result": {"sessionId": "sess_multi"}})
    elif method == "session/prompt":
        turn += 1
        session_update("turn=%d pid=%d\n" % (turn, os.getpid()))
        session_update("chunk-one;")
        session_update("chunk-two")
        emit({"jsonrpc": "2.0", "id": request_id, "result": {"stopReason": "end_turn"}})
    elif request_id is not None:
        emit({
            "jsonrpc": "2.0",
            "id": request_id,
            "error": {"code": -32601, "message": "method not found"},
        })
"#
        .replace(
            "__PID_FILE__",
            &format!("{:?}", pid_file.to_string_lossy().as_ref()),
        );
        std::fs::write(&script, source).unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();
        script
    }

    /// A mock that accepts `session/set_model` for `good-model` and answers
    /// every other model with JSON-RPC method-not-found.
    fn write_set_model_mock(dir: &Path) -> PathBuf {
        let script = dir.join("mock_set_model_acp.py");
        let source = r#"#!/usr/bin/env python3
import json
import sys


def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def session_update(text):
    emit({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": "sess_model",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": text},
            },
        },
    })


for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    try:
        message = json.loads(raw)
    except ValueError:
        continue
    method = message.get("method")
    request_id = message.get("id")
    if method == "initialize":
        emit({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {"protocolVersion": 1, "agentCapabilities": {}},
        })
    elif method == "session/new":
        emit({"jsonrpc": "2.0", "id": request_id, "result": {"sessionId": "sess_model"}})
    elif method == "session/set_model":
        model = message.get("params", {}).get("modelId")
        if model == "good-model":
            emit({"jsonrpc": "2.0", "id": request_id, "result": {}})
        else:
            emit({
                "jsonrpc": "2.0",
                "id": request_id,
                "error": {"code": -32601, "message": "method not found"},
            })
    elif method == "session/prompt":
        session_update("still here")
        emit({"jsonrpc": "2.0", "id": request_id, "result": {"stopReason": "end_turn"}})
"#;
        std::fs::write(&script, source).unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();
        script
    }

    /// A mock that streams one of every live event shape in a single turn.
    fn write_events_mock(dir: &Path) -> PathBuf {
        let script = dir.join("mock_events_acp.py");
        let source = r#"#!/usr/bin/env python3
import json
import sys


def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def update(payload):
    emit({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": "sess_events", "update": payload},
    })


def thought(text):
    update({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": text}})


def text_chunk(text):
    update({
        "sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": text},
    })


def tool_call(name, title=None):
    payload = {"sessionUpdate": "tool_call", "toolCallId": "call_" + name}
    if name is not None:
        payload["name"] = name
    if title is not None:
        payload["title"] = title
    update(payload)


def tool_status(name, status):
    update({"sessionUpdate": "tool_call_update", "toolCallId": "call_" + name, "name": name, "status": status})


for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    try:
        message = json.loads(raw)
    except ValueError:
        continue
    method = message.get("method")
    request_id = message.get("id")
    if method == "initialize":
        emit({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {"protocolVersion": 1, "agentCapabilities": {}},
        })
    elif method == "session/new":
        emit({"jsonrpc": "2.0", "id": request_id, "result": {"sessionId": "sess_events"}})
    elif method == "session/prompt":
        thought("thinking...")
        tool_call("read_file", "Reading acp.rs")
        tool_status("read_file", "completed")
        text_chunk("Hello")
        text_chunk(", world")
        tool_call("write_file")
        tool_status("write_file", "failed")
        text_chunk("!")
        emit({"jsonrpc": "2.0", "id": request_id, "result": {"stopReason": "end_turn"}})
"#;
        std::fs::write(&script, source).unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();
        script
    }

    /// A mock that advertises slash commands before streaming a reply.
    fn write_commands_mock(dir: &Path) -> PathBuf {
        let script = dir.join("mock_commands_acp.py");
        let source = r#"#!/usr/bin/env python3
import json
import sys


def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def update(payload):
    emit({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": "sess_commands", "update": payload},
    })


def text_chunk(text):
    update({
        "sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": text},
    })


for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    try:
        message = json.loads(raw)
    except ValueError:
        continue
    method = message.get("method")
    request_id = message.get("id")
    if method == "initialize":
        emit({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": {"protocolVersion": 1, "agentCapabilities": {}},
        })
    elif method == "session/new":
        emit({"jsonrpc": "2.0", "id": request_id, "result": {"sessionId": "sess_commands"}})
    elif method == "session/prompt":
        update({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                {"name": "/goal", "description": "Set the goal"},
                {"name": "  /grill-me  ", "description": "Grill the plan"},
                {"name": "", "description": "no name, skipped"},
                {"name": "/", "description": "slash only, skipped"},
            ],
        })
        text_chunk("Hello")
        text_chunk("!")
        emit({"jsonrpc": "2.0", "id": request_id, "result": {"stopReason": "end_turn"}})
"#;
        std::fs::write(&script, source).unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();
        script
    }

    fn reported_pid(text: &str) -> u32 {
        text.split("pid=")
            .nth(1)
            .and_then(|rest| rest.split_whitespace().next())
            .expect("mock text must report a pid")
            .parse()
            .expect("mock pid must be numeric")
    }

    #[test]
    fn streaming_shapes_are_all_recognized() {
        assert_eq!(
            extract_update_text(&json!({
                "update": {"sessionUpdate": "agent_message_chunk",
                           "content": {"type": "text", "text": "one"}}
            })),
            Some("one".into())
        );
        assert_eq!(
            extract_update_text(&json!({
                "update": {"sessionUpdate": "agent_message_chunk", "text": "two"}
            })),
            Some("two".into())
        );
        assert_eq!(
            extract_update_text(&json!({"delta": {"text": "three"}})),
            Some("three".into())
        );
        assert_eq!(
            extract_update_text(&json!({"text": "four"})),
            Some("four".into())
        );
        // Thoughts are not assistant output.
        assert_eq!(
            extract_update_text(&json!({
                "update": {"sessionUpdate": "agent_thought_chunk",
                           "content": {"type": "text", "text": "private"}}
            })),
            None
        );
    }

    #[test]
    fn final_text_is_extracted_when_not_streamed() {
        assert_eq!(
            extract_final_text(&json!({
                "content": [{"type": "text", "text": "done"}]
            })),
            Some("done".into())
        );
        assert_eq!(
            extract_final_text(&json!({"text": "also done"})),
            Some("also done".into())
        );
        assert_eq!(
            extract_final_text(&json!({"message": {"content": {"text": "nested"}}})),
            Some("nested".into())
        );
    }

    #[test]
    fn acp_client_streams_and_answers_permission_requests() {
        let dir = crate::test_support::temp_dir("acp-mock");
        let script = write_mock_acp(&dir);
        let mut chunks = Vec::new();
        let result = run_acp_prompt_streaming(
            script.to_str().unwrap(),
            &[],
            &dir,
            "say hello",
            "req_acp_mock",
            metrics(),
            PermissionPosture::Ask,
            &[],
            None,
            |line| chunks.push(serde_json::from_str::<Value>(line).unwrap()),
        )
        .unwrap();

        let streamed: String = chunks.iter().filter_map(|v| v["text"].as_str()).collect();
        assert_eq!(streamed, "Hello, world!");
        assert_eq!(result.request_id, "req_acp_mock");
        assert_eq!(result.session_id, "sess_mock");
        assert_eq!(result.text, "Hello, world!");
        assert_eq!(result.status_code, Some(0));
        assert_eq!(result.metrics.next_fuel, 4);
        assert!(
            result
                .raw_events
                .iter()
                .any(|event| { event.get("method") == Some(&json!("session/request_permission")) }),
            "the permission request must be part of raw_events"
        );
        assert!(
            wait_for(&dir.join("permission_ack")),
            "the client must answer permission requests instead of hanging"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acp_permission_resolver_answers_with_selected_option() {
        let dir = crate::test_support::temp_dir("acp-permission-selected");
        let script = dir.join("mock_permission_acp.py");
        let reply_path = dir.join("permission_reply.json");
        let source = r#"#!/usr/bin/env python3
import json
import sys

REPLY_PATH = __REPLY_PATH__


def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    try:
        message = json.loads(raw)
    except ValueError:
        continue
    method = message.get("method")
    request_id = message.get("id")
    if method == "initialize":
        emit({"jsonrpc": "2.0", "id": request_id,
              "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        emit({"jsonrpc": "2.0", "id": request_id,
              "result": {"sessionId": "sess_permission"}})
    elif method == "session/prompt":
        emit({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess_permission",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "checking"},
                },
            },
        })
        emit({
            "jsonrpc": "2.0",
            "id": 77,
            "method": "session/request_permission",
            "params": {
                "sessionId": "sess_permission",
                "toolCall": {
                    "toolCallId": "tc_1",
                    "name": "ask",
                    "title": "What should \"check the site\" cover?",
                    "kind": "other",
                },
                "options": [
                    {"optionId": "opt-live", "name": "Live site", "kind": "allow_once"},
                    {"optionId": "opt-local", "name": "Local render", "kind": "allow_once"},
                ],
            },
        })
        reply = sys.stdin.readline()
        with open(REPLY_PATH, "w", encoding="utf-8") as handle:
            handle.write(reply)
        emit({"jsonrpc": "2.0", "id": request_id,
              "result": {"stopReason": "end_turn"}})
"#
        .replace(
            "__REPLY_PATH__",
            &format!("{:?}", reply_path.to_string_lossy().as_ref()),
        );
        std::fs::write(&script, source).unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let mut session =
            AcpSession::spawn("python3", &[script.to_string_lossy().into_owned()], &dir).unwrap();
        let mut seen: Option<AcpPermissionRequest> = None;
        let text = session
            .prompt_events_with_images_answering(
                "check the site",
                &[],
                |_| {},
                |request| {
                    seen = Some(request);
                    AcpPermissionAnswer::Selected("opt-local".into())
                },
            )
            .unwrap();
        assert_eq!(text, "checking");

        let request = seen.expect("the resolver must see the permission request");
        assert_eq!(request.title, "What should \"check the site\" cover?");
        assert_eq!(request.tool_name.as_deref(), Some("ask"));
        assert!(request.is_question());
        assert_eq!(request.options.len(), 2);
        assert_eq!(request.options[1].name, "Local render");
        assert!(request.options.iter().all(AcpPermissionOption::is_allow));

        let reply: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&reply_path).unwrap()).unwrap();
        assert_eq!(reply["result"]["outcome"]["outcome"], "selected");
        assert_eq!(reply["result"]["outcome"]["optionId"], "opt-local");
        drop(session);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acp_permission_request_parser_accepts_flat_fallback_fields() {
        let request = parse_permission_request(&json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "session/request_permission",
            "params": {
                "title": "Allow network?",
                "toolName": "bash",
                "options": [
                    {"optionId": "allow-once", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
                ],
            },
        }));
        assert_eq!(request.title, "Allow network?");
        assert_eq!(request.tool_name.as_deref(), Some("bash"));
        assert!(!request.is_question());
        assert_eq!(request.options.len(), 2);
        assert!(request.options[0].is_allow());
        assert!(!request.options[1].is_allow());
    }

    #[test]
    fn acp_permission_outcome_serializes_both_answers() {
        assert_eq!(
            permission_outcome(&AcpPermissionAnswer::Cancelled),
            json!({"outcome": {"outcome": "cancelled"}})
        );
        assert_eq!(
            permission_outcome(&AcpPermissionAnswer::Selected("allow-once".into())),
            json!({"outcome": {"outcome": "selected", "optionId": "allow-once"}})
        );
    }

    #[test]
    fn allow_posture_picks_first_allow_option_but_never_answers_questions() {
        let approval = AcpPermissionRequest {
            title: "Run curl?".into(),
            tool_name: Some("bash".into()),
            tool_kind: Some("execute".into()),
            options: vec![
                AcpPermissionOption {
                    option_id: "deny".into(),
                    name: "Deny".into(),
                    kind: Some("reject_once".into()),
                },
                AcpPermissionOption {
                    option_id: "allow-once".into(),
                    name: "Allow once".into(),
                    kind: Some("allow_once".into()),
                },
            ],
        };
        assert_eq!(
            approval.first_allow_answer(),
            AcpPermissionAnswer::Selected("allow-once".into())
        );

        let question = AcpPermissionRequest {
            title: "Which site?".into(),
            tool_name: Some("ask".into()),
            tool_kind: Some("other".into()),
            options: vec![AcpPermissionOption {
                option_id: "a".into(),
                name: "Live".into(),
                kind: Some("allow_once".into()),
            }],
        };
        assert_eq!(
            question.first_allow_answer(),
            AcpPermissionAnswer::Cancelled
        );
    }

    #[test]
    fn run_acp_prompt_allow_posture_answers_permission_requests() {
        let dir = crate::test_support::temp_dir("acp-permission-allow");
        let script = dir.join("mock_allow_acp.py");
        let reply_path = dir.join("allow_reply.json");
        let source = r#"#!/usr/bin/env python3
import json
import sys

REPLY_PATH = __REPLY_PATH__


def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    message = json.loads(raw)
    method = message.get("method")
    request_id = message.get("id")
    if method == "initialize":
        emit({"jsonrpc": "2.0", "id": request_id,
              "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        emit({"jsonrpc": "2.0", "id": request_id,
              "result": {"sessionId": "sess_allow"}})
    elif method == "session/prompt":
        emit({
            "jsonrpc": "2.0",
            "id": 77,
            "method": "session/request_permission",
            "params": {
                "sessionId": "sess_allow",
                "toolCall": {"toolCallId": "tc_1", "name": "bash",
                             "title": "Run curl?", "kind": "execute"},
                "options": [
                    {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
                    {"optionId": "allow-once", "name": "Allow once", "kind": "allow_once"},
                ],
            },
        })
        reply = sys.stdin.readline()
        with open(REPLY_PATH, "w", encoding="utf-8") as handle:
            handle.write(reply)
        emit({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess_allow",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "done"},
                },
            },
        })
        emit({"jsonrpc": "2.0", "id": request_id,
              "result": {"stopReason": "end_turn"}})
"#
        .replace(
            "__REPLY_PATH__",
            &format!("{:?}", reply_path.to_string_lossy().as_ref()),
        );
        std::fs::write(&script, source).unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let result = run_acp_prompt(
            "python3",
            &[script.to_string_lossy().into_owned()],
            &dir,
            "check the site",
            "req_allow",
            metrics(),
            PermissionPosture::Allow,
        )
        .unwrap();

        assert_eq!(result.text, "done");
        let reply: Value =
            serde_json::from_str(&std::fs::read_to_string(&reply_path).unwrap()).unwrap();
        assert_eq!(reply["result"]["outcome"]["outcome"], "selected");
        assert_eq!(reply["result"]["outcome"]["optionId"], "allow-once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acp_session_serves_two_turns_on_one_warm_process() {
        let dir = crate::test_support::temp_dir("acp-session");
        let script = write_multi_turn_mock(&dir);

        let mut session =
            AcpSession::spawn("python3", &[script.to_string_lossy().into_owned()], &dir).unwrap();
        assert_eq!(session.session_id(), "sess_multi");
        assert!(session.is_alive(), "the session child must stay warm");

        let mut first_chunks: Vec<String> = Vec::new();
        let first_text = session
            .prompt_streaming("first turn", |chunk| first_chunks.push(chunk.to_string()))
            .unwrap();
        assert_eq!(
            first_chunks.len(),
            3,
            "each update must arrive individually: {first_chunks:?}"
        );
        assert!(
            first_chunks[0].starts_with("turn=1 "),
            "first turn must be reported as turn=1: {first_chunks:?}"
        );
        assert_eq!(first_chunks[1], "chunk-one;");
        assert_eq!(first_chunks[2], "chunk-two");
        assert_eq!(first_text, first_chunks.join(""));

        let mut second_chunks: Vec<String> = Vec::new();
        let second_text = session
            .prompt_streaming("second turn", |chunk| second_chunks.push(chunk.to_string()))
            .unwrap();
        assert_eq!(
            second_chunks.len(),
            3,
            "each update must arrive individually: {second_chunks:?}"
        );
        assert!(
            second_chunks[0].starts_with("turn=2 "),
            "second turn must be reported as turn=2: {second_chunks:?}"
        );
        assert_eq!(second_chunks[1], "chunk-one;");
        assert_eq!(second_chunks[2], "chunk-two");
        assert_eq!(second_text, second_chunks.join(""));

        let first_pid = reported_pid(&first_text);
        let second_pid = reported_pid(&second_text);
        assert_eq!(
            first_pid, second_pid,
            "both turns must run on the same warm child process"
        );
        assert!(session.is_alive(), "the session must survive both turns");

        // Dropping the session must terminate and reap the child.
        drop(session);
        let pid_path = Path::new("/proc").join(first_pid.to_string());
        for _ in 0..200 {
            if !pid_path.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !pid_path.exists(),
            "dropping AcpSession must terminate and reap the child process"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acp_set_model_is_best_effort_and_keeps_the_session_alive() {
        let dir = crate::test_support::temp_dir("acp-set-model");
        let script = write_set_model_mock(&dir);

        let mut session =
            AcpSession::spawn("python3", &[script.to_string_lossy().into_owned()], &dir).unwrap();
        assert!(
            session.set_model("good-model"),
            "acknowledged switch is true"
        );
        assert!(
            !session.set_model("bad-model"),
            "a JSON-RPC error is reported as false, not a fatal error"
        );
        assert!(
            session.is_alive(),
            "a rejected switch must not break the session"
        );

        // The session must still serve a prompt turn after the failed switch.
        let mut chunks: Vec<String> = Vec::new();
        let text = session
            .prompt_streaming("after the switch", |chunk| chunks.push(chunk.to_string()))
            .unwrap();
        assert_eq!(text, "still here");
        assert_eq!(chunks, vec!["still here".to_string()]);

        drop(session);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_chunks_do_not_restream_the_reply() {
        let mut text = String::new();
        let mut emitted: Vec<String> = Vec::new();
        let mut emit = |event: AcpEvent| {
            if let AcpEvent::Text(chunk) = event {
                emitted.push(chunk);
            }
        };

        // Plain deltas pass through unchanged.
        append_acp_text(&mut text, "Hel".into(), &mut emit);
        append_acp_text(&mut text, "lo".into(), &mut emit);
        assert_eq!(text, "Hello");

        // A cumulative snapshot contributes only its new suffix…
        append_acp_text(&mut text, "Hello, world".into(), &mut emit);
        assert_eq!(text, "Hello, world");
        // …and an exact replay of the whole message contributes nothing.
        append_acp_text(&mut text, "Hello, world".into(), &mut emit);
        append_acp_text(&mut text, "Hello, world".into(), &mut emit);
        assert_eq!(text, "Hello, world");
        assert_eq!(
            emitted,
            vec!["Hel".to_string(), "lo".into(), ", world".into()],
            "a snapshot must not re-emit text that already streamed"
        );
    }

    #[test]
    fn non_message_session_updates_never_become_assistant_text() {
        let dir = crate::test_support::temp_dir("acp-snapshot");
        let script = dir.join("mock_snapshot_acp.py");
        let source = r#"#!/usr/bin/env python3
import json
import sys


def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def update(payload, mirror=None):
    params = {"sessionId": "sess_snapshot", "update": payload}
    if mirror is not None:
        # Some agents mirror the whole message into params, not the update.
        params["text"] = mirror
    emit({"jsonrpc": "2.0", "method": "session/update", "params": params})


def chunk(text):
    update({"sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": text}})


for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    try:
        message = json.loads(raw)
    except ValueError:
        continue
    method = message.get("method")
    request_id = message.get("id")
    if method == "initialize":
        emit({"jsonrpc": "2.0", "id": request_id,
              "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        emit({"jsonrpc": "2.0", "id": request_id,
              "result": {"sessionId": "sess_snapshot"}})
    elif method == "session/prompt":
        chunk("Hello, world!")
        # The same message mirrored through non-message update kinds.
        update({"sessionUpdate": "agent_message",
                "content": [{"type": "text", "text": "Hello, world!"}]})
        update({"sessionUpdate": "plan", "text": "Hello, world!"},
               mirror="Hello, world!")
        update({"sessionUpdate": "session_info_update"}, mirror="Hello, world!")
        # A cumulative snapshot from an agent that sends full text, not deltas.
        chunk("Hello, world!!")
        chunk("Hello, world!!")
        emit({"jsonrpc": "2.0", "id": request_id, "result": {"stopReason": "end_turn"}})
"#;
        std::fs::write(&script, source).unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let mut session =
            AcpSession::spawn("python3", &[script.to_string_lossy().into_owned()], &dir).unwrap();
        let mut chunks: Vec<String> = Vec::new();
        let text = session
            .prompt_streaming("say it", |chunk| chunks.push(chunk.to_string()))
            .unwrap();

        assert_eq!(text, "Hello, world!!");
        assert_eq!(
            chunks,
            vec!["Hello, world!".to_string(), "!".to_string(),],
            "mirrored and snapshot updates must not re-emit the reply"
        );

        drop(session);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prompt_events_streams_thoughts_tool_activity_and_text_in_order() {
        let dir = crate::test_support::temp_dir("acp-events");
        let script = write_events_mock(&dir);

        let mut session =
            AcpSession::spawn("python3", &[script.to_string_lossy().into_owned()], &dir).unwrap();
        let mut events: Vec<AcpEvent> = Vec::new();
        let text = session
            .prompt_events("do it", |event| events.push(event))
            .unwrap();

        assert_eq!(
            events,
            vec![
                AcpEvent::Thought("thinking...".into()),
                AcpEvent::ToolStart {
                    name: "read_file".into(),
                    title: "Reading acp.rs".into(),
                },
                AcpEvent::ToolEnd {
                    name: "read_file".into(),
                    ok: true,
                },
                AcpEvent::Text("Hello".into()),
                AcpEvent::Text(", world".into()),
                AcpEvent::ToolStart {
                    name: "write_file".into(),
                    // No title in the update: it falls back to the name.
                    title: "write_file".into(),
                },
                AcpEvent::ToolEnd {
                    name: "write_file".into(),
                    ok: false,
                },
                AcpEvent::Text("!".into()),
            ],
            "events must arrive in wire order"
        );
        assert_eq!(
            text, "Hello, world!",
            "the reply assembles only Text chunks, never thoughts or tool activity"
        );

        drop(session);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn available_commands_update_emits_commands_without_touching_reply() {
        let dir = crate::test_support::temp_dir("acp-commands");
        let script = write_commands_mock(&dir);

        let mut session =
            AcpSession::spawn("python3", &[script.to_string_lossy().into_owned()], &dir).unwrap();
        let mut events: Vec<AcpEvent> = Vec::new();
        let text = session
            .prompt_events("list commands", |event| events.push(event))
            .unwrap();

        assert_eq!(
            events,
            vec![
                AcpEvent::Commands(vec![
                    ("goal".into(), "Set the goal".into()),
                    ("grill-me".into(), "Grill the plan".into()),
                ]),
                AcpEvent::Text("Hello".into()),
                AcpEvent::Text("!".into()),
            ],
            "slash commands are discovered, empty names skipped, and event order preserved"
        );
        assert_eq!(
            text, "Hello!",
            "command discovery must not contribute to the assembled reply"
        );

        drop(session);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn native_cli_acp_run_records_the_same_ledger_rows() {
        let dir = crate::test_support::temp_dir("acp-ledger");
        let script = write_mock_acp(&dir);
        let program: &'static str =
            Box::leak(script.to_string_lossy().into_owned().into_boxed_str());
        let spec: &'static HarnessSpec = Box::leak(Box::new(HarnessSpec {
            name: "agy",
            aliases: &[],
            tier: AdapterTier::NativeCli,
            capabilities: ACP_CAPS,
            cli: Some(NativeCliSpec {
                program,
                prefix_args: &[],
                prompt_mode: CliPrompt::Acp,
                suffix_args: &[],
                allowed_tools_flag: None,
                model_flag: None,
                thinking_flag: None,
            }),
        }));

        let ledger = SightLedger::open(dir.join("logs"), "host", "tab").unwrap();
        let cli = NativeCli::new(&ledger);
        let mut ctx = crate::adapters::CallContext::new(
            "req_acp_ledger",
            "agy",
            "google",
            "gemini",
            ModelTier::Frontier,
            open_axes(),
        );
        ctx.policy_epoch = 0;
        ctx.remaining_fuel = 5;
        ctx.input_prefix_tokens = 10;

        let result = cli
            .run(&ctx, grant(0), spec, "say hello", &[], &dir, 0)
            .unwrap();
        assert_eq!(result.stdout, "Hello, world!");
        assert_eq!(result.status_code, Some(0));

        let rows = ledger.rows().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, RowKind::RequestShaped);
        assert_eq!(rows[0].harness.as_deref(), Some("agy"));
        assert_eq!(rows[1].kind, RowKind::ResponseObserved);
        assert_eq!(rows[1].harness.as_deref(), Some("agy"));
        assert!(ledger.verify_chain().unwrap().verified);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acp_refusal_happens_before_spawning() {
        let dir = crate::test_support::temp_dir("acp-refusal");
        let script = write_mock_acp(&dir);
        let program: &'static str =
            Box::leak(script.to_string_lossy().into_owned().into_boxed_str());
        let spec: &'static HarnessSpec = Box::leak(Box::new(HarnessSpec {
            name: "agy",
            aliases: &[],
            tier: AdapterTier::NativeCli,
            capabilities: ACP_CAPS,
            cli: Some(NativeCliSpec {
                program,
                prefix_args: &[],
                prompt_mode: CliPrompt::Acp,
                suffix_args: &[],
                allowed_tools_flag: None,
                model_flag: None,
                thinking_flag: None,
            }),
        }));

        let ledger = SightLedger::open(dir.join("logs"), "host", "tab").unwrap();
        let cli = NativeCli::new(&ledger);
        let mut axes = open_axes();
        axes.freehand = FreehandMode::On;
        let mut ctx = crate::adapters::CallContext::new(
            "req_acp_refused",
            "agy",
            "google",
            "gemini",
            ModelTier::Frontier,
            axes,
        );
        ctx.remaining_fuel = 5;

        let error = cli
            .run(&ctx, grant(0), spec, "say hello", &[], &dir, 0)
            .unwrap_err();
        assert_eq!(
            error.refusal_reason(),
            Some(morpheus_core::RefusalReason::UnsupportedAdapterAxis)
        );
        let rows = ledger.rows().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, RowKind::DeliveryRefused);
        // The refused path never spawns the script, so no session exists.
        assert!(!dir.join("permission_ack").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acp_image_capabilities_and_prompt_blocks_match_spec() {
        let init = json!({
            "result": {
                "agentCapabilities": {
                    "promptCapabilities": {"image": true, "audio": false}
                }
            }
        });
        assert!(extract_supports_images(&init));
        assert!(!extract_supports_images(&json!({"result": {}})));

        let img = ImagePart::new("image/png", "iVBORw0KGgo=");
        let blocks = build_acp_prompt_blocks("what is this?", std::slice::from_ref(&img));
        assert_eq!(
            blocks,
            vec![
                json!({"type": "text", "text": "what is this?"}),
                json!({"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"}),
            ]
        );

        let image_only = build_acp_prompt_blocks("", &[img]);
        assert_eq!(
            image_only,
            vec![json!({"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"})]
        );
    }

    #[test]
    fn acp_resolves_tool_end_by_tool_call_id_and_supports_cancel_notification() {
        let dir = crate::test_support::temp_dir("acp-tool-id-cancel");
        let script = dir.join("mock_acp.py");
        std::fs::write(
            &script,
            r#"import json, sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1}}), flush=True)
    elif method == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"ses_tool"}}), flush=True)
    elif method == "session/prompt":
        # Two parallel read_file calls whose tool_call_update omits `name` and only carries `toolCallId`.
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","name":"read_file","title":"a.rs"}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"tc_2","name":"read_file","title":"b.rs"}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_1","status":"completed"}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_2","status":"failed"}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"content":[{"type":"text","text":"done"}]}}), flush=True)
    elif method == "session/cancel":
        with open("cancel_seen", "w") as f:
            f.write(msg.get("params", {}).get("sessionId", ""))
"#,
        )
        .unwrap();

        let mut session =
            AcpSession::spawn("python3", &[script.to_string_lossy().into_owned()], &dir).unwrap();
        let cancel = session.cancel_handle();
        let mut events = Vec::new();
        let reply = session
            .prompt_events("check tools", |ev| events.push(ev))
            .unwrap();
        assert_eq!(reply, "done");
        assert_eq!(
            events,
            vec![
                AcpEvent::ToolStart {
                    name: "read_file".into(),
                    title: "a.rs".into(),
                },
                AcpEvent::ToolStart {
                    name: "read_file".into(),
                    title: "b.rs".into(),
                },
                AcpEvent::ToolEnd {
                    name: "read_file".into(),
                    ok: true,
                },
                AcpEvent::ToolEnd {
                    name: "read_file".into(),
                    ok: false,
                },
            ]
        );
        assert!(cancel.cancel());
        drop(session);
        assert_eq!(
            std::fs::read_to_string(dir.join("cancel_seen")).unwrap(),
            "ses_tool"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_acp_logout_completes_initialize_and_logout_rpc() {
        let dir = crate::test_support::temp_dir("acp-logout-rpc");
        let script = dir.join("mock_acp_logout.py");
        std::fs::write(
            &script,
            r#"import json, sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentCapabilities":{"auth":{"logout":{}}}}}), flush=True)
    elif method == "logout":
        with open("logout_called", "w") as f:
            f.write("yes")
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{}}), flush=True)
"#,
        )
        .unwrap();

        run_acp_logout("python3", &[script.to_string_lossy().into_owned()], &dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("logout_called")).unwrap(),
            "yes"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acp_resume_only_attaches_on_a_confirmed_load() {
        let dir = crate::test_support::temp_dir("acp-resume-or-new");
        let script = dir.join("resume.py");
        std::fs::write(
            &script,
            r#"import json, sys
for line in sys.stdin:
    req = json.loads(line)
    method, mid = req["method"], req["id"]
    reply = {"jsonrpc":"2.0","id":mid}
    if method == "initialize":
        reply["result"] = {"agent_capabilities":{"load_session":True}}
    elif method == "session/new":
        reply["result"] = {"sessionId":f"fresh-{mid}"}
    elif method == "session/load":
        sid = req["params"]["sessionId"]
        if sid == "expired":
            reply["error"] = {"code":-32000,"message":"unknown session"}
        elif sid == "wrong":
            reply["result"] = {"sessionId":"somebody-else"}
        elif sid == "valid":
            reply["result"] = {}
    print(json.dumps(reply), flush=True)
"#,
        )
        .unwrap();
        let args = [script.to_string_lossy().into_owned()];
        let (mut session, outcome) =
            AcpSession::spawn_resuming("python3", &args, &dir, "valid").unwrap();
        assert_eq!(outcome, AcpResume::Loaded);
        assert_eq!(session.session_id(), "valid");
        assert_eq!(session.next_id, 3, "no redundant session/new");
        assert!(session.load_session(" ", &dir).is_err());
        assert_eq!(session.next_id, 3, "no load request without an id");
        for invalid in ["expired", "wrong", "missing-result"] {
            let old = session.session_id().to_string();
            let outcome = session.resume_or_new(invalid, &dir).unwrap();
            assert!(matches!(outcome, AcpResume::Failed(_)));
            assert!(session.session_id().starts_with("fresh-"));
            assert_ne!(session.session_id(), old);
        }
        drop(session);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn acp_session_load_natively_reloads_and_falls_back_when_unsupported() {
        let dir = crate::test_support::temp_dir("acp-session-load");
        let script_yes = dir.join("mock_acp_load_yes.py");
        std::fs::write(
            &script_yes,
            r#"import json, sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":True}}}), flush=True)
    elif method == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"ses_initial"}}), flush=True)
    elif method == "session/load":
        sid = msg["params"]["sessionId"]
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"sessionId":sid}}), flush=True)
    elif method == "session/prompt":
        sid = msg["params"]["sessionId"]
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":f"reloaded:{sid}"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn"}}), flush=True)
"#,
        )
        .unwrap();

        let mut session = AcpSession::spawn(
            "python3",
            &[script_yes.to_string_lossy().into_owned()],
            &dir,
        )
        .unwrap();
        assert!(session.supports_load_session());
        assert_eq!(session.session_id(), "ses_initial");
        assert!(session.load_session("ses_historic_42", &dir).unwrap());
        assert_eq!(session.session_id(), "ses_historic_42");
        let reply = session.prompt_streaming("hi", |_| {}).unwrap();
        assert_eq!(reply, "reloaded:ses_historic_42");
        drop(session);

        // Agent without loadSession must cleanly return Ok(false).
        let script_no = dir.join("mock_acp_load_no.py");
        std::fs::write(
            &script_no,
            r#"import json, sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"agentCapabilities":{}}}), flush=True)
    elif method == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"ses_fresh"}}), flush=True)
"#,
        )
        .unwrap();
        let mut fallback =
            AcpSession::spawn("python3", &[script_no.to_string_lossy().into_owned()], &dir)
                .unwrap();
        assert!(!fallback.supports_load_session());
        assert!(!fallback.load_session("ses_historic_42", &dir).unwrap());
        assert_eq!(fallback.session_id(), "ses_fresh");
        assert_eq!(
            fallback.resume_or_new("ses_historic_42", &dir).unwrap(),
            AcpResume::Unsupported
        );
        assert_eq!(fallback.next_id, 4, "only session/new was sent");
        drop(fallback);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn model_candidates_match_tui_effort_order() {
        assert!(model_candidates("", None).is_empty());
        assert!(model_candidates("   ", Some("high")).is_empty());
        assert_eq!(
            model_candidates("gemini-3-pro", None),
            vec!["gemini-3-pro".to_string()]
        );
        assert_eq!(
            model_candidates("gemini-3-pro", Some("   ")),
            vec!["gemini-3-pro".to_string()]
        );
        assert_eq!(
            model_candidates("gemini-3-pro", Some("high")),
            vec!["gemini-3-pro-high".to_string(), "gemini-3-pro".to_string()]
        );
        assert_eq!(
            model_candidates("gemini-3-pro-high", Some("high")),
            vec!["gemini-3-pro-high".to_string()]
        );
    }

    fn write_crashing_acp_mock(
        dir: &Path,
        name: &str,
        crash_on_method: &str,
        exit_code: i32,
        stderr_msg: &str,
    ) -> PathBuf {
        let script = dir.join(name);
        let source = r#"#!/usr/bin/env python3
import json
import sys

CRASH_ON = __CRASH_ON__
EXIT_CODE = __EXIT_CODE__
STDERR_MSG = __STDERR_MSG__


def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    rid = msg.get("id")
    if method == CRASH_ON:
        sys.stderr.write(STDERR_MSG)
        sys.stderr.flush()
        sys.exit(EXIT_CODE)
    if method == "initialize":
        emit({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        emit({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "sess_crash"}})
    elif rid is not None:
        emit({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "method not found"}})
"#
        .replace("__CRASH_ON__", &format!("{crash_on_method:?}"))
        .replace("__EXIT_CODE__", &exit_code.to_string())
        .replace("__STDERR_MSG__", &format!("{stderr_msg:?}"));
        std::fs::write(&script, source).unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        script
    }

    #[test]
    fn stdout_eof_surfaces_exit_code_and_stderr_on_prompt_and_set_model() {
        let dir = crate::test_support::temp_dir("acp-eof-enrich");

        // 1. One-shot dying during session/prompt.
        let prompt_crash = write_crashing_acp_mock(
            &dir,
            "crash_prompt.py",
            "session/prompt",
            42,
            "fatal: auth token revoked\n",
        );
        let err = run_acp_prompt_streaming(
            prompt_crash.to_str().unwrap(),
            &[],
            &dir,
            "hello",
            "req_eof_prompt",
            metrics(),
            PermissionPosture::Ask,
            &[],
            None,
            |_| {},
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.starts_with(
                "adapter error: ACP agent closed stdout before responding to session/prompt (id 3)"
            ),
            "unexpected prefix: {err}"
        );
        assert!(err.contains("exit code 42"), "missing exit code: {err}");
        assert!(
            err.contains("fatal: auth token revoked"),
            "missing stderr excerpt: {err}"
        );

        // 2. AcpSession dying during session/prompt.
        let mut session = AcpSession::spawn(prompt_crash.to_str().unwrap(), &[], &dir).unwrap();
        let err = session
            .prompt_streaming("hello", |_| {})
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with(
                "adapter error: ACP agent closed stdout before responding to session/prompt (id 3)"
            ),
            "unexpected prefix: {err}"
        );
        assert!(err.contains("exit code 42"), "missing exit code: {err}");
        assert!(
            err.contains("fatal: auth token revoked"),
            "missing stderr excerpt: {err}"
        );
        assert!(!session.is_alive());
        drop(session);

        // 3. One-shot dying during session/set_model.
        let set_model_crash = write_crashing_acp_mock(
            &dir,
            "crash_set_model.py",
            "session/set_model",
            17,
            "quota exhausted on model switch\n",
        );
        let started = std::sync::atomic::AtomicBool::new(false);
        let on_started = || started.store(true, Ordering::Relaxed);
        let err = run_acp_prompt_streaming(
            set_model_crash.to_str().unwrap(),
            &[],
            &dir,
            "hello",
            "req_eof_set_model",
            metrics(),
            PermissionPosture::Ask,
            &["gemini-3-pro-high".into(), "gemini-3-pro".into()],
            Some(&on_started),
            |_| {},
        )
        .unwrap_err()
        .to_string();
        assert!(
            !started.load(Ordering::Relaxed),
            "on_started must not fire when child dies during session/set_model"
        );
        assert!(
            err.starts_with(
                "adapter error: ACP agent closed stdout before responding to session/set_model (id 3)"
            ),
            "unexpected prefix: {err}"
        );
        assert!(err.contains("exit code 17"), "missing exit code: {err}");
        assert!(
            err.contains("quota exhausted on model switch"),
            "missing stderr excerpt: {err}"
        );

        // 4. AcpSession::try_set_model dying during session/set_model.
        let mut session = AcpSession::spawn(set_model_crash.to_str().unwrap(), &[], &dir).unwrap();
        let err = session
            .try_set_model("gemini-3-pro-high")
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with(
                "adapter error: ACP agent closed stdout before responding to session/set_model (id 3)"
            ),
            "unexpected prefix: {err}"
        );
        assert!(err.contains("exit code 17"), "missing exit code: {err}");
        assert!(
            err.contains("quota exhausted on model switch"),
            "missing stderr excerpt: {err}"
        );
        drop(session);

        // 5. AcpSession::expect_response dying during session/new (also bounds huge stderr to tail).
        let huge_stderr = format!("{}TAIL_MARKER_END\n", "noise\n".repeat(1000));
        let new_crash =
            write_crashing_acp_mock(&dir, "crash_new.py", "session/new", 9, &huge_stderr);
        let err = match AcpSession::spawn(new_crash.to_str().unwrap(), &[], &dir) {
            Ok(_) => panic!("expected spawn to fail on session/new EOF"),
            Err(e) => e.to_string(),
        };
        assert!(
            err.starts_with(
                "adapter error: ACP agent closed stdout before responding to session/new (id 2)"
            ),
            "unexpected prefix: {err}"
        );
        assert!(err.contains("exit code 9"), "missing exit code: {err}");
        assert!(
            err.contains("TAIL_MARKER_END"),
            "bounded excerpt must preserve stderr tail: {err}"
        );
        assert!(
            err.len() < MAX_EOF_STDERR_EXCERPT_BYTES + 256,
            "EOF error must stay bounded, got {} bytes",
            err.len()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn stdout_eof_surfaces_unix_signal_and_never_hangs_on_inherited_stderr() {
        let dir = crate::test_support::temp_dir("acp-eof-signal-grandchild");

        // 1. Child dies from SIGTERM during session/prompt.
        let sig_script = dir.join("crash_signal.py");
        std::fs::write(
            &sig_script,
            r#"#!/usr/bin/env python3
import json, os, signal, sys

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    msg = json.loads(raw)
    method, rid = msg.get("method"), msg.get("id")
    if method == "initialize":
        emit({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        emit({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "sess_sig"}})
    elif method == "session/prompt":
        sys.stderr.write("killed by signal test\n")
        sys.stderr.flush()
        os.kill(os.getpid(), signal.SIGTERM)
"#,
        )
        .unwrap();
        let mut perms = std::fs::metadata(&sig_script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&sig_script, perms).unwrap();

        let err = run_acp_prompt(
            sig_script.to_str().unwrap(),
            &[],
            &dir,
            "go",
            "req_sig",
            metrics(),
            PermissionPosture::Ask,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("signal 15"),
            "expected Unix SIGTERM (15) in EOF error: {err}"
        );
        assert!(
            err.contains("killed by signal test"),
            "expected stderr in signal EOF error: {err}"
        );

        // 2. Child spawns a background grandchild that inherits stderr and sleeps,
        //    then exits immediately with code 7. EOF handling must return promptly.
        let gc_script = dir.join("crash_grandchild.py");
        std::fs::write(
            &gc_script,
            r#"#!/usr/bin/env python3
import json, subprocess, sys

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    msg = json.loads(raw)
    method, rid = msg.get("method"), msg.get("id")
    if method == "initialize":
        emit({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        emit({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "sess_gc"}})
    elif method == "session/prompt":
        subprocess.Popen(
            ["sleep", "2"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=sys.stderr,
            close_fds=True,
        )
        sys.stderr.write("parent dying while grandchild holds stderr\n")
        sys.stderr.flush()
        sys.exit(7)
"#,
        )
        .unwrap();
        let mut perms = std::fs::metadata(&gc_script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&gc_script, perms).unwrap();

        let started = std::time::Instant::now();
        let err = run_acp_prompt(
            gc_script.to_str().unwrap(),
            &[],
            &dir,
            "go",
            "req_gc",
            metrics(),
            PermissionPosture::Ask,
        )
        .unwrap_err()
        .to_string();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "EOF error must not block on grandchild keeping stderr open: {:?}",
            started.elapsed()
        );
        assert!(err.contains("exit code 7"), "missing exit code: {err}");
        assert!(
            err.contains("parent dying while grandchild holds stderr"),
            "missing stderr excerpt: {err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_recording_set_model_acp(
        dir: &Path,
        name: &str,
        log_path: &Path,
        accepted_models: &[&str],
    ) -> PathBuf {
        let script = dir.join(name);
        let accepted_json = serde_json::to_string(accepted_models).unwrap();
        let source = r#"#!/usr/bin/env python3
import json
import sys

LOG_PATH = __LOG_PATH__
ACCEPTED = set(__ACCEPTED__)


def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


active_model = "default"
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    with open(LOG_PATH, "a", encoding="utf-8") as handle:
        handle.write(json.dumps(msg) + "\n")
    method = msg.get("method")
    rid = msg.get("id")
    if method == "initialize":
        emit({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        emit({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "sess_rec"}})
    elif method == "session/set_model":
        model = msg.get("params", {}).get("modelId")
        if model in ACCEPTED:
            active_model = model
            emit({"jsonrpc": "2.0", "id": rid, "result": {}})
        else:
            emit({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "method not found"}})
    elif method == "session/prompt":
        emit({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "sess_rec",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": f"model={active_model}"},
                },
            },
        })
        emit({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
    elif rid is not None:
        emit({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "method not found"}})
"#
        .replace("__LOG_PATH__", &format!("{:?}", log_path.to_string_lossy().as_ref()))
        .replace("__ACCEPTED__", &accepted_json);
        std::fs::write(&script, source).unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        script
    }

    fn read_logged_requests(log_path: &Path) -> Vec<Value> {
        std::fs::read_to_string(log_path)
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect()
    }

    #[test]
    fn native_cli_acp_sends_set_model_with_effort_fallback_on_both_cancel_branches() {
        let dir = crate::test_support::temp_dir("acp-native-set-model");
        let ledger = SightLedger::open(dir.join("logs"), "host", "tab").unwrap();
        let cli = NativeCli::new(&ledger);

        // Case A: Effort variant rejected (-32601), base model accepted — tested on
        // BOTH cancel: None (one-shot) and cancel: Some (AcpSession).
        for with_cancel in [false, true] {
            let tag = if with_cancel {
                "cancel_some"
            } else {
                "cancel_none"
            };
            let log_path = dir.join(format!("log_fallback_{tag}.jsonl"));
            let script = write_recording_set_model_acp(
                &dir,
                &format!("mock_fallback_{tag}.py"),
                &log_path,
                &["gemini-3-pro"],
            );
            let program: &'static str =
                Box::leak(script.to_string_lossy().into_owned().into_boxed_str());
            let spec: &'static HarnessSpec = Box::leak(Box::new(HarnessSpec {
                name: "agy",
                aliases: &[],
                tier: AdapterTier::NativeCli,
                capabilities: ACP_CAPS,
                cli: Some(NativeCliSpec {
                    program,
                    prefix_args: &[],
                    prompt_mode: CliPrompt::Acp,
                    suffix_args: &[],
                    allowed_tools_flag: None,
                    model_flag: None,
                    thinking_flag: None,
                }),
            }));

            let mut ctx = crate::adapters::CallContext::new(
                format!("req_fallback_{tag}"),
                "agy",
                "google",
                "gemini-3-pro",
                ModelTier::Frontier,
                open_axes(),
            );
            ctx.thinking_effort = Some("high".into());
            ctx.policy_epoch = 0;
            ctx.remaining_fuel = 5;
            ctx.input_prefix_tokens = 10;

            let cancel_flag = AtomicBool::new(false);
            let cancel_arg = with_cancel.then_some(&cancel_flag);
            let result = cli
                .run_streaming_with_hook_and_cancel(
                    &ctx,
                    grant(0),
                    spec,
                    "say hi",
                    &[],
                    &dir,
                    0,
                    None,
                    |_| {},
                    None,
                    cancel_arg,
                )
                .unwrap();
            assert_eq!(result.stdout, "model=gemini-3-pro", "branch={tag}");

            let reqs = read_logged_requests(&log_path);
            let methods_and_ids: Vec<(String, u64)> = reqs
                .iter()
                .map(|r| {
                    (
                        r["method"].as_str().unwrap().to_string(),
                        r["id"].as_u64().unwrap(),
                    )
                })
                .collect();
            assert_eq!(
                methods_and_ids,
                vec![
                    ("initialize".into(), 1),
                    ("session/new".into(), 2),
                    ("session/set_model".into(), 3),
                    ("session/set_model".into(), 4),
                    ("session/prompt".into(), 5),
                ],
                "branch={tag} must send incrementing JSON-RPC ids"
            );
            assert_eq!(reqs[2]["params"]["modelId"], "gemini-3-pro-high");
            assert_eq!(reqs[3]["params"]["modelId"], "gemini-3-pro");
        }

        // Case B: All session/set_model calls return JSON-RPC -32601; both branches
        // gracefully continue to session/prompt with the agent's default model.
        for with_cancel in [false, true] {
            let tag = if with_cancel {
                "cancel_some"
            } else {
                "cancel_none"
            };
            let log_path = dir.join(format!("log_32601_{tag}.jsonl"));
            let script = write_recording_set_model_acp(
                &dir,
                &format!("mock_32601_{tag}.py"),
                &log_path,
                &[],
            );
            let program: &'static str =
                Box::leak(script.to_string_lossy().into_owned().into_boxed_str());
            let spec: &'static HarnessSpec = Box::leak(Box::new(HarnessSpec {
                name: "agy",
                aliases: &[],
                tier: AdapterTier::NativeCli,
                capabilities: ACP_CAPS,
                cli: Some(NativeCliSpec {
                    program,
                    prefix_args: &[],
                    prompt_mode: CliPrompt::Acp,
                    suffix_args: &[],
                    allowed_tools_flag: None,
                    model_flag: None,
                    thinking_flag: None,
                }),
            }));

            let mut ctx = crate::adapters::CallContext::new(
                format!("req_32601_{tag}"),
                "agy",
                "google",
                "gemini-3-pro",
                ModelTier::Frontier,
                open_axes(),
            );
            ctx.thinking_effort = Some("high".into());
            ctx.policy_epoch = 0;
            ctx.remaining_fuel = 5;
            ctx.input_prefix_tokens = 10;

            let cancel_flag = AtomicBool::new(false);
            let cancel_arg = with_cancel.then_some(&cancel_flag);
            let result = cli
                .run_streaming_with_hook_and_cancel(
                    &ctx,
                    grant(0),
                    spec,
                    "say hi",
                    &[],
                    &dir,
                    0,
                    None,
                    |_| {},
                    None,
                    cancel_arg,
                )
                .unwrap();
            assert_eq!(result.stdout, "model=default", "branch={tag}");
        }

        // Case C: Child dies during session/set_model on NativeCli (both branches)
        // must fail fast with enriched EOF error and never invoke on_started.
        let crash_script = write_crashing_acp_mock(
            &dir,
            "native_crash_set_model.py",
            "session/set_model",
            23,
            "native worker set_model crash\n",
        );
        let program: &'static str =
            Box::leak(crash_script.to_string_lossy().into_owned().into_boxed_str());
        let spec: &'static HarnessSpec = Box::leak(Box::new(HarnessSpec {
            name: "agy",
            aliases: &[],
            tier: AdapterTier::NativeCli,
            capabilities: ACP_CAPS,
            cli: Some(NativeCliSpec {
                program,
                prefix_args: &[],
                prompt_mode: CliPrompt::Acp,
                suffix_args: &[],
                allowed_tools_flag: None,
                model_flag: None,
                thinking_flag: None,
            }),
        }));
        for with_cancel in [false, true] {
            let tag = if with_cancel {
                "cancel_some"
            } else {
                "cancel_none"
            };
            let mut ctx = crate::adapters::CallContext::new(
                format!("req_crash_{tag}"),
                "agy",
                "google",
                "gemini-3-pro",
                ModelTier::Frontier,
                open_axes(),
            );
            ctx.policy_epoch = 0;
            ctx.remaining_fuel = 5;
            ctx.input_prefix_tokens = 10;

            let started = AtomicBool::new(false);
            let on_started = || started.store(true, Ordering::Relaxed);
            let cancel_flag = AtomicBool::new(false);
            let cancel_arg = with_cancel.then_some(&cancel_flag);
            let err = cli
                .run_streaming_with_hook_and_cancel(
                    &ctx,
                    grant(0),
                    spec,
                    "say hi",
                    &[],
                    &dir,
                    0,
                    None,
                    |_| {},
                    Some(&on_started),
                    cancel_arg,
                )
                .unwrap_err()
                .to_string();
            assert!(!started.load(Ordering::Relaxed), "branch={tag}");
            assert!(
                err.contains("ACP agent closed stdout before responding to session/set_model"),
                "branch={tag}: {err}"
            );
            assert!(err.contains("exit code 23"), "branch={tag}: {err}");
            assert!(
                err.contains("native worker set_model crash"),
                "branch={tag}: {err}"
            );
        }

        // Case D: Stalled session/set_model on cancel: Some branch is unblocked promptly.
        #[cfg(unix)]
        {
            let stall_script = dir.join("mock_stall_set_model.py");
            std::fs::write(
                &stall_script,
                r#"#!/usr/bin/env python3
import json, sys, time

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    msg = json.loads(raw)
    method, rid = msg.get("method"), msg.get("id")
    if method == "initialize":
        emit({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        emit({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "sess_stall"}})
    elif method == "session/set_model":
        time.sleep(30)
"#,
            )
            .unwrap();
            let mut perms = std::fs::metadata(&stall_script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&stall_script, perms).unwrap();

            let program: &'static str =
                Box::leak(stall_script.to_string_lossy().into_owned().into_boxed_str());
            let stall_spec: &'static HarnessSpec = Box::leak(Box::new(HarnessSpec {
                name: "agy",
                aliases: &[],
                tier: AdapterTier::NativeCli,
                capabilities: ACP_CAPS,
                cli: Some(NativeCliSpec {
                    program,
                    prefix_args: &[],
                    prompt_mode: CliPrompt::Acp,
                    suffix_args: &[],
                    allowed_tools_flag: None,
                    model_flag: None,
                    thinking_flag: None,
                }),
            }));

            let mut ctx = crate::adapters::CallContext::new(
                "req_cancel_set_model",
                "agy",
                "google",
                "gemini-3-pro",
                ModelTier::Frontier,
                open_axes(),
            );
            ctx.policy_epoch = 0;
            ctx.remaining_fuel = 5;
            ctx.input_prefix_tokens = 10;

            let cancel_flag = Arc::new(AtomicBool::new(false));
            let trigger_flag = Arc::clone(&cancel_flag);
            let started = std::time::Instant::now();
            let trigger = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(80));
                trigger_flag.store(true, Ordering::Relaxed);
            });
            let err = cli
                .run_streaming_with_hook_and_cancel(
                    &ctx,
                    grant(0),
                    stall_spec,
                    "never reached",
                    &[],
                    &dir,
                    0,
                    None,
                    |_| {},
                    None,
                    Some(cancel_flag.as_ref()),
                )
                .unwrap_err();
            trigger.join().unwrap();
            assert!(
                matches!(err, RuntimeError::Cancelled),
                "expected Cancelled during stalled set_model, got {err:?}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "cancelling stalled set_model took too long: {:?}",
                started.elapsed()
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acp_mcp_servers_serialization_handles_stdio_http_sse_and_capabilities() {
        use crate::mcp::{McpRegistry, McpServer, McpTransport};
        use std::collections::BTreeMap;

        let mut env = BTreeMap::new();
        env.insert("API_KEY".into(), "secret".into());
        let stdio = McpServer {
            name: "alpha-stdio".into(),
            transport: Some(McpTransport::Stdio),
            command: Some("/usr/bin/alpha-mcp".into()),
            args: vec!["--port".into(), "0".into()],
            env,
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            enabled: true,
            startup_timeout_ms: None,
            call_timeout_ms: None,
            source: "morpheus".into(),
            sources: vec!["morpheus".into()],
            source_path: std::path::PathBuf::new(),
        };

        let mut http_headers = BTreeMap::new();
        http_headers.insert("Authorization".into(), "Bearer tok".into());
        let http = McpServer {
            name: "beta-http".into(),
            transport: Some(McpTransport::Http),
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: Some("https://mcp.example.com/v1".into()),
            headers: http_headers,
            enabled: true,
            startup_timeout_ms: None,
            call_timeout_ms: None,
            source: "morpheus".into(),
            sources: vec!["morpheus".into()],
            source_path: std::path::PathBuf::new(),
        };

        let mut sse_headers = BTreeMap::new();
        sse_headers.insert("X-Token".into(), "abc".into());
        let sse = McpServer {
            name: "gamma-sse".into(),
            transport: Some(McpTransport::Sse),
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: Some("https://mcp.example.com/sse".into()),
            headers: sse_headers,
            enabled: true,
            startup_timeout_ms: None,
            call_timeout_ms: None,
            source: "morpheus".into(),
            sources: vec!["morpheus".into()],
            source_path: std::path::PathBuf::new(),
        };

        let mut disabled = stdio.clone();
        disabled.name = "delta-disabled".into();
        disabled.enabled = false;

        let unreachable = McpServer {
            name: "epsilon-empty".into(),
            transport: Some(McpTransport::Stdio),
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            enabled: true,
            startup_timeout_ms: None,
            call_timeout_ms: None,
            source: "morpheus".into(),
            sources: vec!["morpheus".into()],
            source_path: std::path::PathBuf::new(),
        };

        let registry = McpRegistry::from_servers(vec![stdio, http, sse, disabled, unreachable]);
        let entries = acp_mcp_servers_from_registry(&registry);
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries[0],
            json!({
                "name": "alpha-stdio",
                "command": "/usr/bin/alpha-mcp",
                "args": ["--port", "0"],
                "env": [{"name": "API_KEY", "value": "secret"}],
            })
        );
        assert_eq!(
            entries[1],
            json!({
                "type": "http",
                "name": "beta-http",
                "url": "https://mcp.example.com/v1",
                "headers": [{"name": "Authorization", "value": "Bearer tok"}],
            })
        );
        assert_eq!(
            entries[2],
            json!({
                "type": "sse",
                "name": "gamma-sse",
                "url": "https://mcp.example.com/sse",
                "headers": [{"name": "X-Token", "value": "abc"}],
            })
        );

        // When the agent explicitly declares `mcpCapabilities: {http: true, sse: false}`,
        // SSE servers are filtered out while stdio and HTTP remain.
        let caps = extract_mcp_capabilities(&json!({
            "result": {
                "agentCapabilities": {
                    "mcpCapabilities": {"http": true, "sse": false}
                }
            }
        }));
        let filtered = acp_mcp_servers_from_registry_with_caps(&registry, caps);
        let names: Vec<&str> = filtered.iter().filter_map(|v| v["name"].as_str()).collect();
        assert_eq!(names, vec!["alpha-stdio", "beta-http"]);
    }

    #[test]
    fn acp_session_new_and_load_pass_trusted_workspace_mcp_servers_and_skip_untrusted() {
        let dir = crate::test_support::temp_dir("acp-mcp-passthrough");
        let log_path = dir.join("captured_requests.jsonl");
        let script = dir.join("capture_acp.py");
        std::fs::write(
            &script,
            format!(
                r#"import json, sys

log_path = {log:?}
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    with open(log_path, "a") as fh:
        fh.write(json.dumps(msg) + "\n")
    method = msg.get("method")
    mid = msg.get("id")
    if method == "initialize":
        print(json.dumps({{
            "jsonrpc": "2.0",
            "id": mid,
            "result": {{
                "protocolVersion": 1,
                "agentCapabilities": {{
                    "loadSession": True,
                    "mcpCapabilities": {{"http": True, "sse": True}}
                }}
            }}
        }}), flush=True)
    elif method == "session/new":
        print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": {{"sessionId": "ses_mcp"}}}}), flush=True)
    elif method == "session/load":
        print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": {{"sessionId": msg["params"]["sessionId"]}}}}), flush=True)
    elif method == "session/prompt":
        print(json.dumps({{"jsonrpc": "2.0", "id": mid, "result": {{"text": "ok"}}}}), flush=True)
"#,
                log = log_path.to_string_lossy()
            ),
        )
        .unwrap();

        // Write workspace `.morpheus/mcp.toml` with one enabled stdio server,
        // one enabled HTTP server, and one disabled server.
        let mcp_dir = dir.join(".morpheus");
        std::fs::create_dir_all(&mcp_dir).unwrap();
        std::fs::write(
            mcp_dir.join("mcp.toml"),
            r#"
[[servers]]
name = "ws-stdio-probe"
command = "node"
args = ["server.js"]
enabled = true

[servers.env]
MODE = "test"

[[servers]]
name = "ws-http-probe"
transport = "http"
url = "https://example.invalid/mcp"
enabled = true

[servers.headers]
X-Workspace = "trusted"

[[servers]]
name = "ws-disabled-probe"
command = "node"
args = ["off.js"]
enabled = false
"#,
        )
        .unwrap();

        // 1) Untrusted workspace: workspace MCP servers MUST NOT be discovered
        //    or serialized into `mcpServers` (using an isolated empty home so
        //    the host's `~/.config/morpheus/trusted-workspaces.toml` cannot
        //    mask the trust boundary).
        let empty_home = dir.join("empty-home");
        std::fs::create_dir_all(&empty_home).unwrap();
        let untrusted_reg = crate::mcp::McpRegistry::discover(Some(&dir), Some(&empty_home), false);
        let untrusted_entries = acp_mcp_servers_from_registry(&untrusted_reg);
        assert!(
            untrusted_entries.is_empty(),
            "untrusted workspace with empty home must yield empty mcpServers: {untrusted_entries:?}"
        );

        let trusted_reg = crate::mcp::McpRegistry::discover(Some(&dir), Some(&empty_home), true);
        let trusted_entries = acp_mcp_servers_from_registry(&trusted_reg);
        assert_eq!(trusted_entries.len(), 2);
        assert!(trusted_entries.contains(&json!({
            "name": "ws-stdio-probe",
            "command": "node",
            "args": ["server.js"],
            "env": [{"name": "MODE", "value": "test"}],
        })));
        assert!(trusted_entries.contains(&json!({
            "type": "http",
            "name": "ws-http-probe",
            "url": "https://example.invalid/mcp",
            "headers": [{"name": "X-Workspace", "value": "trusted"}],
        })));

        // 2) Trusted workspace end-to-end wire check: enabled workspace MCP
        //    servers MUST be forwarded in `run_acp_prompt_streaming`
        //    (`session/new`), `AcpSession::spawn` (`session/new`), and
        //    `AcpSession::load_session` (`session/load`), while disabled
        //    servers stay out.
        crate::trust::trust_workspace_for_test(&dir);
        let args = [script.to_string_lossy().into_owned()];
        let _ = run_acp_prompt_streaming(
            "python3",
            &args,
            &dir,
            "ping",
            "req_trusted_oneshot",
            metrics(),
            PermissionPosture::Ask,
            &[],
            None,
            |_| {},
        )
        .unwrap();
        let oneshot_lines: Vec<Value> = std::fs::read_to_string(&log_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let oneshot_new = oneshot_lines
            .iter()
            .find(|v| v["method"] == "session/new")
            .unwrap();
        let oneshot_servers = oneshot_new["params"]["mcpServers"].as_array().unwrap();
        assert!(
            oneshot_servers.contains(&json!({
                "name": "ws-stdio-probe",
                "command": "node",
                "args": ["server.js"],
                "env": [{"name": "MODE", "value": "test"}],
            })),
            "one-shot session/new missing ws-stdio-probe: {oneshot_servers:?}"
        );
        assert!(
            !oneshot_servers
                .iter()
                .any(|s| s["name"] == "ws-disabled-probe"),
            "one-shot session/new must not include disabled servers: {oneshot_servers:?}"
        );

        std::fs::write(&log_path, "").unwrap();
        let mut session = AcpSession::spawn("python3", &args, &dir).unwrap();
        assert!(session.load_session("ses_reloaded", &dir).unwrap());
        drop(session);

        let trusted_lines: Vec<Value> = std::fs::read_to_string(&log_path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        for method in ["session/new", "session/load"] {
            let req = trusted_lines
                .iter()
                .find(|v| v["method"] == method)
                .unwrap_or_else(|| panic!("missing {method} request"));
            let servers = req["params"]["mcpServers"].as_array().unwrap();
            assert!(
                servers.contains(&json!({
                    "name": "ws-stdio-probe",
                    "command": "node",
                    "args": ["server.js"],
                    "env": [{"name": "MODE", "value": "test"}],
                })),
                "{method} missing ws-stdio-probe: {servers:?}"
            );
            assert!(
                servers.contains(&json!({
                    "type": "http",
                    "name": "ws-http-probe",
                    "url": "https://example.invalid/mcp",
                    "headers": [{"name": "X-Workspace", "value": "trusted"}],
                })),
                "{method} missing ws-http-probe: {servers:?}"
            );
            assert!(
                !servers.iter().any(|s| s["name"] == "ws-disabled-probe"),
                "{method} must not include disabled MCP servers: {servers:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acp_rpc_error_preserves_data_for_failover_detection() {
        use crate::failover::{detect_failover_trigger, FailoverReason};

        let err = json!({
            "code": -32000,
            "message": "Internal error",
            "data": {"status": "RESOURCE_EXHAUSTED", "httpStatus": 429, "detail": "Quota exceeded"}
        });
        let formatted = format_acp_rpc_error("session/prompt", &err);
        assert!(formatted.contains("ACP session/prompt failed (-32000): Internal error"));
        assert!(formatted.contains("RESOURCE_EXHAUSTED"));
        assert_eq!(
            detect_failover_trigger(&formatted, None),
            Some(FailoverReason::QuotaExceeded)
        );

        let result = AcpRunResult {
            request_id: "req-1".into(),
            session_id: "sess-1".into(),
            text: String::new(),
            raw_events: vec![json!({"jsonrpc": "2.0", "id": 3, "error": err})],
            status_code: Some(1),
            stderr: String::new(),
            metrics: metrics(),
        };
        assert_eq!(
            result.detect_failover(),
            Some(FailoverReason::QuotaExceeded)
        );

        let ok_result = AcpRunResult {
            request_id: "req-2".into(),
            session_id: "sess-2".into(),
            text: "HTTP 429 is the Too Many Requests status code.".into(),
            raw_events: Vec::new(),
            status_code: Some(0),
            stderr: String::new(),
            metrics: metrics(),
        };
        assert_eq!(ok_result.detect_failover(), None);
    }

    #[cfg(unix)]
    #[test]
    fn acp_session_drop_terminates_entire_process_group() {
        let dir = crate::test_support::temp_dir("acp-pgid");
        let pid_file = dir.join("bg.pid");
        let script = dir.join("acp-bg.sh");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
sleep 30 &
echo $! > '{}'
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1}}}}\n'
      ;;
    *'"session/new"'*)
      printf '{{"jsonrpc":"2.0","id":2,"result":{{"sessionId":"s-pgid"}}}}\n'
      ;;
  esac
done
"#,
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let session = AcpSession::spawn(script.to_str().unwrap(), &[], &dir).expect("acp spawn");
        let bg_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
            .expect("background pid recorded")
            .trim()
            .parse()
            .expect("numeric pid");
        assert_eq!(unsafe { libc::kill(bg_pid, 0) }, 0);

        drop(session);

        let mut dead = false;
        for _ in 0..40 {
            let rc = unsafe { libc::kill(bg_pid, 0) };
            if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(dead, "ACP background child (pid {bg_pid}) leaked as orphan");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reject_posture_picks_first_reject_option_and_falls_back_to_cancelled() {
        let with_reject = AcpPermissionRequest {
            title: "Run rg?".into(),
            tool_name: Some("run_command".into()),
            tool_kind: Some("execute".into()),
            options: vec![
                AcpPermissionOption {
                    option_id: "allow".into(),
                    name: "Allow".into(),
                    kind: Some("allow_once".into()),
                },
                AcpPermissionOption {
                    option_id: "deny".into(),
                    name: "Deny".into(),
                    kind: Some("reject_once".into()),
                },
            ],
        };
        assert_eq!(
            with_reject.first_reject_answer(),
            AcpPermissionAnswer::Selected("deny".into())
        );

        let allow_only = AcpPermissionRequest {
            title: "Run rg?".into(),
            tool_name: Some("run_command".into()),
            tool_kind: Some("execute".into()),
            options: vec![AcpPermissionOption {
                option_id: "allow".into(),
                name: "Allow".into(),
                kind: Some("allow_once".into()),
            }],
        };
        assert_eq!(
            allow_only.first_reject_answer(),
            AcpPermissionAnswer::Cancelled
        );

        let question = AcpPermissionRequest {
            title: "Pick one".into(),
            tool_name: Some("ask".into()),
            tool_kind: Some("other".into()),
            options: vec![AcpPermissionOption {
                option_id: "deny".into(),
                name: "No".into(),
                kind: Some("reject_once".into()),
            }],
        };
        assert_eq!(
            question.first_reject_answer(),
            AcpPermissionAnswer::Cancelled
        );
    }

    #[test]
    fn acp_executor_and_protocol_error_helpers_reject_silent_ok_misclassification() {
        let banner = "⚠ agent executor error: building toolbox: tool \"mcp_google-workspace_chat_sendDm\" advertises an invalid parameter schema:";
        assert!(detect_acp_executor_error(banner).is_some());
        let agy_quota_banner =
            "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 3m29s.";
        assert_eq!(
            detect_acp_executor_error(agy_quota_banner).as_deref(),
            Some(agy_quota_banner)
        );
        assert_eq!(
            crate::failover::detect_failover_trigger(agy_quota_banner, None),
            Some(crate::failover::FailoverReason::QuotaExceeded)
        );
        let agy_net_banner =
            "⚠ There was a network issue connecting to the server, please try again.";
        assert_eq!(
            detect_acp_executor_error(agy_net_banner).as_deref(),
            Some(agy_net_banner)
        );
        assert!(
            detect_acp_executor_error("Normal answer mentioning agent executor error: fixed.")
                .is_none()
        );
        assert!(detect_acp_executor_error(
            "All three tools compare mid-thread HTTP 429 failover and 5-hour quota limits."
        )
        .is_none());

        assert!(extract_prompt_result_error(&json!({"stopReason": "error"})).is_some());
        assert!(
            extract_prompt_result_error(&json!({"stopReason": "end_turn", "isError": true}))
                .is_some()
        );
        assert!(extract_prompt_result_error(&json!({"stopReason": "end_turn"})).is_none());

        assert!(extract_session_update_error(&json!({
            "update": {"sessionUpdate": "error", "message": "toolbox build failed"}
        }))
        .is_some());
        assert!(extract_session_update_error(&json!({
            "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "ok"}}
        }))
        .is_none());
    }

    #[test]
    fn tool_display_title_extracts_target_paths_when_title_echoes_tool_name() {
        let raw_input_update = json!({
            "name": "read_file",
            "title": "read_file",
            "rawInput": {
                "Path": "/home/user/Documents/morpheus/morpheus-core/src/sight.rs",
                "StartLine": 180
            }
        });
        assert_eq!(
            tool_display_title(&raw_input_update, &json!({}), "read_file"),
            "morpheus-core/src/sight.rs:L180"
        );

        let locations_update = json!({
            "name": "read_file",
            "locations": [{"path": "/tmp/ws/morpheus-core/src/grant.rs", "line": 1}]
        });
        assert_eq!(
            tool_display_title(&locations_update, &json!({}), "read_file"),
            "morpheus-core/src/grant.rs"
        );

        let explicit_update = json!({
            "name": "run_command",
            "title": "rg -n morpheus",
            "rawInput": {"CommandLine": "rg -n morpheus src/"}
        });
        assert_eq!(
            tool_display_title(&explicit_update, &json!({}), "run_command"),
            "rg -n morpheus"
        );
    }
}
