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

use crate::error::{Result, RuntimeError};
use crate::providers::ImagePart;
use morpheus_core::ShapedMetrics;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// The ACP protocol version Morpheus advertises in `initialize`.
pub const ACP_PROTOCOL_VERSION: u64 = 1;
/// Client identity reported to the agent.
pub const ACP_CLIENT_NAME: &str = "morpheus";
/// Client version reported to the agent.
pub const ACP_CLIENT_VERSION: &str = "0.1.0";

/// JSON-RPC ids used by the three requests the client sends.
const INITIALIZE_ID: u64 = 1;
const SESSION_NEW_ID: u64 = 2;
const SESSION_PROMPT_ID: u64 = 3;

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
    ToolStart { name: String, title: String },
    ToolEnd { name: String, ok: bool },
    Commands(Vec<(String, String)>),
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
) -> Result<AcpRunResult> {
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

    // Drain stderr concurrently so a chatty agent can never fill the pipe and
    // deadlock the session.
    let stderr_handle = std::thread::spawn(move || read_to_string(stderr));

    let mut wire = Wire::new(stdin, stdout);

    wire.send(&json!({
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
    }))?;
    wire.expect_response(INITIALIZE_ID, "initialize")?;

    let abs_cwd = absolute(cwd)?;
    wire.send(&json!({
        "jsonrpc": "2.0",
        "id": SESSION_NEW_ID,
        "method": "session/new",
        "params": {
            "cwd": abs_cwd,
            "mcpServers": [],
        },
    }))?;
    let session_response = wire.expect_response(SESSION_NEW_ID, "session/new")?;
    let session_id = extract_session_id(&session_response).ok_or_else(|| {
        RuntimeError::Adapter("ACP session/new response has no result.sessionId".into())
    })?;

    wire.send(&json!({
        "jsonrpc": "2.0",
        "id": SESSION_PROMPT_ID,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{"type": "text", "text": prompt}],
        },
    }))?;
    let prompt_response = wire.expect_response(SESSION_PROMPT_ID, "session/prompt")?;

    // Most ACP agents stream every token as `session/update`; a few return the
    // final text only in the response. Prefer what was streamed, then fall
    // back to the response.
    if wire.text.is_empty() {
        if let Some(result) = prompt_response.get("result") {
            if let Some(text) = extract_final_text(result) {
                wire.text = text;
            }
        }
    }

    wire.close_stdin();
    let status = guard.wait()?;
    let stderr = stderr_handle.join().unwrap_or_default();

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
    /// `None` once stdin is intentionally closed (including from [`Drop`]).
    stdin: Option<ChildStdin>,
    session_id: String,
    next_id: u64,
    stderr: Arc<Mutex<String>>,
    stderr_thread: Option<JoinHandle<()>>,
    permission_requests: usize,
    supports_images: bool,
}

impl AcpSession {
    /// Spawn an ACP agent and complete the handshake: `initialize` with id 1,
    /// then `session/new` with id 2. The first prompt uses id 3.
    pub fn spawn(program: &str, args: &[String], cwd: &Path) -> Result<Self> {
        let mut child = Command::new(program)
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                RuntimeError::Adapter(format!("spawn ACP agent {program}: {error}"))
            })?;

        let (stdin, stdout, stderr) =
            match (child.stdin.take(), child.stdout.take(), child.stderr.take()) {
                (Some(stdin), Some(stdout), Some(stderr)) => (stdin, stdout, stderr),
                _ => {
                    // Never leave a spawned child behind if its pipes could not
                    // be taken over.
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(RuntimeError::Adapter(
                        "ACP child is missing a stdio pipe".into(),
                    ));
                }
            };

        // Drain stderr concurrently so a chatty agent can never fill the pipe
        // and deadlock the session.
        let stderr_text = Arc::new(Mutex::new(String::new()));
        let sink = Arc::clone(&stderr_text);
        let stderr_thread = std::thread::spawn(move || {
            let mut reader = BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if let Ok(mut text) = sink.lock() {
                            text.push_str(&line);
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        let mut session = Self {
            child,
            reader: BufReader::new(stdout),
            stdin: Some(stdin),
            session_id: String::new(),
            next_id: SESSION_PROMPT_ID,
            stderr: stderr_text,
            stderr_thread: Some(stderr_thread),
            permission_requests: 0,
            supports_images: false,
        };

        session.send(&json!({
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
        }))?;
        let init_response = session.expect_response(INITIALIZE_ID, "initialize")?;
        session.supports_images = extract_supports_images(&init_response);

        let abs_cwd = absolute(cwd)?;
        session.send(&json!({
            "jsonrpc": "2.0",
            "id": SESSION_NEW_ID,
            "method": "session/new",
            "params": {
                "cwd": abs_cwd,
                "mcpServers": [],
            },
        }))?;
        let response = session.expect_response(SESSION_NEW_ID, "session/new")?;
        session.session_id = extract_session_id(&response).ok_or_else(|| {
            RuntimeError::Adapter("ACP session/new response has no result.sessionId".into())
        })?;

        Ok(session)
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
    pub fn prompt_events_with_images<F>(
        &mut self,
        prompt: &str,
        images: &[ImagePart],
        mut on_event: F,
    ) -> Result<String>
    where
        F: FnMut(AcpEvent),
    {
        let id = self.next_id;
        self.next_id += 1;
        self.permission_requests = 0;

        let blocks = build_acp_prompt_blocks(prompt, images);

        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/prompt",
            "params": {
                "sessionId": self.session_id,
                "prompt": blocks,
            },
        }))?;

        let mut text = String::new();
        loop {
            let event = self.next_event()?.ok_or_else(|| {
                RuntimeError::Adapter(format!(
                    "ACP agent closed stdout before responding to session/prompt (id {id})"
                ))
            })?;

            if response_id(&event) == Some(id) {
                if let Some(error) = event.get("error") {
                    let message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error");
                    let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
                    return Err(RuntimeError::Adapter(format!(
                        "ACP session/prompt failed ({code}): {message}"
                    )));
                }
                // A few agents return the final text only in the response.
                if text.is_empty() {
                    if let Some(result) = event.get("result") {
                        if let Some(final_text) = extract_final_text(result) {
                            text = final_text;
                        }
                    }
                }
                return Ok(text);
            }

            let Some(method_name) = event.get("method").and_then(Value::as_str) else {
                continue;
            };
            if event.get("id").is_some() {
                self.answer_server_request(&event, method_name)?;
            } else if method_name == "session/update" {
                let Some(params) = event.get("params") else {
                    continue;
                };
                if let Some(update) = params.get("update") {
                    match update.get("sessionUpdate").and_then(Value::as_str) {
                        Some("agent_thought_chunk") => {
                            if let Some(chunk) = update_text(update) {
                                on_event(AcpEvent::Thought(chunk));
                            }
                            continue;
                        }
                        Some("tool_call") => {
                            let name = tool_field(update, params, "name")
                                .unwrap_or_else(|| "tool".to_string());
                            let title = tool_field(update, params, "title")
                                .unwrap_or_else(|| name.clone());
                            on_event(AcpEvent::ToolStart { name, title });
                            continue;
                        }
                        Some("tool_call_update") => {
                            let ok = match update.get("status").and_then(Value::as_str) {
                                Some("completed" | "done" | "success") => Some(true),
                                Some("failed" | "error" | "cancelled") => Some(false),
                                _ => None,
                            };
                            if let Some(ok) = ok {
                                let name = tool_field(update, params, "name")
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
                        _ => {}
                    }
                }
                if let Some(chunk) = extract_update_text(params) {
                    text.push_str(&chunk);
                    on_event(AcpEvent::Text(chunk));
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
        if self.send(&message).is_err() {
            return false;
        }

        loop {
            match self.next_event() {
                Ok(Some(event)) => {
                    if response_id(&event) == Some(id) {
                        return event.get("result").is_some() && event.get("error").is_none();
                    }
                    // Answer any server-to-client request so the agent cannot
                    // stall waiting on us.
                    if let Some(method_name) = event.get("method").and_then(Value::as_str) {
                        if event.get("id").is_some()
                            && self.answer_server_request(&event, method_name).is_err()
                        {
                            return false;
                        }
                    }
                }
                Ok(None) | Err(_) => return false,
            }
        }
    }

    /// The ACP session id established by `session/new`.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Whether the child process is still running.
    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// A snapshot of everything drained from the child's stderr so far.
    pub fn stderr(&self) -> String {
        self.stderr
            .lock()
            .map(|text| text.clone())
            .unwrap_or_default()
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| RuntimeError::Adapter("ACP stdin is closed".into()))?;
        write_message(stdin, message)
    }

    fn next_event(&mut self) -> Result<Option<Value>> {
        read_json_event(&mut self.reader)
    }

    /// Read until the response whose `id` matches, answering any server-to-
    /// client request on the way.
    fn expect_response(&mut self, id: u64, method: &str) -> Result<Value> {
        loop {
            let event = self.next_event()?.ok_or_else(|| {
                RuntimeError::Adapter(format!(
                    "ACP agent closed stdout before responding to {method} (id {id})"
                ))
            })?;

            if response_id(&event) == Some(id) {
                if let Some(error) = event.get("error") {
                    let message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error");
                    let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
                    return Err(RuntimeError::Adapter(format!(
                        "ACP {method} failed ({code}): {message}"
                    )));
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
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| RuntimeError::Adapter("ACP stdin is closed".into()))?;
        answer_server_request(stdin, &mut self.permission_requests, event, method)
    }
}

impl Drop for AcpSession {
    fn drop(&mut self) {
        // Close stdin first: a well-behaved agent sees EOF and exits cleanly.
        self.stdin.take();

        let mut exited = false;
        for _ in 0..20 {
            match self.child.try_wait() {
                Ok(Some(_)) => {
                    exited = true;
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        if !exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }

        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Write one JSON object followed by a newline, then flush.
fn write_message(stdin: &mut ChildStdin, message: &Value) -> Result<()> {
    serde_json::to_writer(&mut *stdin, message)?;
    stdin.write_all(b"\n")?;
    stdin.flush()?;
    Ok(())
}

/// Read the next parsed JSON-RPC message, skipping blank and non-JSON lines
/// (some agents log progress to stdout).
fn read_json_event(reader: &mut BufReader<ChildStdout>) -> Result<Option<Value>> {
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            return Ok(None);
        }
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

/// Answer a server-to-client JSON-RPC request. Permission requests are always
/// refused with the ACP `cancelled` outcome; unknown methods get a JSON-RPC
/// error so the agent can continue instead of hanging.
fn answer_server_request(
    stdin: &mut ChildStdin,
    permission_requests: &mut usize,
    event: &Value,
    method: &str,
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
            // Headless Morpheus never auto-approves a tool. Cancelling is the
            // ACP-defined refusal outcome; the agent decides whether to
            // continue without the tool or end the turn.
            write_message(
                stdin,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "outcome": {"outcome": "cancelled"},
                    },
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

fn absolute(cwd: &Path) -> Result<String> {
    let path = if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        std::env::current_dir()?.join(cwd)
    };
    Ok(path.to_string_lossy().into_owned())
}

fn read_to_string<R: Read>(mut reader: R) -> String {
    let mut bytes = Vec::new();
    let _ = std::io::copy(&mut reader, &mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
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

/// The text of an `agent_thought_chunk` update: `content.text` or `text`.
fn update_text(update: &Value) -> Option<String> {
    if let Some(content) = update.get("content") {
        if let Some(text) = blocks_text(content) {
            return Some(text);
        }
    }
    update.get("text").and_then(Value::as_str).map(str::to_string)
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

/// One live stdio wire. Reads are line-oriented; writes are one JSON object
/// per line, flushed immediately.
struct Wire {
    reader: BufReader<std::process::ChildStdout>,
    stdin: Option<ChildStdin>,
    raw_events: Vec<Value>,
    text: String,
    permission_requests: usize,
}

impl Wire {
    fn new(stdin: ChildStdin, stdout: std::process::ChildStdout) -> Self {
        Self {
            reader: BufReader::new(stdout),
            stdin: Some(stdin),
            raw_events: Vec::new(),
            text: String::new(),
            permission_requests: 0,
        }
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| RuntimeError::Adapter("ACP stdin is closed".into()))?;
        write_message(stdin, message)
    }

    fn close_stdin(&mut self) {
        self.stdin.take();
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
        loop {
            let event = self.next_event()?.ok_or_else(|| {
                RuntimeError::Adapter(format!(
                    "ACP agent closed stdout before responding to {method} (id {id})"
                ))
            })?;

            if response_id(&event) == Some(id) {
                if let Some(error) = event.get("error") {
                    let message = error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error");
                    let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
                    return Err(RuntimeError::Adapter(format!(
                        "ACP {method} failed ({code}): {message}"
                    )));
                }
                return Ok(event);
            }

            let Some(method_name) = event.get("method").and_then(Value::as_str) else {
                continue;
            };
            if event.get("id").is_some() {
                self.answer_server_request(&event, method_name)?;
            } else {
                self.collect_notification(method_name, &event);
            }
        }
    }

    fn answer_server_request(&mut self, event: &Value, method: &str) -> Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| RuntimeError::Adapter("ACP stdin is closed".into()))?;
        answer_server_request(stdin, &mut self.permission_requests, event, method)
    }

    fn collect_notification(&mut self, method: &str, event: &Value) {
        if method != "session/update" {
            return;
        }
        let Some(params) = event.get("params") else {
            return;
        };
        if let Some(text) = extract_update_text(params) {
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
}

impl ChildGuard {
    fn spawn(program: &str, args: &[String], cwd: &Path) -> Result<Self> {
        let child = Command::new(program)
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                RuntimeError::Adapter(format!("spawn ACP agent {program}: {error}"))
            })?;
        Ok(Self { child: Some(child) })
    }

    fn child_mut(&mut self) -> Option<&mut Child> {
        self.child.as_mut()
    }

    fn wait(&mut self) -> Result<std::process::ExitStatus> {
        let mut child = self
            .child
            .take()
            .ok_or_else(|| RuntimeError::Adapter("ACP child was already reaped".into()))?;
        child
            .wait()
            .map_err(|error| RuntimeError::Adapter(format!("wait ACP agent: {error}")))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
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
        let result = run_acp_prompt(
            script.to_str().unwrap(),
            &[],
            &dir,
            "say hello",
            "req_acp_mock",
            metrics(),
        )
        .unwrap();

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
    fn acp_session_serves_two_turns_on_one_warm_process() {
        let dir = crate::test_support::temp_dir("acp-session");
        let script = write_multi_turn_mock(&dir);

        let mut session = AcpSession::spawn("python3", &[script.to_string_lossy().into_owned()], &dir).unwrap();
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

        let mut session = AcpSession::spawn("python3", &[script.to_string_lossy().into_owned()], &dir).unwrap();
        assert!(session.set_model("good-model"), "acknowledged switch is true");
        assert!(
            !session.set_model("bad-model"),
            "a JSON-RPC error is reported as false, not a fatal error"
        );
        assert!(session.is_alive(), "a rejected switch must not break the session");

        // The session must still serve a prompt turn after the failed switch.
        let mut chunks: Vec<String> = Vec::new();
        let text = session
            .prompt_streaming("after the switch", |chunk| {
                chunks.push(chunk.to_string())
            })
            .unwrap();
        assert_eq!(text, "still here");
        assert_eq!(chunks, vec!["still here".to_string()]);

        drop(session);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prompt_events_streams_thoughts_tool_activity_and_text_in_order() {
        let dir = crate::test_support::temp_dir("acp-events");
        let script = write_events_mock(&dir);

        let mut session = AcpSession::spawn("python3", &[script.to_string_lossy().into_owned()], &dir).unwrap();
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

        let mut session = AcpSession::spawn("python3", &[script.to_string_lossy().into_owned()], &dir).unwrap();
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
}
