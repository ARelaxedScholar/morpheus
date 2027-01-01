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

/// Protocol phase for an assistant message.
///
/// Codex tags mid-turn narration as `commentary` and the terminal answer as
/// `final_answer`. Providers that predate the field omit it; treat that as
/// unknown and fall back to the last message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum MessagePhase {
    Commentary,
    PartialAnswer,
    FinalAnswer,
    #[default]
    Unknown,
}

impl MessagePhase {
    fn from_item(item: &Value) -> Self {
        match item.get("phase").and_then(Value::as_str) {
            Some("commentary") => Self::Commentary,
            Some("partial_answer") => Self::PartialAnswer,
            Some("final_answer") => Self::FinalAnswer,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Default)]
struct AssistantMessage {
    id: Option<String>,
    phase: MessagePhase,
    streamed: String,
    completed: Option<String>,
}

impl AssistantMessage {
    /// The complete text for this message. A completion event is
    /// authoritative; accumulated deltas are only the fallback while it has
    /// not arrived. Exactly one is returned, so text is never duplicated.
    fn text(&self) -> &str {
        match &self.completed {
            Some(text) if !text.trim().is_empty() => text,
            _ => &self.streamed,
        }
    }

    fn observe_phase(&mut self, phase: MessagePhase) {
        // Never let a later coarse update (for example a no-id progress item
        // replayed at turn completion) downgrade a message already declared as
        // the terminal answer.
        let rank = |phase: MessagePhase| match phase {
            MessagePhase::Unknown => 0,
            MessagePhase::Commentary => 1,
            MessagePhase::PartialAnswer => 2,
            MessagePhase::FinalAnswer => 3,
        };
        if rank(phase) > rank(self.phase) {
            self.phase = phase;
        }
    }
}

/// Assistant messages for one turn, kept distinct by item id.
///
/// A turn can contain several assistant messages: progress narration followed
/// by a terminal answer. Concatenating them without a boundary lets the last
/// message bleed into the previous one (for example a `morpheus-plan` fence
/// that no longer starts a line), and appending a completion text to already
/// streamed deltas duplicates it. This keeps messages separate, selects the
/// terminal answer, and lets a completion-only final message replace the
/// missing deltas instead of being dropped.
#[derive(Debug, Default)]
struct AssistantMessages {
    messages: Vec<AssistantMessage>,
    current: Option<usize>,
}

impl AssistantMessages {
    fn index_of(&self, id: &str) -> Option<usize> {
        self.messages
            .iter()
            .position(|message| message.id.as_deref() == Some(id))
    }

    fn push_new(&mut self, id: Option<&str>, phase: MessagePhase) -> usize {
        let mut message = AssistantMessage {
            id: id.map(str::to_string),
            ..AssistantMessage::default()
        };
        message.observe_phase(phase);
        self.messages.push(message);
        self.messages.len() - 1
    }

    fn start(&mut self, id: Option<&str>, phase: MessagePhase) {
        let index = match id.and_then(|id| self.index_of(id)) {
            Some(index) => {
                self.messages[index].observe_phase(phase);
                index
            }
            None => self.push_new(id, phase),
        };
        self.current = Some(index);
    }

    fn delta(&mut self, id: Option<&str>, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let index = match id {
            Some(id) => match self.index_of(id) {
                Some(index) => index,
                None => self.push_new(Some(id), MessagePhase::Unknown),
            },
            None => match self.current {
                // A completion closed the current message; the next
                // anonymous delta starts a distinct one.
                Some(index) if self.messages[index].completed.is_none() => index,
                _ => self.push_new(None, MessagePhase::Unknown),
            },
        };
        self.messages[index].streamed.push_str(delta);
        self.current = Some(index);
    }

    fn complete(&mut self, id: Option<&str>, phase: MessagePhase, text: &str) {
        let index = match id {
            Some(id) => match self.index_of(id) {
                Some(index) => index,
                None => self.push_new(Some(id), phase),
            },
            None => match self.current {
                Some(index)
                    if self.messages[index].text().is_empty()
                        || self.messages[index].text() == text =>
                {
                    index
                }
                _ => self.push_new(None, phase),
            },
        };
        let message = &mut self.messages[index];
        message.observe_phase(phase);
        if !text.is_empty() {
            message.completed = Some(text.to_string());
        }
        self.current = Some(index);
    }

    /// Adopt agent messages from `turn/completed`. Items with a known id map
    /// onto the messages we already streamed; a never-streamed final answer is
    /// appended so a completion-only reply is recovered.
    fn absorb_turn(&mut self, turn: &Value) {
        // `notLoaded` carries no items and `summary` may truncate text; only
        // trust a full item list.
        if matches!(
            turn.get("itemsView").and_then(Value::as_str),
            Some("notLoaded") | Some("summary")
        ) {
            return;
        }
        let Some(items) = turn.get("items").and_then(Value::as_array) else {
            return;
        };
        let mut position = 0usize;
        for item in items {
            if item.get("type").and_then(Value::as_str) != Some("agentMessage") {
                continue;
            }
            let item_position = position;
            position += 1;
            let text = item.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() {
                continue;
            }
            let id = item.get("id").and_then(Value::as_str);
            let phase = MessagePhase::from_item(item);
            let index = match id.and_then(|id| self.index_of(id)) {
                Some(index) => index,
                None if id.is_none() => {
                    match self
                        .messages
                        .iter()
                        .position(|message| message.text() == text)
                    {
                        Some(index) => index,
                        None if item_position < self.messages.len() => item_position,
                        None => self.push_new(None, phase),
                    }
                }
                None => self.push_new(id, phase),
            };
            let message = &mut self.messages[index];
            message.observe_phase(phase);
            message.completed = Some(text.to_string());
        }
    }

    fn final_text(&self) -> Option<String> {
        // The protocol marks the terminal answer with `phase: "final_answer"`.
        // Prefer the last such message so commentary cannot bleed into it.
        for message in self.messages.iter().rev() {
            if message.phase == MessagePhase::FinalAnswer {
                let text = message.text();
                if !text.trim().is_empty() {
                    return Some(text.to_string());
                }
            }
        }
        // Legacy providers omit `phase`: the last non-empty message is the
        // reply. Messages stay whole instead of being concatenated.
        for message in self.messages.iter().rev() {
            let text = message.text();
            if !text.trim().is_empty() {
                return Some(text.to_string());
            }
        }
        None
    }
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
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::adapters::strip_herdr_env(&mut command);
        let mut child = command
            .spawn()
            .map_err(|error| RuntimeError::Adapter(format!("spawn {program}: {error}")))?;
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
            .ok_or_else(|| RuntimeError::Adapter("thread/start response has no thread.id".into()))?
            .to_string();
        if let Ok(mut state) = self.state.lock() {
            state.thread_id = Some(id.clone());
        }
        Ok(id)
    }

    /// Run one turn, streaming text/tool events and answering approval requests.
    ///
    /// Returns the terminal assistant message for the turn. Mid-turn
    /// commentary still streams live through `on_event`, but it is not merged
    /// into the returned reply, so its text cannot swallow or duplicate the
    /// final answer.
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
        let mut reply = AssistantMessages::default();
        loop {
            let message = self.read_message()?;
            if message.get("id").is_some() && message.get("method").is_none() {
                // Response to turn/start (or an earlier request).
                if message["id"] == json!(request_id) {
                    if let Some(error) = message.get("error") {
                        return Err(RuntimeError::Adapter(format!("turn/start failed: {error}")));
                    }
                    if let Some(turn_id) =
                        message.pointer("/result/turn/id").and_then(Value::as_str)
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
                            reply.delta(message_item_id(&params), delta);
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
                        if item.get("type").and_then(Value::as_str) == Some("agentMessage") {
                            reply.start(
                                item.get("id").and_then(Value::as_str),
                                MessagePhase::from_item(item),
                            );
                        }
                        if let Some((name, title)) = tool_item(item) {
                            let call_id =
                                item.get("id").and_then(Value::as_str).map(str::to_string);
                            on_event(AcpEvent::ToolStart {
                                call_id,
                                name,
                                title,
                            });
                        }
                    }
                }
                "item/completed" => {
                    if let Some(item) = params.get("item") {
                        if let Some((name, _)) = tool_item(item) {
                            let call_id =
                                item.get("id").and_then(Value::as_str).map(str::to_string);
                            let ok = item.get("status").and_then(Value::as_str) != Some("failed");
                            on_event(AcpEvent::ToolEnd { call_id, name, ok });
                        }
                        if item.get("type").and_then(Value::as_str) == Some("agentMessage") {
                            reply.complete(
                                item.get("id").and_then(Value::as_str),
                                MessagePhase::from_item(item),
                                item.get("text").and_then(Value::as_str).unwrap_or(""),
                            );
                        }
                    }
                }
                "thread/tokenUsage/updated" => {
                    if let Some(usage) = params.get("tokenUsage").and_then(Value::as_object) {
                        let field = |obj: &serde_json::Map<String, Value>, key: &str| {
                            obj.get(key).and_then(Value::as_u64).unwrap_or(0)
                        };
                        let has_usage_fields = |obj: &serde_json::Map<String, Value>| {
                            [
                                "inputTokens",
                                "outputTokens",
                                "cachedInputTokens",
                                "cacheWriteInputTokens",
                                "totalTokens",
                            ]
                            .iter()
                            .any(|key| obj.get(*key).and_then(Value::as_u64).is_some())
                        };
                        let last = usage
                            .get("last")
                            .and_then(Value::as_object)
                            .or_else(|| has_usage_fields(usage).then_some(usage));
                        let thread_total =
                            usage.get("total").and_then(Value::as_object).map(|tot| {
                                crate::usage::TokenTotals {
                                    input_tokens: field(tot, "inputTokens"),
                                    output_tokens: field(tot, "outputTokens"),
                                    cached_input_tokens: field(tot, "cachedInputTokens"),
                                    cache_creation_input_tokens: field(
                                        tot,
                                        "cacheWriteInputTokens",
                                    ),
                                }
                            });
                        if last.is_some() || thread_total.is_some() {
                            on_event(AcpEvent::Usage(ContextUsage {
                                input_tokens: last.map_or(0, |o| field(o, "inputTokens")),
                                output_tokens: last.map_or(0, |o| field(o, "outputTokens")),
                                cached_input_tokens: last
                                    .map_or(0, |o| field(o, "cachedInputTokens")),
                                cache_creation_input_tokens: last
                                    .map_or(0, |o| field(o, "cacheWriteInputTokens")),
                                total_tokens: last.map_or(0, |o| field(o, "totalTokens")),
                                window_tokens: usage
                                    .get("modelContextWindow")
                                    .and_then(Value::as_u64),
                                thread_total,
                            }));
                        }
                    }
                }
                "turn/completed" => {
                    if let Some(turn) = params.get("turn") {
                        if let Some(error) = turn.get("error").filter(|value| !value.is_null()) {
                            return Err(RuntimeError::Adapter(format!(
                                "codex turn failed: {error}"
                            )));
                        }
                        reply.absorb_turn(turn);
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
        Ok(reply.final_text().unwrap_or_default())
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
                return Err(RuntimeError::Adapter(
                    "codex message exceeded 16 MiB".into(),
                ));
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
        .or_else(|| item.get("tool").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| kind.to_string());
    let title = if title.chars().count() > 200 {
        title.chars().take(200).collect()
    } else {
        title
    };
    Some((name, title))
}

fn message_item_id(params: &Value) -> Option<&str> {
    params
        .get("itemId")
        .or_else(|| params.get("item_id"))
        .and_then(Value::as_str)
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
    use crate::plan::{extract_plan, PlanParse};
    use std::path::PathBuf;
    use std::time::Duration;

    /// A minimal, valid `TeamPlan` fence used by the assembly regressions.
    const PLAN_BLOCK: &str = "```morpheus-plan\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"t\"}]}\n```";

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
    fn assistant_messages_keep_the_final_answer_distinct_from_commentary() {
        let mut messages = AssistantMessages::default();
        messages.start(Some("m1"), MessagePhase::Commentary);
        messages.delta(Some("m1"), "Checking the tree");
        messages.complete(Some("m1"), MessagePhase::Commentary, "Checking the tree");
        messages.start(Some("m2"), MessagePhase::FinalAnswer);
        messages.delta(Some("m2"), PLAN_BLOCK);
        messages.complete(Some("m2"), MessagePhase::FinalAnswer, PLAN_BLOCK);

        let reply = messages.final_text().expect("final answer");
        assert_eq!(reply, PLAN_BLOCK);
        assert!(!reply.contains("Checking"), "commentary must not bleed in");
        assert!(matches!(extract_plan(&reply), PlanParse::Found(_)));
    }

    #[test]
    fn duplicate_plan_in_commentary_and_final_answer_is_proposed_once() {
        let mut messages = AssistantMessages::default();
        messages.start(Some("m1"), MessagePhase::Commentary);
        messages.delta(Some("m1"), PLAN_BLOCK);
        messages.complete(Some("m1"), MessagePhase::Commentary, PLAN_BLOCK);
        messages.start(Some("m2"), MessagePhase::FinalAnswer);
        messages.delta(Some("m2"), PLAN_BLOCK);
        messages.complete(Some("m2"), MessagePhase::FinalAnswer, PLAN_BLOCK);

        let reply = messages.final_text().expect("reply");
        assert_eq!(reply, PLAN_BLOCK);
        assert_eq!(
            reply.matches("morpheus-plan").count(),
            1,
            "one plan proposal, not two"
        );
        assert!(matches!(extract_plan(&reply), PlanParse::Found(_)));
    }

    #[test]
    fn completed_text_replaces_streamed_deltas_instead_of_duplicating() {
        let mut messages = AssistantMessages::default();
        messages.delta(Some("m1"), "hel");
        messages.delta(Some("m1"), "lo");
        messages.complete(Some("m1"), MessagePhase::Unknown, "hello");

        assert_eq!(messages.final_text().as_deref(), Some("hello"));
    }

    #[test]
    fn legacy_phase_absent_falls_back_to_the_last_message() {
        let mut messages = AssistantMessages::default();
        messages.delta(Some("m1"), "progress");
        messages.complete(Some("m1"), MessagePhase::Unknown, "progress");
        messages.delta(Some("m2"), PLAN_BLOCK);
        messages.complete(Some("m2"), MessagePhase::Unknown, PLAN_BLOCK);

        let reply = messages.final_text().expect("reply");
        assert_eq!(reply, PLAN_BLOCK);
        assert!(!reply.contains("progress"), "messages stay separate");
    }

    /// Regression: a progress message that ends without a newline must not
    /// swallow the *next* assistant message's `morpheus-plan` fence. The old
    /// flat concatenation produced `Checking the tree```morpheus-plan …`, which
    /// the strict parser reads as no plan at all.
    #[test]
    fn progress_without_newline_then_a_plan_message_still_classifies() {
        let dir = temp_dir("plan-boundary");
        let mut session = spawn_mock(
            &dir,
            "plan_boundary",
            r#"import json,sys
thread="th";turn="tu"
plan='''```morpheus-plan
{"goal":"g","steps":[{"id":"s1","role":"implementer","task":"t"}]}
```'''
def send(o): print(json.dumps(o),flush=True)
for line in sys.stdin:
    m=json.loads(line); meth=m.get("method")
    if meth=="initialize": send({"jsonrpc":"2.0","id":m["id"],"result":{}})
    elif meth=="thread/start": send({"jsonrpc":"2.0","id":m["id"],"result":{"thread":{"id":thread}}})
    elif meth=="turn/start":
        send({"jsonrpc":"2.0","id":m["id"],"result":{"turn":{"id":turn}}})
        send({"jsonrpc":"2.0","method":"item/started","params":{"item":{"type":"agentMessage","id":"m1","phase":"commentary","text":""}}})
        send({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"Checking the tree"}})
        send({"jsonrpc":"2.0","method":"item/completed","params":{"item":{"type":"agentMessage","id":"m1","phase":"commentary","text":"Checking the tree"}}})
        send({"jsonrpc":"2.0","method":"item/started","params":{"item":{"type":"agentMessage","id":"m2","phase":"final_answer","text":""}}})
        send({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"itemId":"m2","delta":plan}})
        send({"jsonrpc":"2.0","method":"item/completed","params":{"item":{"type":"agentMessage","id":"m2","phase":"final_answer","text":plan}}})
        send({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":turn,"items":[{"type":"agentMessage","id":"m1","phase":"commentary","text":"Checking the tree"},{"type":"agentMessage","id":"m2","phase":"final_answer","text":plan}]}}})
"#,
        );
        let mut streamed = String::new();
        let reply = session
            .prompt_streaming_answering(
                dir.as_path(),
                "m",
                None,
                PermissionPosture::Allow,
                "go",
                |event| {
                    if let AcpEvent::Text(delta) = event {
                        streamed.push_str(&delta);
                    }
                },
                |_| AcpPermissionAnswer::Cancelled,
            )
            .unwrap();

        // Live progress still streams both messages, unchanged.
        assert_eq!(
            streamed,
            format!("Checking the tree{PLAN_BLOCK}"),
            "deltas keep streaming live"
        );
        assert_eq!(
            reply, PLAN_BLOCK,
            "the final assistant message is the reply"
        );
        assert_eq!(
            reply.matches("morpheus-plan").count(),
            1,
            "no duplicate plan proposal"
        );
        match extract_plan(&reply) {
            PlanParse::Found(plan) => assert_eq!(plan.goal, "g"),
            other => panic!("progress text must not swallow the plan fence: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A final answer that is only reported in `item/completed` (no deltas)
    /// must still be recovered, and it must not be merged with progress.
    #[test]
    fn completion_only_final_answer_after_streamed_progress() {
        let dir = temp_dir("completion-only");
        let mut session = spawn_mock(
            &dir,
            "completion_only",
            r#"import json,sys
thread="th";turn="tu"
def send(o): print(json.dumps(o),flush=True)
for line in sys.stdin:
    m=json.loads(line); meth=m.get("method")
    if meth=="initialize": send({"jsonrpc":"2.0","id":m["id"],"result":{}})
    elif meth=="thread/start": send({"jsonrpc":"2.0","id":m["id"],"result":{"thread":{"id":thread}}})
    elif meth=="turn/start":
        send({"jsonrpc":"2.0","id":m["id"],"result":{"turn":{"id":turn}}})
        send({"jsonrpc":"2.0","method":"item/started","params":{"item":{"type":"agentMessage","id":"m1","phase":"commentary","text":""}}})
        send({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"Reading the repo"}})
        send({"jsonrpc":"2.0","method":"item/completed","params":{"item":{"type":"agentMessage","id":"m1","phase":"commentary","text":"Reading the repo"}}})
        send({"jsonrpc":"2.0","method":"item/started","params":{"item":{"type":"agentMessage","id":"m2","phase":"final_answer","text":""}}})
        send({"jsonrpc":"2.0","method":"item/completed","params":{"item":{"type":"agentMessage","id":"m2","phase":"final_answer","text":"Final answer."}}})
        send({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":turn,"items":[{"type":"agentMessage","id":"m1","phase":"commentary","text":"Reading the repo"},{"type":"agentMessage","id":"m2","phase":"final_answer","text":"Final answer."}]}}})
"#,
        );
        let mut streamed = String::new();
        let reply = session
            .prompt_streaming_answering(
                dir.as_path(),
                "m",
                None,
                PermissionPosture::Allow,
                "go",
                |event| {
                    if let AcpEvent::Text(delta) = event {
                        streamed.push_str(&delta);
                    }
                },
                |_| AcpPermissionAnswer::Cancelled,
            )
            .unwrap();

        assert_eq!(streamed, "Reading the repo", "only progress streamed live");
        assert_eq!(
            reply, "Final answer.",
            "the completion-only final text is recovered"
        );
        assert!(!reply.contains("Reading"), "progress is a distinct message");
        assert_eq!(reply.matches("Final answer.").count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A final answer that only appears in `turn/completed` (never streamed,
    /// never item-completed) is appended as its own message.
    #[test]
    fn turn_completion_recovers_a_never_streamed_final_answer() {
        let dir = temp_dir("turn-completion");
        let mut session = spawn_mock(
            &dir,
            "turn_completion",
            r#"import json,sys
thread="th";turn="tu"
def send(o): print(json.dumps(o),flush=True)
for line in sys.stdin:
    m=json.loads(line); meth=m.get("method")
    if meth=="initialize": send({"jsonrpc":"2.0","id":m["id"],"result":{}})
    elif meth=="thread/start": send({"jsonrpc":"2.0","id":m["id"],"result":{"thread":{"id":thread}}})
    elif meth=="turn/start":
        send({"jsonrpc":"2.0","id":m["id"],"result":{"turn":{"id":turn}}})
        send({"jsonrpc":"2.0","method":"item/started","params":{"item":{"type":"agentMessage","id":"m1","phase":"commentary","text":""}}})
        send({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"Reading the repo"}})
        send({"jsonrpc":"2.0","method":"item/completed","params":{"item":{"type":"agentMessage","id":"m1","phase":"commentary","text":"Reading the repo"}}})
        send({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":turn,"itemsView":"full","items":[{"type":"agentMessage","id":"m1","phase":"commentary","text":"Reading the repo"},{"type":"agentMessage","id":"m2","phase":"final_answer","text":"Done."}]}}})
"#,
        );
        let mut streamed = String::new();
        let reply = session
            .prompt_streaming_answering(
                dir.as_path(),
                "m",
                None,
                PermissionPosture::Allow,
                "go",
                |event| {
                    if let AcpEvent::Text(delta) = event {
                        streamed.push_str(&delta);
                    }
                },
                |_| AcpPermissionAnswer::Cancelled,
            )
            .unwrap();

        assert_eq!(streamed, "Reading the repo");
        assert_eq!(reply, "Done.");
        assert!(!reply.contains("Reading"));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The ordinary path: one streamed assistant message, completed text
    /// identical to the deltas, must come back exactly once.
    #[test]
    fn ordinary_streamed_reply_is_returned_once() {
        let dir = temp_dir("ordinary");
        let mut session = spawn_mock(
            &dir,
            "ordinary",
            r#"import json,sys
thread="th";turn="tu"
def send(o): print(json.dumps(o),flush=True)
for line in sys.stdin:
    m=json.loads(line); meth=m.get("method")
    if meth=="initialize": send({"jsonrpc":"2.0","id":m["id"],"result":{}})
    elif meth=="thread/start": send({"jsonrpc":"2.0","id":m["id"],"result":{"thread":{"id":thread}}})
    elif meth=="turn/start":
        send({"jsonrpc":"2.0","id":m["id"],"result":{"turn":{"id":turn}}})
        send({"jsonrpc":"2.0","method":"item/started","params":{"item":{"type":"agentMessage","id":"m1","text":""}}})
        send({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"hel"}})
        send({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"itemId":"m1","delta":"lo"}})
        send({"jsonrpc":"2.0","method":"item/completed","params":{"item":{"type":"agentMessage","id":"m1","text":"hello"}}})
        send({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":turn,"items":[{"type":"agentMessage","id":"m1","text":"hello"}]}}})
"#,
        );
        let mut streamed = String::new();
        let reply = session
            .prompt_streaming_answering(
                dir.as_path(),
                "m",
                None,
                PermissionPosture::Allow,
                "go",
                |event| {
                    if let AcpEvent::Text(delta) = event {
                        streamed.push_str(&delta);
                    }
                },
                |_| AcpPermissionAnswer::Cancelled,
            )
            .unwrap();

        assert_eq!(streamed, "hello");
        assert_eq!(reply, "hello");
        assert_eq!(reply.matches("hello").count(), 1, "no duplicated text");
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
    fn token_usage_null_total_and_null_last_preserve_baseline_without_fabricating_zeros() {
        use crate::usage::{InputTokenAccounting, TokenTotals, TurnUsageAccumulator};

        let dir = temp_dir("usage-null-total-last");
        let mut session = spawn_mock(
            &dir,
            "usage_null_total_last",
            r#"import json,sys
thread="th";turn_idx=0
def send(o): print(json.dumps(o),flush=True)
for line in sys.stdin:
    m=json.loads(line); meth=m.get("method")
    if meth=="initialize": send({"jsonrpc":"2.0","id":m["id"],"result":{}})
    elif meth=="thread/start": send({"jsonrpc":"2.0","id":m["id"],"result":{"thread":{"id":thread}}})
    elif meth=="turn/start":
        turn_idx+=1
        turn=f"tu-{turn_idx}"
        send({"jsonrpc":"2.0","id":m["id"],"result":{"turn":{"id":turn}}})
        if turn_idx==1:
            send({"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"tokenUsage":{"last":{"totalTokens":120,"inputTokens":100,"outputTokens":20,"cachedInputTokens":10,"cacheWriteInputTokens":0},"total":{"inputTokens":100,"outputTokens":20,"cachedInputTokens":10,"cacheWriteInputTokens":0},"modelContextWindow":200000}}})
        elif turn_idx==2:
            send({"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"tokenUsage":{"last":{"totalTokens":50,"inputTokens":40,"outputTokens":10,"cachedInputTokens":5,"cacheWriteInputTokens":0},"total":None,"modelContextWindow":200000}}})
        elif turn_idx==3:
            send({"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"tokenUsage":{"last":None,"total":None,"modelContextWindow":200000}}})
        elif turn_idx==4:
            send({"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"tokenUsage":{"last":None,"total":{"inputTokens":250,"outputTokens":70,"cachedInputTokens":30,"cacheWriteInputTokens":0},"modelContextWindow":200000}}})
        send({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":f"t{turn_idx}"}})
        send({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":turn,"items":[]}}})
"#,
        );

        let mut prev_thread_total = TokenTotals::default();

        // Turn 1: establishes thread_total baseline (100, 20, 10, 0).
        let mut acc1 = TurnUsageAccumulator::default();
        let t1 = session
            .prompt_streaming_answering(
                dir.as_path(),
                "m",
                None,
                PermissionPosture::Allow,
                "turn 1",
                |event| {
                    if let AcpEvent::Usage(u) = event {
                        acc1.push(u);
                    }
                },
                |_| AcpPermissionAnswer::Cancelled,
            )
            .unwrap();
        assert_eq!(t1, "t1");
        let u1 = acc1
            .finish(
                Some(&mut prev_thread_total),
                InputTokenAccounting::CacheInclusive,
            )
            .expect("turn 1 usage");
        assert_eq!(u1.tokens.input_tokens, 100);
        assert_eq!(u1.tokens.output_tokens, 20);
        assert_eq!(prev_thread_total.input_tokens, 100);
        assert_eq!(prev_thread_total.output_tokens, 20);

        // Turn 2: `"total": null` must yield `thread_total: None`, preserve
        // `prev_thread_total`, and accumulate `last` (40, 10, 5, 0) normally.
        let mut acc2 = TurnUsageAccumulator::default();
        let mut raw2 = None;
        let t2 = session
            .prompt_streaming_answering(
                dir.as_path(),
                "m",
                None,
                PermissionPosture::Allow,
                "turn 2",
                |event| {
                    if let AcpEvent::Usage(u) = event {
                        raw2 = Some(u);
                        acc2.push(u);
                    }
                },
                |_| AcpPermissionAnswer::Cancelled,
            )
            .unwrap();
        assert_eq!(t2, "t2");
        let raw2 = raw2.expect("turn 2 usage event");
        assert_eq!(
            raw2.thread_total, None,
            "total: null must parse as thread_total: None, never Some(TokenTotals::default())"
        );
        let u2 = acc2
            .finish(
                Some(&mut prev_thread_total),
                InputTokenAccounting::CacheInclusive,
            )
            .expect("turn 2 accumulated usage");
        assert_eq!(u2.tokens.input_tokens, 40);
        assert_eq!(u2.tokens.output_tokens, 10);
        assert_eq!(u2.tokens.cached_input_tokens, 5);
        assert_eq!(
            prev_thread_total.input_tokens, 100,
            "prev_thread_total baseline must be preserved when total is null"
        );
        assert_eq!(prev_thread_total.output_tokens, 20);

        // Turn 3: `"last": null, "total": null` must not emit a fabricated all-zero event.
        let mut saw_t3_usage = false;
        let t3 = session
            .prompt_streaming_answering(
                dir.as_path(),
                "m",
                None,
                PermissionPosture::Allow,
                "turn 3",
                |event| {
                    if matches!(event, AcpEvent::Usage(_)) {
                        saw_t3_usage = true;
                    }
                },
                |_| AcpPermissionAnswer::Cancelled,
            )
            .unwrap();
        assert_eq!(t3, "t3");
        assert!(
            !saw_t3_usage,
            "last: null and total: null must not fabricate a zero usage event"
        );
        assert_eq!(prev_thread_total.input_tokens, 100);

        // Turn 4: `"last": null` with object `"total"` computes exact delta from preserved baseline.
        let mut acc4 = TurnUsageAccumulator::default();
        let mut raw4 = None;
        let t4 = session
            .prompt_streaming_answering(
                dir.as_path(),
                "m",
                None,
                PermissionPosture::Allow,
                "turn 4",
                |event| {
                    if let AcpEvent::Usage(u) = event {
                        raw4 = Some(u);
                        acc4.push(u);
                    }
                },
                |_| AcpPermissionAnswer::Cancelled,
            )
            .unwrap();
        assert_eq!(t4, "t4");
        let raw4 = raw4.expect("turn 4 usage event");
        assert_eq!(
            raw4.thread_total,
            Some(TokenTotals {
                input_tokens: 250,
                output_tokens: 70,
                cached_input_tokens: 30,
                cache_creation_input_tokens: 0,
            })
        );
        let u4 = acc4
            .finish(
                Some(&mut prev_thread_total),
                InputTokenAccounting::CacheInclusive,
            )
            .expect("turn 4 delta usage");
        assert_eq!(u4.tokens.input_tokens, 150);
        assert_eq!(u4.tokens.output_tokens, 50);
        assert_eq!(u4.tokens.cached_input_tokens, 20);
        assert_eq!(prev_thread_total.input_tokens, 250);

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
