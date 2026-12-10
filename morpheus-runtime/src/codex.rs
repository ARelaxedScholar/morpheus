//! Codex `app-server` client (JSON-RPC 2.0 over stdio).
//!
//! Codex's headless `codex exec --json` interface has no approval bridge: gated
//! calls fail closed and the operator never sees a card. `codex app-server`
//! keeps a warm JSON-RPC session and sends real approval *requests*
//! (`item/commandExecution/requestApproval`, `item/fileChange/requestApproval`)
//! that we can answer. This module speaks that protocol and maps it onto the
//! same [`AcpEvent`]/[`AcpPermissionRequest`] surface the TUI already renders.
//!
//! Protocol verified against `codex-cli 0.174.0` and its generated JSON schema:
//! `initialize` → `thread/start` → `turn/start`, streaming
//! `item/agentMessage/delta`, ending on `turn/completed`.

use crate::acp::{
    AcpEvent, AcpPermissionAnswer, AcpPermissionOption, AcpPermissionRequest, ContextUsage,
};
use crate::adapters::PermissionPosture;
use crate::error::{Result, RuntimeError};
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);

const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Default)]
struct CodexTurnState {
    thread_id: Option<String>,
    turn_id: Option<String>,
}

/// A cheap, non-blocking handle the UI can use to interrupt a running turn
/// without waiting on the session mutex the worker holds.
#[derive(Clone)]
pub struct CodexCancelHandle {
    pid: u32,
    stdin: Arc<Mutex<ChildStdin>>,
    state: Arc<Mutex<CodexTurnState>>,
}

impl CodexCancelHandle {
    /// Best-effort `turn/interrupt`. False means the ids are not known yet (or
    /// the write failed), and the caller should escalate to [`Self::terminate`].
    pub fn cancel(&self) -> bool {
        let ids = self
            .state
            .lock()
            .ok()
            .and_then(|state| Some((state.thread_id.clone()?, state.turn_id.clone()?)));
        let Some((thread_id, turn_id)) = ids else {
            return false;
        };
        let message = json!({
            "jsonrpc": "2.0",
            "id": "morpheus-interrupt",
            "method": "turn/interrupt",
            "params": {"threadId": thread_id, "turnId": turn_id}
        });
        let Ok(line) = serde_json::to_string(&message) else {
            return false;
        };
        if let Ok(mut stdin) = self.stdin.lock() {
            return stdin
                .write_all(line.as_bytes())
                .and_then(|_| stdin.write_all(b"\n"))
                .and_then(|_| stdin.flush())
                .is_ok();
        }
        false
    }

    /// Coarse fallback when the protocol interrupt cannot be delivered.
    pub fn terminate(&self) {
        #[cfg(unix)]
        {
            let _ = std::process::Command::new("kill")
                .args(["-TERM", &self.pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// One live `codex app-server` process.
pub struct CodexSession {
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    state: Arc<Mutex<CodexTurnState>>,
}

impl CodexSession {
    /// Spawn `codex app-server` and complete the `initialize` handshake.
    pub fn spawn(dir: &Path) -> Result<Self> {
        Self::spawn_with("codex", &["app-server"], dir)
    }

    /// Spawn an explicit command that speaks the app-server protocol. Tests use
    /// this with a Python mock; production always goes through [`Self::spawn`].
    pub fn spawn_with(program: &str, args: &[&str], dir: &Path) -> Result<Self> {
        let mut child = Command::new(program)
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                RuntimeError::Adapter(format!("spawn {program}: {error}"))
            })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| RuntimeError::Adapter("codex app-server has no stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RuntimeError::Adapter("codex app-server has no stdout".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| RuntimeError::Adapter("codex app-server has no stderr".into()))?;
        // Never let a chatty server fill the pipe and deadlock the session.
        std::thread::spawn(move || {
            let mut sink = Vec::new();
            let _ = BufReader::new(stderr).read_to_end(&mut sink);
        });

        let mut session = Self {
            child,
            stdin: Arc::new(Mutex::new(stdin)),
            stdout: BufReader::new(stdout),
            next_id: NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed) * 1000,
            state: Arc::new(Mutex::new(CodexTurnState::default())),
        };
        session.call(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "morpheus",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        )?;
        Ok(session)
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn cancel_handle(&self) -> CodexCancelHandle {
        CodexCancelHandle {
            pid: self.child.id(),
            stdin: Arc::clone(&self.stdin),
            state: Arc::clone(&self.state),
        }
    }

    /// Whether the app-server process is still running.
    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Start (or reuse) the conversation thread for this session.
    pub fn start_thread(
        &mut self,
        cwd: &Path,
        model: &str,
        posture: PermissionPosture,
        effort: Option<&str>,
    ) -> Result<String> {
        if let Some(id) = self
            .state
            .lock()
            .ok()
            .and_then(|state| state.thread_id.clone())
        {
            return Ok(id);
        }
        let mut params = json!({
            "cwd": cwd.to_string_lossy(),
            "approvalPolicy": approval_policy(posture),
            "sandbox": sandbox_mode(posture),
        });
        if !model.trim().is_empty() {
            params["model"] = json!(model);
        }
        if let Some(effort) = effort.filter(|value| !value.trim().is_empty()) {
            params["effort"] = json!(effort);
        }
        let response = self.call("thread/start", params)?;
        let id = response
            .pointer("/thread/id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                RuntimeError::Adapter("thread/start response has no thread.id".into())
            })?
            .to_string();
        if let Ok(mut state) = self.state.lock() {
            state.thread_id = Some(id.clone());
        }
        Ok(id)
    }

    /// Run one turn, streaming text/tool events and answering approval requests.
    #[allow(clippy::too_many_arguments)]
    pub fn prompt_streaming_answering(
        &mut self,
        cwd: &Path,
        model: &str,
        effort: Option<&str>,
        posture: PermissionPosture,
        prompt: &str,
        mut on_event: impl FnMut(AcpEvent),
        mut on_permission: impl FnMut(AcpPermissionRequest) -> AcpPermissionAnswer,
    ) -> Result<String> {
        let thread_id = self.start_thread(cwd, model, posture, effort)?;
        let request_id = self.send_request(
            "turn/start",
            json!({
                "threadId": thread_id,
                "input": [{"type": "text", "text": prompt}],
                "approvalPolicy": approval_policy(posture),
                "sandbox": sandbox_mode(posture),
            }),
        )?;
        if let Ok(mut state) = self.state.lock() {
            state.turn_id = None;
        }
        let mut text = String::new();
        let mut final_text: Option<String> = None;
        loop {
            let message = self.read_message()?;
            if message.get("id").is_some() && message.get("method").is_none() {
                // Response to turn/start (or an earlier request).
                if message["id"] == json!(request_id) {
                    if let Some(error) = message.get("error") {
                        return Err(RuntimeError::Adapter(format!(
                            "turn/start failed: {error}"
                        )));
                    }
                    if let Some(turn_id) = message
                        .pointer("/result/turn/id")
                        .and_then(Value::as_str)
                    {
                        if let Ok(mut state) = self.state.lock() {
                            state.turn_id = Some(turn_id.to_string());
                        }
                    }
                }
                continue;
            }
            let Some(method) = message.get("method").and_then(Value::as_str) else {
                continue;
            };
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            if message.get("id").is_some() {
                // Server → client request. Answer approvals; refuse the rest
                // explicitly instead of hanging the turn.
                let reply = match method {
                    "item/commandExecution/requestApproval" => {
                        let request = command_approval_request(&params);
                        let answer = on_permission(request);
                        json!({
                            "decision": command_decision(&answer)
                        })
                    }
                    "item/fileChange/requestApproval" => {
                        let request = file_change_approval_request(&params);
                        let answer = on_permission(request);
                        json!({
                            "decision": file_decision(&answer)
                        })
                    }
                    other => {
                        self.reply_error(
                            message.get("id").cloned().unwrap_or(Value::Null),
                            -32601,
                            &format!("{other} is not supported by the Morpheus client"),
                        )?;
                        continue;
                    }
                };
                self.reply(message.get("id").cloned().unwrap_or(Value::Null), reply)?;
                continue;
            }
            match method {
                "turn/started" => {
                    if let Some(turn_id) = params.pointer("/turn/id").and_then(Value::as_str) {
                        if let Ok(mut state) = self.state.lock() {
                            if state.turn_id.is_none() {
                                state.turn_id = Some(turn_id.to_string());
                            }
                        }
                    }
                }
                "item/agentMessage/delta" => {
                    if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                        if !delta.is_empty() {
                            text.push_str(delta);
                            on_event(AcpEvent::Text(delta.to_string()));
                        }
                    }
                }
                "item/reasoning/textDelta" | "item/reasoning/summaryTextDelta" => {
                    if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                        if !delta.is_empty() {
                            on_event(AcpEvent::Thought(delta.to_string()));
                        }
                    }
                }
                "item/started" => {
                    if let Some(item) = params.get("item") {
                        if let Some((name, title)) = tool_item(item) {
                            on_event(AcpEvent::ToolStart { name, title });
                        }
                    }
                }
                "item/completed" => {
                    if let Some(item) = params.get("item") {
                        if let Some((name, _)) = tool_item(item) {
                            let ok = item.get("status").and_then(Value::as_str)
                                != Some("failed");
                            on_event(AcpEvent::ToolEnd { name, ok });
                        }
                        if item.get("type").and_then(Value::as_str) == Some("agentMessage") {
                            if let Some(raw) = item.get("text").and_then(Value::as_str) {
                                if !raw.is_empty() {
                                    final_text = Some(raw.to_string());
                                }
                            }
                        }
                    }
                }
                "thread/tokenUsage/updated" => {
                    if let Some(usage) = params.get("tokenUsage") {
                        let last = usage.get("last").unwrap_or(usage);
                        let field = |key: &str| {
                            last.get(key).and_then(Value::as_u64).unwrap_or(0)
                        };
                        on_event(AcpEvent::Usage(ContextUsage {
                            input_tokens: field("inputTokens"),
                            output_tokens: field("outputTokens"),
                            cached_input_tokens: field("cachedInputTokens"),
                            total_tokens: field("totalTokens"),
                            window_tokens: usage
                                .get("modelContextWindow")
                                .and_then(Value::as_u64),
                        }));
                    }
                }
                "turn/completed" => {
                    if let Some(turn) = params.get("turn") {
                        if let Some(error) = turn.get("error").filter(|value| !value.is_null()) {
                            return Err(RuntimeError::Adapter(format!(
                                "codex turn failed: {error}"
                            )));
                        }
                        if text.is_empty() {
                            if let Some(raw) = final_agent_message(turn) {
                                text = raw;
                            }
                        }
                        if text.is_empty() {
                            if let Some(raw) = final_text.take() {
                                text = raw;
                            }
                        }
                    }
                    break;
                }
                "error" => {
                    let detail = params
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("codex app-server error");
                    return Err(RuntimeError::Adapter(detail.to_string()));
                }
                _ => {}
            }
        }
        Ok(text)
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.send_request(method, params)?;
        loop {
            let message = self.read_message()?;
            if message.get("id") == Some(&json!(id)) && message.get("method").is_none() {
                if let Some(error) = message.get("error") {
                    return Err(RuntimeError::Adapter(format!("{method} failed: {error}")));
                }
                return Ok(message.get("result").cloned().unwrap_or(Value::Null));
            }
            // Ignore unrelated notifications/requests while waiting.
        }
    }

    fn send_request(&mut self, method: &str, params: Value) -> Result<u64> {
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        Ok(id)
    }

    fn reply(&mut self, id: Value, result: Value) -> Result<()> {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    fn reply_error(&mut self, id: Value, code: i64, message: &str) -> Result<()> {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message}
        }))
    }

    fn send(&mut self, message: Value) -> Result<()> {
        let line = serde_json::to_string(&message)?;
        let mut stdin = self
            .stdin
            .lock()
            .map_err(|_| RuntimeError::Adapter("codex stdin poisoned".into()))?;
        stdin
            .write_all(line.as_bytes())
            .and_then(|_| stdin.write_all(b"\n"))
            .and_then(|_| stdin.flush())
            .map_err(|error| RuntimeError::Adapter(format!("write to codex: {error}")))
    }

    fn read_message(&mut self) -> Result<Value> {
        loop {
            let mut line = String::new();
            let read = self
                .stdout
                .read_line(&mut line)
                .map_err(|error| RuntimeError::Adapter(format!("read from codex: {error}")))?;
            if read == 0 {
                return Err(RuntimeError::Adapter(
                    "codex app-server closed the connection".into(),
                ));
            }
            if line.len() > MAX_LINE_BYTES {
                return Err(RuntimeError::Adapter("codex message exceeded 16 MiB".into()));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            return serde_json::from_str(trimmed).map_err(|error| {
                RuntimeError::Adapter(format!("codex sent invalid JSON: {error}"))
            });
        }
    }
}

impl Drop for CodexSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn approval_policy(posture: PermissionPosture) -> &'static str {
    match posture {
        PermissionPosture::Reject => "never",
        PermissionPosture::Ask => "untrusted",
        PermissionPosture::Allow => "never",
    }
}

fn sandbox_mode(posture: PermissionPosture) -> &'static str {
    match posture {
        PermissionPosture::Reject => "read-only",
        PermissionPosture::Ask => "workspace-write",
        PermissionPosture::Allow => "danger-full-access",
    }
}

fn tool_item(item: &Value) -> Option<(String, String)> {
    let kind = item.get("type").and_then(Value::as_str)?;
    let name = match kind {
        "commandExecution" => "shell".to_string(),
        "fileChange" => "apply_patch".to_string(),
        "mcpToolCall" => item
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("mcp")
            .to_string(),
        "webSearch" => "web_search".to_string(),
        _ => return None,
    };
    let title = item
        .get("command")
        .or_else(|| item.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            item.get("tool")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| kind.to_string());
    let title = if title.chars().count() > 200 {
        title.chars().take(200).collect()
    } else {
        title
    };
    Some((name, title))
}

fn final_agent_message(turn: &Value) -> Option<String> {
    turn.get("items")?
        .as_array()?
        .iter()
        .rev()
        .find(|item| item.get("type").and_then(Value::as_str) == Some("agentMessage"))
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_string)
}

fn permission_options() -> Vec<AcpPermissionOption> {
    vec![
        AcpPermissionOption {
            option_id: "accept".into(),
            name: "Allow once".into(),
            kind: Some("allow_once".into()),
        },
        AcpPermissionOption {
            option_id: "acceptForSession".into(),
            name: "Allow for session".into(),
            kind: Some("allow_session".into()),
        },
        AcpPermissionOption {
            option_id: "decline".into(),
            name: "Deny".into(),
            kind: Some("reject_once".into()),
        },
        AcpPermissionOption {
            option_id: "cancel".into(),
            name: "Cancel turn".into(),
            kind: Some("reject_once".into()),
        },
    ]
}

fn command_approval_request(params: &Value) -> AcpPermissionRequest {
    let command = params
        .get("command")
        .and_then(Value::as_str)
        .or_else(|| params.get("reason").and_then(Value::as_str))
        .unwrap_or("command execution");
    AcpPermissionRequest {
        title: format!("run {command}"),
        tool_name: Some("shell".into()),
        tool_kind: Some("execute".into()),
        options: permission_options(),
    }
}

fn file_change_approval_request(params: &Value) -> AcpPermissionRequest {
    let reason = params
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("apply file changes");
    AcpPermissionRequest {
        title: reason.to_string(),
        tool_name: Some("apply_patch".into()),
        tool_kind: Some("edit".into()),
        options: permission_options(),
    }
}

fn command_decision(answer: &AcpPermissionAnswer) -> &'static str {
    match answer {
        AcpPermissionAnswer::Selected(id) if id == "accept" => "accept",
        AcpPermissionAnswer::Selected(id) if id == "acceptForSession" => "acceptForSession",
        AcpPermissionAnswer::Selected(id) if id == "cancel" => "cancel",
        _ => "decline",
    }
}

fn file_decision(answer: &AcpPermissionAnswer) -> &'static str {
    command_decision(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "morpheus-codex-{tag}-{}-{}",
            std::process::id(),
            crate::now_unix_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A protocol mock: initialize, thread/start, turn/start, streaming text,
    /// one command approval request, then turn/completed.
    fn write_mock(dir: &Path) -> PathBuf {
        let script = dir.join("mock_codex_app_server.py");
        std::fs::write(
            &script,
            r#"import json, sys
def send(o):
    print(json.dumps(o), flush=True)
thread = "th_1"
turn = "tu_1"
for line in sys.stdin:
    m = json.loads(line)
    if m.get("method") == "initialize":
        send({"jsonrpc":"2.0","id":m["id"],"result":{"userAgent":"mock"}})
    elif m.get("method") == "thread/start":
        send({"jsonrpc":"2.0","id":m["id"],"result":{"thread":{"id":thread}}})
        send({"jsonrpc":"2.0","method":"thread/started","params":{"thread":{"id":thread}}})
    elif m.get("method") == "turn/start":
        send({"jsonrpc":"2.0","id":m["id"],"result":{"turn":{"id":turn,"status":"inProgress"}}})
        send({"jsonrpc":"2.0","method":"turn/started","params":{"threadId":thread,"turn":{"id":turn}}})
        send({"jsonrpc":"2.0","method":"item/started","params":{"item":{"type":"commandExecution","id":"c1","command":"echo hi"}}})
        send({"jsonrpc":"2.0","id":99,"method":"item/commandExecution/requestApproval","params":{"threadId":thread,"turnId":turn,"command":"echo hi"}})
        # Wait for the approval response before continuing.
        while True:
            reply = json.loads(sys.stdin.readline())
            if reply.get("id") == 99:
                send({"jsonrpc":"2.0","method":"item/completed","params":{"item":{"type":"commandExecution","id":"c1","status":"completed"}}})
                break
        send({"jsonrpc":"2.0","method":"item/started","params":{"item":{"type":"agentMessage","id":"m1","text":""}}})
        send({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"hel"}})
        send({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"lo"}})
        send({"jsonrpc":"2.0","method":"item/completed","params":{"item":{"type":"agentMessage","id":"m1","text":"hello"}}})
        send({"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"threadId":thread,"turnId":turn,"tokenUsage":{"last":{"totalTokens":12000,"inputTokens":11000,"cachedInputTokens":1000,"cacheWriteInputTokens":0,"outputTokens":1000,"reasoningOutputTokens":0},"total":{"totalTokens":12000,"inputTokens":11000,"cachedInputTokens":1000,"cacheWriteInputTokens":0,"outputTokens":1000,"reasoningOutputTokens":0},"modelContextWindow":128000}}})
        send({"jsonrpc":"2.0","method":"turn/completed","params":{"threadId":thread,"turn":{"id":turn,"status":"completed","items":[{"type":"agentMessage","id":"m1","text":"hello"}]}}})
    elif m.get("method") == "turn/interrupt":
        send({"jsonrpc":"2.0","id":m["id"],"result":{}})
"#,
        )
        .unwrap();
        script
    }

    #[test]
    fn streams_deltas_and_answers_a_command_approval() {
        let dir = temp_dir("mock");
        let script = write_mock(&dir);
        let script_arg = script.to_string_lossy().into_owned();
        let mut session =
            CodexSession::spawn_with("python3", &[&script_arg], dir.as_path()).unwrap();
        let mut text = String::new();
        let mut tools = Vec::new();
        let mut usage: Option<ContextUsage> = None;
        let mut approvals = 0usize;
        let reply = session
            .prompt_streaming_answering(
                dir.as_path(),
                "mock-model",
                None,
                PermissionPosture::Allow,
                "do it",
                |event| match event {
                    AcpEvent::Text(delta) => text.push_str(&delta),
                    AcpEvent::ToolStart { name, .. } => tools.push(name),
                    AcpEvent::Usage(update) => usage = Some(update),
                    _ => {}
                },
                |request| {
                    assert_eq!(request.tool_name.as_deref(), Some("shell"));
                    approvals += 1;
                    AcpPermissionAnswer::Selected("accept".into())
                },
            )
            .unwrap();
        assert_eq!(text, "hello");
        assert_eq!(reply, "hello");
        assert_eq!(approvals, 1, "one approval card surfaced");
        assert_eq!(tools, vec!["shell".to_string()]);
        let usage = usage.expect("token usage notification");
        assert_eq!(usage.input_tokens, 11000);
        assert_eq!(usage.output_tokens, 1000);
        assert_eq!(usage.window_tokens, Some(128000));
        assert_eq!(usage.used_tokens(), 12000);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "requires an authenticated codex CLI"]
    fn live_codex_app_server_round_trip() {
        let dir = temp_dir("live");
        let mut session = CodexSession::spawn(dir.as_path()).unwrap();
        let text = session
            .prompt_streaming_answering(
                dir.as_path(),
                "",
                None,
                PermissionPosture::Reject,
                "Reply with exactly: ok",
                |_| {},
                |_| AcpPermissionAnswer::Cancelled,
            )
            .unwrap();
        assert!(text.to_lowercase().contains("ok"), "got {text:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn approval_decisions_map_to_codex_vocabulary() {
        let accept = AcpPermissionAnswer::Selected("accept".into());
        assert_eq!(command_decision(&accept), "accept");
        let session = AcpPermissionAnswer::Selected("acceptForSession".into());
        assert_eq!(command_decision(&session), "acceptForSession");
        assert_eq!(command_decision(&AcpPermissionAnswer::Cancelled), "decline");
    }

    #[test]
    fn tool_items_map_to_tui_pills() {
        let (name, title) = tool_item(&json!({
            "type": "commandExecution",
            "command": "cargo test"
        }))
        .unwrap();
        assert_eq!(name, "shell");
        assert_eq!(title, "cargo test");
        let (name, _) = tool_item(&json!({"type": "fileChange"})).unwrap();
        assert_eq!(name, "apply_patch");
    }

    fn spawn_mock(dir: &Path, name: &str, body: &str) -> CodexSession {
        let script = dir.join(format!("{name}.py"));
        std::fs::write(&script, body).unwrap();
        let arg = script.to_string_lossy().into_owned();
        CodexSession::spawn_with("python3", &[&arg], dir).unwrap()
    }

    #[test]
    fn decline_is_sent_as_decline() {
        let dir = temp_dir("decline");
        let mut session = spawn_mock(
            &dir,
            "decline",
            r#"import json,sys
thread="th";turn="tu"
def send(o): print(json.dumps(o),flush=True)
for line in sys.stdin:
    m=json.loads(line); meth=m.get("method")
    if meth=="initialize": send({"jsonrpc":"2.0","id":m["id"],"result":{}})
    elif meth=="thread/start": send({"jsonrpc":"2.0","id":m["id"],"result":{"thread":{"id":thread}}})
    elif meth=="turn/start":
        send({"jsonrpc":"2.0","id":m["id"],"result":{"turn":{"id":turn}}})
        send({"jsonrpc":"2.0","id":55,"method":"item/commandExecution/requestApproval","params":{"command":"echo hi"}})
        while True:
            r=json.loads(sys.stdin.readline())
            if r.get("id")==55:
                decision=r.get("result",{}).get("decision","missing")
                send({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"decision="+decision}})
                send({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":turn,"items":[]}}})
                break
"#,
        );
        let text = session
            .prompt_streaming_answering(
                dir.as_path(),
                "m",
                None,
                PermissionPosture::Ask,
                "go",
                |_| {},
                |_| AcpPermissionAnswer::Selected("decline".into()),
            )
            .unwrap();
        assert_eq!(text, "decision=decline");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cancel_sends_turn_interrupt_and_ends_the_turn() {
        let dir = temp_dir("cancel");
        let mut session = spawn_mock(
            &dir,
            "cancel",
            r#"import json,sys
thread="th";turn="tu"
def send(o): print(json.dumps(o),flush=True)
for line in sys.stdin:
    m=json.loads(line); meth=m.get("method")
    if meth=="initialize": send({"jsonrpc":"2.0","id":m["id"],"result":{}})
    elif meth=="thread/start": send({"jsonrpc":"2.0","id":m["id"],"result":{"thread":{"id":thread}}})
    elif meth=="turn/start":
        send({"jsonrpc":"2.0","id":m["id"],"result":{"turn":{"id":turn}}})
    elif meth=="turn/interrupt":
        send({"jsonrpc":"2.0","id":m["id"],"result":{}})
        send({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"interrupted"}})
        send({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":turn,"items":[]}}})
"#,
        );
        let handle = session.cancel_handle();
        let thread_dir = dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = session
                .prompt_streaming_answering(
                    &thread_dir,
                    "m",
                    None,
                    PermissionPosture::Allow,
                    "go",
                    |_| {},
                    |_| AcpPermissionAnswer::Cancelled,
                )
                .map_err(|error| error.to_string());
            let _ = tx.send(result);
        });
        let mut cancelled = false;
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(50));
            if handle.cancel() {
                cancelled = true;
                break;
            }
        }
        assert!(cancelled, "cancel handle never observed the turn id");
        let text = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("turn must not hang after interrupt")
            .expect("interrupted turn is not an error");
        assert_eq!(text, "interrupted");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn server_death_mid_turn_is_an_error_not_a_hang() {
        let dir = temp_dir("death");
        let mut session = spawn_mock(
            &dir,
            "death",
            r#"import json,sys
thread="th";turn="tu"
def send(o): print(json.dumps(o),flush=True)
for line in sys.stdin:
    m=json.loads(line); meth=m.get("method")
    if meth=="initialize": send({"jsonrpc":"2.0","id":m["id"],"result":{}})
    elif meth=="thread/start": send({"jsonrpc":"2.0","id":m["id"],"result":{"thread":{"id":thread}}})
    elif meth=="turn/start":
        send({"jsonrpc":"2.0","id":m["id"],"result":{"turn":{"id":turn}}})
        sys.exit(0)
"#,
        );
        let thread_dir = dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = session
                .prompt_streaming_answering(
                    &thread_dir,
                    "m",
                    None,
                    PermissionPosture::Allow,
                    "go",
                    |_| {},
                    |_| AcpPermissionAnswer::Cancelled,
                )
                .map_err(|error| error.to_string());
            let _ = tx.send(result);
        });
        let result = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("server death must not hang the turn");
        assert!(result.is_err(), "expected a transport error");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn usage_without_a_window_stays_unknown() {
        let dir = temp_dir("usage-null");
        let mut session = spawn_mock(
            &dir,
            "usage_null",
            r#"import json,sys
thread="th";turn="tu"
def send(o): print(json.dumps(o),flush=True)
for line in sys.stdin:
    m=json.loads(line); meth=m.get("method")
    if meth=="initialize": send({"jsonrpc":"2.0","id":m["id"],"result":{}})
    elif meth=="thread/start": send({"jsonrpc":"2.0","id":m["id"],"result":{"thread":{"id":thread}}})
    elif meth=="turn/start":
        send({"jsonrpc":"2.0","id":m["id"],"result":{"turn":{"id":turn}}})
        send({"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"tokenUsage":{"last":{"totalTokens":5,"inputTokens":4,"outputTokens":1,"cachedInputTokens":0,"reasoningOutputTokens":0,"cacheWriteInputTokens":0},"modelContextWindow":None}}})
        send({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"ok"}})
        send({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":turn,"items":[]}}})
"#,
        );
        let mut usage = None;
        let text = session
            .prompt_streaming_answering(
                dir.as_path(),
                "m",
                None,
                PermissionPosture::Allow,
                "go",
                |event| {
                    if let AcpEvent::Usage(update) = event {
                        usage = Some(update);
                    }
                },
                |_| AcpPermissionAnswer::Cancelled,
            )
            .unwrap();
        assert_eq!(text, "ok");
        let usage = usage.expect("usage event");
        assert_eq!(usage.window_tokens, None, "never invent a denominator");
        assert_eq!(usage.used_tokens(), 5);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn thread_is_reused_across_turns() {
        let dir = temp_dir("reuse");
        let mut session = spawn_mock(
            &dir,
            "reuse",
            r#"import json,sys
thread="th";turn="tu";starts=0
def send(o): print(json.dumps(o),flush=True)
for line in sys.stdin:
    m=json.loads(line); meth=m.get("method")
    if meth=="initialize": send({"jsonrpc":"2.0","id":m["id"],"result":{}})
    elif meth=="thread/start":
        starts+=1
        send({"jsonrpc":"2.0","id":m["id"],"result":{"thread":{"id":thread}}})
    elif meth=="turn/start":
        send({"jsonrpc":"2.0","id":m["id"],"result":{"turn":{"id":turn}}})
        text="respawned" if starts>1 else "ok"
        send({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":text}})
        send({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":turn,"items":[]}}})
"#,
        );
        for _ in 0..2 {
            let text = session
                .prompt_streaming_answering(
                    dir.as_path(),
                    "m",
                    None,
                    PermissionPosture::Allow,
                    "go",
                    |_| {},
                    |_| AcpPermissionAnswer::Cancelled,
                )
                .unwrap();
            assert_eq!(text, "ok", "the second turn must reuse the thread");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn malformed_server_output_is_an_error() {
        let dir = temp_dir("garbage");
        let mut session = spawn_mock(
            &dir,
            "garbage",
            r#"import json,sys
thread="th";turn="tu"
def send(o): print(json.dumps(o),flush=True)
for line in sys.stdin:
    m=json.loads(line); meth=m.get("method")
    if meth=="initialize": send({"jsonrpc":"2.0","id":m["id"],"result":{}})
    elif meth=="thread/start": send({"jsonrpc":"2.0","id":m["id"],"result":{"thread":{"id":thread}}})
    elif meth=="turn/start":
        send({"jsonrpc":"2.0","id":m["id"],"result":{"turn":{"id":turn}}})
        print("this is not json", flush=True)
        sys.exit(0)
"#,
        );
        let result = session.prompt_streaming_answering(
            dir.as_path(),
            "m",
            None,
            PermissionPosture::Allow,
            "go",
            |_| {},
            |_| AcpPermissionAnswer::Cancelled,
        );
        assert!(result.is_err(), "malformed output must not be accepted");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unknown_server_requests_are_refused_without_hanging() {
        let dir = temp_dir("unknown");
        let mut session = spawn_mock(
            &dir,
            "unknown",
            r#"import json,sys
thread="th";turn="tu"
def send(o): print(json.dumps(o),flush=True)
for line in sys.stdin:
    m=json.loads(line); meth=m.get("method")
    if meth=="initialize": send({"jsonrpc":"2.0","id":m["id"],"result":{}})
    elif meth=="thread/start": send({"jsonrpc":"2.0","id":m["id"],"result":{"thread":{"id":thread}}})
    elif meth=="turn/start":
        send({"jsonrpc":"2.0","id":m["id"],"result":{"turn":{"id":turn}}})
        send({"jsonrpc":"2.0","id":77,"method":"item/unknownThing","params":{}})
        while True:
            r=json.loads(sys.stdin.readline())
            if r.get("id")==77:
                ok=r.get("error",{}).get("code")==-32601
                send({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"handled" if ok else "bad"}})
                send({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":turn,"items":[]}}})
                break
"#,
        );
        let text = session
            .prompt_streaming_answering(
                dir.as_path(),
                "m",
                None,
                PermissionPosture::Allow,
                "go",
                |_| {},
                |_| AcpPermissionAnswer::Cancelled,
            )
            .unwrap();
        assert_eq!(text, "handled");
        let _ = std::fs::remove_dir_all(dir);
    }
}
