//! Profile-local agent observations and operator mailboxes. The child tab is
//! the durable identity. Monitor step ids and model-supplied task ids never
//! become paths. No poller runs unless an operator is following a worker.

use crate::{
    AgentEvent, AgentEventKind as Kind, DispatchConfig, MemoryStore, PlanJournal, PlanRun,
    PlanRunStatus, Result, RuntimeError, SessionLineage, SessionLineageRecord, SteeringState,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Payloads larger than this limit are offloaded to the profile receipt store
/// (`MemoryStore::put_receipt`) so messages carry only a `sha256:` handle.
pub const AGENT_MESSAGE_INLINE_LIMIT_BYTES: usize = 2048;

/// Maximum UTF-8 byte length for a message summary.
pub const AGENT_MESSAGE_MAX_SUMMARY_BYTES: usize = 512;

/// Maximum UTF-8 byte length for a message body (inline or offloaded receipt).
pub const AGENT_MESSAGE_MAX_BODY_BYTES: usize = 128 * 1024;

/// Maximum number of artifact or receipt references on a single message.
pub const AGENT_MESSAGE_MAX_ARTIFACT_REFS: usize = 16;

/// Maximum UTF-8 byte length for one artifact reference string.
pub const AGENT_MESSAGE_MAX_REF_BYTES: usize = 256;

/// Maximum number of durable messages retained in one agent inbox.
pub const AGENT_MESSAGE_INBOX_LIMIT: usize = 64;

/// Maximum number of native sub-agent children tracked per parent turn (`KI-6`).
pub const MAX_NATIVE_SUBAGENTS_PER_PARENT: usize = 64;

const MAX_SUBAGENT_TASK_BYTES: usize = 2048;
const MAX_SUBAGENT_OUTPUT_BYTES: usize = 4096;
const MAX_SUBAGENT_SUMMARY_BYTES: usize = 512;
const MAX_SUBAGENT_DELTA_BYTES: usize = 2048;
const MAX_SUBAGENT_ROLE_BYTES: usize = 64;

static CURSOR_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NativeSessionRecord {
    harness: String,
    session_id: String,
    updated_at_unix_ms: u64,
}

#[derive(Debug, Clone)]
struct TrackedSubagent {
    child_id: String,
    native_id: String,
    sequence: u64,
    started_at_unix_ms: u64,
    closed: bool,
}

/// Pure, deterministic, bounded tracker that extracts native sub-agent child
/// lifecycles from streaming JSONL emitted by `claude`, `codex`, and
/// `opencode` and emits universal [`AgentEvent`] records (`KI-6` / `SUBAGENT-001`).
///
/// Never panics on malformed JSON or hostile payloads; bounds both the number
/// of tracked children per parent and every emitted text field.
#[derive(Debug, Clone)]
pub struct NativeSubagentTracker {
    parent_id: String,
    sanitized_parent: String,
    harness: String,
    model: String,
    run_id: Option<String>,
    max_children: usize,
    children: BTreeMap<String, TrackedSubagent>,
    next_anon_id: u64,
}

impl NativeSubagentTracker {
    pub fn new(
        parent_id: impl Into<String>,
        harness: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        let parent_id = parent_id.into();
        let sanitized_parent = sanitize_parent_segment(&parent_id);
        let raw_harness = harness.into();
        let canonical = crate::adapters::harness_spec(&raw_harness)
            .map(|spec| spec.name.to_string())
            .unwrap_or(raw_harness);
        Self {
            parent_id,
            sanitized_parent,
            harness: canonical,
            model: model.into(),
            run_id: None,
            max_children: MAX_NATIVE_SUBAGENTS_PER_PARENT,
            children: BTreeMap::new(),
            next_anon_id: 0,
        }
    }

    pub fn with_run_id(mut self, run_id: Option<String>) -> Self {
        self.run_id = run_id;
        self
    }

    pub fn with_max_children(mut self, max_children: usize) -> Self {
        self.max_children = max_children.clamp(1, 256);
        self
    }

    pub fn tracked_count(&self) -> usize {
        self.children.len()
    }

    /// Observe one stdout line from the bound native CLI and return any
    /// universal child [`AgentEvent`] transitions produced by it.
    pub fn observe_line(&mut self, line: &str) -> Vec<AgentEvent> {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            return Vec::new();
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            return Vec::new();
        };
        match self.harness.as_str() {
            "claude" => self.observe_claude(&value),
            "codex" => self.observe_codex(&value),
            "opencode" => self.observe_opencode(&value),
            _ => Vec::new(),
        }
    }

    /// Close any still-open native sub-agents when the parent turn terminates
    /// without emitting their terminal result.
    pub fn finish_open_children(
        &mut self,
        status: &str,
        output: &str,
        is_error: bool,
    ) -> Vec<AgentEvent> {
        let now = crate::now_unix_ms();
        let mut out = Vec::new();
        let bounded_output = truncate_utf8(output.trim(), MAX_SUBAGENT_OUTPUT_BYTES);
        for child in self.children.values_mut() {
            if child.closed {
                continue;
            }
            child.closed = true;
            child.sequence = child.sequence.saturating_add(1);
            let duration_ms = now.saturating_sub(child.started_at_unix_ms);
            let kind = if is_error {
                Kind::Failed {
                    status: status.to_string(),
                    output: bounded_output.clone(),
                    duration_ms,
                }
            } else {
                Kind::Completed {
                    status: status.to_string(),
                    output: bounded_output.clone(),
                    duration_ms,
                }
            };
            out.push(AgentEvent {
                agent_id: child.child_id.clone(),
                run_id: self.run_id.clone(),
                task_id: Some(child.native_id.clone()),
                sequence: child.sequence,
                timestamp_unix_ms: now,
                kind,
            });
        }
        out
    }

    fn make_child_id(&self, native_id: &str) -> String {
        let digest = crate::sha256_hex(
            format!("{}\0{}\0{native_id}", self.parent_id, self.harness).as_bytes(),
        );
        format!("{}__sub_{}", self.sanitized_parent, &digest[..12])
    }

    fn ensure_spawned(
        &mut self,
        native_id: &str,
        role: &str,
        task: &str,
        out: &mut Vec<AgentEvent>,
    ) -> bool {
        if self.children.contains_key(native_id) {
            return true;
        }
        if self.children.len() >= self.max_children {
            return false;
        }
        let now = crate::now_unix_ms();
        let child_id = self.make_child_id(native_id);
        let bounded_native = truncate_utf8(native_id, 128);
        let role = {
            let trimmed = role.trim();
            if trimmed.is_empty() {
                "subagent".to_string()
            } else {
                truncate_utf8(trimmed, MAX_SUBAGENT_ROLE_BYTES)
            }
        };
        let task = truncate_utf8(task.trim(), MAX_SUBAGENT_TASK_BYTES);
        let tracked = TrackedSubagent {
            child_id: child_id.clone(),
            native_id: bounded_native.clone(),
            sequence: 1,
            started_at_unix_ms: now,
            closed: false,
        };
        self.children.insert(native_id.to_string(), tracked);
        out.push(AgentEvent {
            agent_id: child_id,
            run_id: self.run_id.clone(),
            task_id: Some(bounded_native),
            sequence: 1,
            timestamp_unix_ms: now,
            kind: Kind::Spawned {
                role,
                harness: self.harness.clone(),
                model: self.model.clone(),
                task,
            },
        });
        true
    }

    fn push_child_event(&mut self, native_id: &str, kind: Kind, out: &mut Vec<AgentEvent>) {
        let Some(child) = self.children.get_mut(native_id) else {
            return;
        };
        if child.closed {
            return;
        }
        child.sequence = child.sequence.saturating_add(1);
        out.push(AgentEvent {
            agent_id: child.child_id.clone(),
            run_id: self.run_id.clone(),
            task_id: Some(child.native_id.clone()),
            sequence: child.sequence,
            timestamp_unix_ms: crate::now_unix_ms(),
            kind,
        });
    }

    fn close_child(
        &mut self,
        native_id: &str,
        output: &str,
        is_error: bool,
        out: &mut Vec<AgentEvent>,
    ) {
        let Some(child) = self.children.get_mut(native_id) else {
            return;
        };
        if child.closed {
            return;
        }
        let now = crate::now_unix_ms();
        child.closed = true;
        child.sequence = child.sequence.saturating_add(1);
        let duration_ms = now.saturating_sub(child.started_at_unix_ms);
        let bounded = truncate_utf8(output.trim(), MAX_SUBAGENT_OUTPUT_BYTES);
        let kind = if is_error {
            Kind::Failed {
                status: "failed".to_string(),
                output: bounded,
                duration_ms,
            }
        } else {
            Kind::Completed {
                status: "completed".to_string(),
                output: bounded,
                duration_ms,
            }
        };
        out.push(AgentEvent {
            agent_id: child.child_id.clone(),
            run_id: self.run_id.clone(),
            task_id: Some(child.native_id.clone()),
            sequence: child.sequence,
            timestamp_unix_ms: now,
            kind,
        });
    }

    fn observe_claude(&mut self, value: &Value) -> Vec<AgentEvent> {
        let mut out = Vec::new();
        let ev_type = value.get("type").and_then(Value::as_str).unwrap_or("");

        // Nested child activity carrying `parent_tool_use_id`.
        if let Some(parent_tool_id) = value
            .get("parent_tool_use_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            if !self.children.contains_key(parent_tool_id) {
                return out;
            }
            match ev_type {
                "assistant" => {
                    if let Some(blocks) = value
                        .get("message")
                        .and_then(|m| m.get("content"))
                        .and_then(Value::as_array)
                    {
                        for block in blocks {
                            match block.get("type").and_then(Value::as_str) {
                                Some("tool_use") => {
                                    let tool =
                                        block.get("name").and_then(Value::as_str).unwrap_or("tool");
                                    let summary = summarize_tool_input(block.get("input"));
                                    self.push_child_event(
                                        parent_tool_id,
                                        Kind::ToolStarted {
                                            tool: truncate_utf8(tool, 64),
                                            summary,
                                        },
                                        &mut out,
                                    );
                                }
                                Some("text") => {
                                    if let Some(text) = block
                                        .get("text")
                                        .and_then(Value::as_str)
                                        .filter(|t| !t.is_empty())
                                    {
                                        self.push_child_event(
                                            parent_tool_id,
                                            Kind::AssistantDelta {
                                                text: truncate_utf8(text, MAX_SUBAGENT_DELTA_BYTES),
                                            },
                                            &mut out,
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                "stream_event" => {
                    if let Some(event) = value.get("event") {
                        match event.get("type").and_then(Value::as_str) {
                            Some("content_block_delta") => {
                                if event
                                    .get("delta")
                                    .and_then(|d| d.get("type"))
                                    .and_then(Value::as_str)
                                    == Some("text_delta")
                                {
                                    if let Some(text) = event
                                        .get("delta")
                                        .and_then(|d| d.get("text"))
                                        .and_then(Value::as_str)
                                        .filter(|t| !t.is_empty())
                                    {
                                        self.push_child_event(
                                            parent_tool_id,
                                            Kind::AssistantDelta {
                                                text: truncate_utf8(text, MAX_SUBAGENT_DELTA_BYTES),
                                            },
                                            &mut out,
                                        );
                                    }
                                }
                            }
                            Some("content_block_start") => {
                                if let Some(block) = event.get("content_block") {
                                    if block.get("type").and_then(Value::as_str) == Some("tool_use")
                                    {
                                        let tool = block
                                            .get("name")
                                            .and_then(Value::as_str)
                                            .unwrap_or("tool");
                                        let summary = summarize_tool_input(block.get("input"));
                                        self.push_child_event(
                                            parent_tool_id,
                                            Kind::ToolStarted {
                                                tool: truncate_utf8(tool, 64),
                                                summary,
                                            },
                                            &mut out,
                                        );
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            return out;
        }

        // Parent-level spawns (`tool_use` named Task or Agent) and completions (`tool_result`).
        match ev_type {
            "assistant" => {
                if let Some(blocks) = value
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
                {
                    for block in blocks {
                        self.try_spawn_claude_block(block, &mut out);
                    }
                }
            }
            "tool_use" => {
                self.try_spawn_claude_block(value, &mut out);
            }
            "user" => {
                if let Some(blocks) = value
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
                {
                    for block in blocks {
                        self.try_close_claude_result(block, &mut out);
                    }
                }
            }
            "tool_result" => {
                self.try_close_claude_result(value, &mut out);
            }
            _ => {}
        }
        out
    }

    fn try_spawn_claude_block(&mut self, block: &Value, out: &mut Vec<AgentEvent>) {
        if block.get("type").and_then(Value::as_str) != Some("tool_use") {
            return;
        }
        let Some(name) = block.get("name").and_then(Value::as_str) else {
            return;
        };
        if !matches!(name, "Task" | "Agent") {
            return;
        }
        let Some(tool_id) = block
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            return;
        };
        let input = block.get("input");
        let role = input
            .and_then(|inp| {
                inp.get("subagent_type")
                    .or_else(|| inp.get("agent_type"))
                    .or_else(|| inp.get("role"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("subagent");
        let description = input
            .and_then(|inp| inp.get("description").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let prompt = input
            .and_then(|inp| inp.get("prompt").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let task = match (description, prompt) {
            (Some(d), Some(p)) if d != p => format!("{d}: {p}"),
            (Some(d), _) => d.to_string(),
            (None, Some(p)) => p.to_string(),
            (None, None) => format!("{name} subagent"),
        };
        self.ensure_spawned(tool_id, role, &task, out);
    }

    fn try_close_claude_result(&mut self, block: &Value, out: &mut Vec<AgentEvent>) {
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            return;
        }
        let Some(tool_use_id) = block
            .get("tool_use_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return;
        };
        if !self.children.contains_key(tool_use_id) {
            return;
        }
        let is_error = block
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let output = extract_content_text(block.get("content"));
        self.close_child(tool_use_id, &output, is_error, out);
    }

    fn observe_codex(&mut self, value: &Value) -> Vec<AgentEvent> {
        let mut out = Vec::new();
        let Some(ev_type) = value.get("type").and_then(Value::as_str) else {
            return out;
        };
        if !matches!(ev_type, "item.started" | "item.updated" | "item.completed") {
            return out;
        }
        let Some(item) = value.get("item").and_then(Value::as_object) else {
            return out;
        };
        let Some(raw_item_type) = item.get("type").and_then(Value::as_str) else {
            return out;
        };
        let item_type = raw_item_type.to_ascii_lowercase();
        if !matches!(
            item_type.as_str(),
            "collab_tool_call" | "subagent" | "sub_agent" | "agent_call" | "spawn_agent"
        ) {
            return out;
        }
        let native_id = item
            .get("id")
            .or_else(|| item.get("call_id"))
            .or_else(|| item.get("agent_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                self.next_anon_id = self.next_anon_id.saturating_add(1);
                format!("codex-{item_type}-{}", self.next_anon_id)
            });
        let role = item
            .get("role")
            .or_else(|| item.get("agent_type"))
            .or_else(|| item.get("subagent_type"))
            .or_else(|| item.get("tool"))
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("subagent");
        let task = item
            .get("prompt")
            .or_else(|| item.get("task"))
            .or_else(|| item.get("description"))
            .or_else(|| {
                item.get("arguments").and_then(|args| {
                    args.get("prompt")
                        .or_else(|| args.get("task"))
                        .or_else(|| args.get("message"))
                        .or_else(|| args.get("description"))
                })
            })
            .and_then(Value::as_str)
            .unwrap_or(raw_item_type);

        if !self.ensure_spawned(&native_id, role, task, &mut out) {
            return out;
        }

        match ev_type {
            "item.started" => {
                if let Some(tool) = item
                    .get("tool")
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    let summary = summarize_tool_input(item.get("arguments"));
                    self.push_child_event(
                        &native_id,
                        Kind::ToolStarted {
                            tool: truncate_utf8(tool, 64),
                            summary,
                        },
                        &mut out,
                    );
                }
            }
            "item.updated" => {
                if let Some(tool) = item
                    .get("current_tool")
                    .or_else(|| item.get("tool_name"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    let summary = summarize_tool_input(item.get("arguments"));
                    self.push_child_event(
                        &native_id,
                        Kind::ToolStarted {
                            tool: truncate_utf8(tool, 64),
                            summary,
                        },
                        &mut out,
                    );
                }
                if let Some(delta) = item
                    .get("delta")
                    .or_else(|| item.get("text"))
                    .or_else(|| item.get("message"))
                    .or_else(|| item.get("output"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.push_child_event(
                        &native_id,
                        Kind::AssistantDelta {
                            text: truncate_utf8(delta, MAX_SUBAGENT_DELTA_BYTES),
                        },
                        &mut out,
                    );
                }
            }
            "item.completed" => {
                let status_str = item
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let is_error = item
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || item.get("error").is_some_and(|e| !e.is_null())
                    || matches!(
                        status_str.as_str(),
                        "failed" | "error" | "errored" | "cancelled"
                    );
                let output = item
                    .get("output")
                    .or_else(|| item.get("result"))
                    .or_else(|| item.get("text"))
                    .or_else(|| item.get("summary"))
                    .or_else(|| item.get("error"))
                    .map(|v| extract_content_text(Some(v)))
                    .unwrap_or_default();
                self.close_child(&native_id, &output, is_error, &mut out);
            }
            _ => {}
        }
        out
    }

    fn observe_opencode(&mut self, value: &Value) -> Vec<AgentEvent> {
        let mut out = Vec::new();
        if value.get("type").and_then(Value::as_str) != Some("tool_use") {
            return out;
        }
        let Some(part) = value.get("part").and_then(Value::as_object) else {
            return out;
        };
        let Some(raw_tool) = part.get("tool").and_then(Value::as_str) else {
            return out;
        };
        let tool = raw_tool.to_ascii_lowercase();
        if !matches!(tool.as_str(), "task" | "subtask" | "agent" | "subagent") {
            return out;
        }
        let native_id = part
            .get("callID")
            .or_else(|| part.get("call_id"))
            .or_else(|| part.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                self.next_anon_id = self.next_anon_id.saturating_add(1);
                format!("opencode-{tool}-{}", self.next_anon_id)
            });
        let state = part.get("state").and_then(Value::as_object);
        let status = state
            .and_then(|s| s.get("status").and_then(Value::as_str))
            .unwrap_or("running")
            .to_ascii_lowercase();
        let input = state.and_then(|s| s.get("input"));
        let role = input
            .and_then(|inp| {
                inp.get("subagent_type")
                    .or_else(|| inp.get("agent"))
                    .or_else(|| inp.get("role"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("subagent");
        let task = input
            .and_then(|inp| {
                inp.get("description")
                    .or_else(|| inp.get("prompt"))
                    .or_else(|| inp.get("task"))
                    .and_then(Value::as_str)
            })
            .or_else(|| state.and_then(|s| s.get("title").and_then(Value::as_str)))
            .unwrap_or(raw_tool);

        if !self.ensure_spawned(&native_id, role, task, &mut out) {
            return out;
        }

        match status.as_str() {
            "pending" | "running" => {
                let summary = state
                    .and_then(|s| s.get("title").and_then(Value::as_str))
                    .map(|s| truncate_utf8(s.trim(), MAX_SUBAGENT_SUMMARY_BYTES))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| summarize_tool_input(input));
                self.push_child_event(
                    &native_id,
                    Kind::ToolStarted {
                        tool: truncate_utf8(raw_tool, 64),
                        summary,
                    },
                    &mut out,
                );
                if let Some(delta) = state
                    .and_then(|s| s.get("output").and_then(Value::as_str))
                    .filter(|s| !s.is_empty())
                {
                    self.push_child_event(
                        &native_id,
                        Kind::AssistantDelta {
                            text: truncate_utf8(delta, MAX_SUBAGENT_DELTA_BYTES),
                        },
                        &mut out,
                    );
                }
            }
            "completed" => {
                let output = state
                    .and_then(|s| s.get("output").or_else(|| s.get("title")))
                    .map(|v| extract_content_text(Some(v)))
                    .unwrap_or_default();
                self.close_child(&native_id, &output, false, &mut out);
            }
            "error" | "failed" => {
                let output = state
                    .and_then(|s| s.get("error").or_else(|| s.get("output")))
                    .map(|v| extract_content_text(Some(v)))
                    .unwrap_or_else(|| "subagent error".to_string());
                self.close_child(&native_id, &output, true, &mut out);
            }
            _ => {}
        }
        out
    }
}

fn sanitize_parent_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for byte in raw.bytes() {
        if out.len() >= 64 {
            break;
        }
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') {
            out.push(byte as char);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "parent".to_string()
    } else {
        trimmed.to_string()
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes <= 3 {
        let mut end = max_bytes;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_string();
    }
    let mut end = max_bytes - 3;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + 3);
    out.push_str(&text[..end]);
    out.push_str("...");
    out
}

fn summarize_tool_input(input: Option<&Value>) -> String {
    let Some(value) = input else {
        return String::new();
    };
    if let Some(obj) = value.as_object() {
        for key in [
            "command",
            "path",
            "file_path",
            "pattern",
            "query",
            "description",
            "prompt",
        ] {
            if let Some(s) = obj
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return truncate_utf8(s, MAX_SUBAGENT_SUMMARY_BYTES);
            }
        }
    }
    match value {
        Value::String(s) => truncate_utf8(s.trim(), MAX_SUBAGENT_SUMMARY_BYTES),
        Value::Null => String::new(),
        other => serde_json::to_string(other)
            .map(|s| truncate_utf8(&s, MAX_SUBAGENT_SUMMARY_BYTES))
            .unwrap_or_default(),
    }
}

fn extract_content_text(value: Option<&Value>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    match value {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let Some(text) = item.get("text").and_then(Value::as_str) {
                    parts.push(text);
                } else if let Some(s) = item.as_str() {
                    parts.push(s);
                }
            }
            parts.join("\n")
        }
        Value::Null => String::new(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Structured agent-to-agent message kinds (MASTER_PLAN.md §8.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentMessageKind {
    Question,
    Finding,
    Correction,
    ArtifactReference,
    DependencyNotification,
    ReviewRequest,
    AssistanceRequest,
}

impl AgentMessageKind {
    pub const ALL: [Self; 7] = [
        Self::Question,
        Self::Finding,
        Self::Correction,
        Self::ArtifactReference,
        Self::DependencyNotification,
        Self::ReviewRequest,
        Self::AssistanceRequest,
    ];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Question => "question",
            Self::Finding => "finding",
            Self::Correction => "correction",
            Self::ArtifactReference => "artifact_reference",
            Self::DependencyNotification => "dependency_notification",
            Self::ReviewRequest => "review_request",
            Self::AssistanceRequest => "assistance_request",
        }
    }
}

impl fmt::Display for AgentMessageKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AgentMessageKind {
    type Err = RuntimeError;

    fn from_str(raw: &str) -> Result<Self> {
        match raw.trim() {
            "question" => Ok(Self::Question),
            "finding" => Ok(Self::Finding),
            "correction" => Ok(Self::Correction),
            "artifact_reference" | "artifact-reference" => Ok(Self::ArtifactReference),
            "dependency_notification" | "dependency-notification" => {
                Ok(Self::DependencyNotification)
            }
            "review_request" | "review-request" => Ok(Self::ReviewRequest),
            "assistance_request" | "assistance-request" => Ok(Self::AssistanceRequest),
            other => Err(RuntimeError::Tool(format!(
                "unknown message kind {other:?}; expected one of: question, finding, correction, artifact_reference, dependency_notification, review_request, assistance_request"
            ))),
        }
    }
}

/// Caller input to [`AgentStore::send_message`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMessageDraft {
    pub from_agent: String,
    pub to_agent: String,
    pub kind: AgentMessageKind,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default)]
    pub artifact_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
}

/// Durable, bounded agent-to-agent message stored in `<profile>/agents/<to_agent>/messages.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMessage {
    pub id: String,
    pub sequence: u64,
    pub from_agent: String,
    pub to_agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub kind: AgentMessageKind,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_handle: Option<String>,
    pub body_bytes: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    pub created_at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at_unix_ms: Option<u64>,
}

/// Format one message into a compact, receipt-referenced prompt block suitable
/// for direct delivery to a delegated worker.
pub fn format_agent_message_block(message: &AgentMessage) -> String {
    let mut lines = Vec::with_capacity(6);
    lines.push(format!(
        "[AGENT MESSAGE id={} kind={} from={}]",
        message.id,
        message.kind.as_str(),
        message.from_agent
    ));
    lines.push(format!("summary: {}", message.summary));
    if let Some(reply_to) = &message.reply_to {
        lines.push(format!("reply_to: {reply_to}"));
    }
    if !message.artifact_refs.is_empty() {
        lines.push(format!("artifacts: {}", message.artifact_refs.join(", ")));
    }
    if let Some(body) = &message.body {
        lines.push(format!("body: {body}"));
    } else if let Some(handle) = &message.body_handle {
        lines.push(format!(
            "body_receipt: {handle} ({} bytes; call read_handle to inspect full payload)",
            message.body_bytes
        ));
    }
    lines.join("\n")
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct MessageCursor {
    last_delivered_sequence: u64,
    #[serde(default)]
    delivered_at: BTreeMap<u64, u64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Agent {
    pub id: String,
    pub run_id: Option<String>,
    pub task_id: Option<String>,
    pub role: String,
    pub harness: String,
    pub model: String,
    pub status: String,
    pub run_status: Option<PlanRunStatus>,
    pub attempts: usize,
    pub sequence: u64,
    pub updated_at_unix_ms: u64,
    pub steering: Option<SteeringState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<AgentMessage>,
}

impl Agent {
    fn observe(&mut self, event: &AgentEvent, detail: bool) {
        self.sequence = event.sequence;
        self.updated_at_unix_ms = event.timestamp_unix_ms;
        match &event.kind {
            Kind::Spawned {
                role,
                harness,
                model,
                task,
            } => {
                if self.run_status.is_none() {
                    self.attempts += 1;
                }
                self.role.clone_from(role);
                self.harness.clone_from(harness);
                self.model.clone_from(model);
                self.task = detail.then(|| task.clone());
                self.output = None;
                self.steering = None;
                self.status = "running".into();
            }
            Kind::Scheduled { role } => {
                self.role.clone_from(role);
                self.status = "pending".into();
            }
            Kind::SteeringUpdated { state, .. } => self.steering = Some(*state),
            Kind::Completed { output, .. } | Kind::Failed { output, .. } => {
                self.output = detail.then(|| output.clone());
                self.status = if matches!(event.kind, Kind::Completed { .. }) {
                    "completed"
                } else {
                    "failed"
                }
                .into();
            }
            Kind::Cancelled { .. } => self.status = "cancelled".into(),
            _ => {}
        }
    }
}

fn terminal(kind: &Kind) -> bool {
    matches!(
        kind,
        Kind::Completed { .. } | Kind::Failed { .. } | Kind::Cancelled { .. }
    )
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn unknown(id: &str) -> RuntimeError {
    RuntimeError::Tool(format!(
        "unknown agent {id:?}; use 'morpheus agents list' to find its ID"
    ))
}

#[derive(Clone, Debug)]
pub struct AgentStore {
    profile: PathBuf,
}

impl AgentStore {
    pub fn new(profile: impl Into<PathBuf>) -> Self {
        Self {
            profile: profile.into(),
        }
    }

    fn dir(&self, id: &str) -> Result<PathBuf> {
        let root = self.profile.join("agents");
        let dir = root.join(id);
        if !valid_id(id) || root.is_symlink() || dir.is_symlink() {
            return Err(unknown(id));
        }
        Ok(dir)
    }

    fn inspect_without_messages(&self, id: &str) -> Result<Agent> {
        let dir = self.dir(id)?;
        let mut rows = BTreeMap::new();
        // A recorded event names the exact run. Only older or pending steps
        // without a stream require discovery across the profile's journals.
        let mut first = None;
        replay(&dir, id, &mut 0, |event| {
            first = Some(event);
            Ok(false)
        })?;
        if let Some(event) = first {
            if let Some(run) = event.run_id.filter(|run| {
                PlanJournal::plans_dir(&self.profile)
                    .join(format!("{run}.json"))
                    .is_file()
            }) {
                add_steps(
                    &mut rows,
                    &PlanJournal::read(&self.profile, &run)?,
                    Some(id),
                );
            }
        } else {
            PlanJournal::visit(&self.profile, |run| add_steps(&mut rows, &run, Some(id)))?;
        }
        let mut agent = rows.remove(id).unwrap_or_default();
        read_agent(&dir, id, &mut agent, true)?;
        if agent.id.is_empty() {
            return Err(unknown(id));
        }
        Ok(agent)
    }

    pub fn list(&self) -> Result<Vec<Agent>> {
        let mut agents = BTreeMap::new();
        PlanJournal::visit(&self.profile, |run| add_steps(&mut agents, &run, None))?;
        let root = self.profile.join("agents");
        if root.is_dir() && !root.is_symlink() {
            for entry in fs::read_dir(root)? {
                let entry = entry?;
                let Some(id) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if entry.file_type()?.is_dir() && valid_id(&id) {
                    let mut agent = agents.remove(&id).unwrap_or_default();
                    read_agent(&entry.path(), &id, &mut agent, false)?;
                    if !agent.id.is_empty() {
                        agents.insert(id, agent);
                    }
                }
            }
        }
        let mut rows: Vec<_> = agents.into_values().collect();
        rows.sort_by_key(|a| std::cmp::Reverse(a.updated_at_unix_ms));
        Ok(rows)
    }

    pub fn inspect(&self, id: &str) -> Result<Agent> {
        let mut agent = self.inspect_without_messages(id)?;
        let dir = self.dir(id)?;
        agent.messages = read_messages(&dir, id, false)?;
        Ok(agent)
    }

    /// Replay complete JSONL rows and, when requested, tail from the last
    /// complete byte offset. Never hold a writer lock across caller I/O.
    pub fn watch(
        &self,
        id: &str,
        follow: bool,
        mut emit: impl FnMut(AgentEvent) -> Result<()>,
    ) -> Result<()> {
        let dir = self.dir(id)?;
        let mut offset = 0;
        let mut done = false;
        let mut in_plan = false;
        loop {
            replay(&dir, id, &mut offset, |event| {
                done = terminal(&event.kind);
                in_plan = event.run_id.is_some();
                emit(event)?;
                Ok(true)
            })?;
            if offset == 0 {
                // Pending steps and pre-monitor journals may have no file.
                let agent = self.inspect(id)?;
                done = !matches!(agent.status.as_str(), "running" | "pending");
            }
            if done || !follow {
                return Ok(());
            }
            // A dead worker cannot append a terminal record. Check the lease
            // without repeatedly parsing an idle worker's entire history.
            if !worker_present(&dir)?
                || (in_plan
                    && !dir.join("worker.lock").exists()
                    && !matches!(self.inspect(id)?.status.as_str(), "running" | "pending"))
            {
                replay(&dir, id, &mut offset, |event| {
                    emit(event)?;
                    Ok(true)
                })?;
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Record a harness's active native session/thread ID for `id` atomically
    /// in `<profile>/agents/<id>/native_session.json` (with symlink rejection).
    pub fn record_native_session(&self, id: &str, harness: &str, session_id: &str) -> Result<()> {
        let harness = harness.trim();
        if harness.is_empty() || !crate::adapters::is_valid_native_session_id(session_id) {
            return Err(RuntimeError::Tool(format!(
                "invalid native session metadata for agent {id:?}"
            )));
        }
        let canonical = crate::adapters::harness_spec(harness)
            .map(|spec| spec.name.to_string())
            .unwrap_or_else(|| harness.to_string());
        let dir = self.dir(id)?;
        fs::create_dir_all(&dir)?;
        let record = NativeSessionRecord {
            harness: canonical,
            session_id: session_id.to_string(),
            updated_at_unix_ms: crate::now_unix_ms(),
        };
        write_atomic_json(&dir, "native_session.json", &record)
    }

    /// Remove any recorded `native_session.json` for `id`, rejecting a
    /// symlinked file with [`RuntimeError::Integrity`].
    pub fn clear_native_session(&self, id: &str) -> Result<()> {
        let dir = self.dir(id)?;
        clear_native_session_file(&dir)
    }

    /// Read the active native `(harness, session_id)` recorded for `id`, if any.
    pub fn native_session(&self, id: &str) -> Result<Option<(String, String)>> {
        let dir = self.dir(id)?;
        read_native_session_file(&dir, id)
    }

    /// Report the explicit steering mode currently available for `id`:
    /// `"native_mid_turn"` (built-in loop), `"interrupt_resume"` (resumable
    /// external CLI with an active recorded native session), or `"unsupported"`.
    pub fn steer_mode(&self, id: &str) -> Result<&'static str> {
        let agent = self.inspect_without_messages(id)?;
        if agent.status != "running" {
            return Ok("unsupported");
        }
        let dir = self.dir(id)?;
        resolve_steer_mode(&dir, id, &agent.harness)
    }

    /// A receipt only acknowledges the queue write. The worker owns every
    /// subsequent delivery or application observation.
    pub fn steer(&self, id: &str, instruction: &str) -> Result<SteeringState> {
        let instruction = instruction.trim();
        if instruction.is_empty() {
            return Err(RuntimeError::Tool(
                "steering instruction must not be blank".into(),
            ));
        }
        let agent = self.inspect(id)?;
        let inactive = |status: &str| {
            RuntimeError::Tool(format!(
            "agent {id:?} is {status} and cannot be steered; choose a running worker with 'morpheus agents list'"
        ))
        };
        if agent.status != "running" {
            return Err(inactive(&agent.status));
        }
        let dir = self.dir(id)?;
        let mut log = Log::open(&dir, id, agent.run_id, agent.task_id)?;
        log.locked(|log| {
            if log.finished || !worker_present(&dir)? {
                return Err(inactive("no longer active"));
            }
            let mode = resolve_steer_mode(&dir, id, &agent.harness)?;
            let state = if mode == "unsupported" {
                SteeringState::Unsupported
            } else {
                SteeringState::Queued
            };
            let kind = Kind::SteeringUpdated {
                state,
                instruction: instruction.into(),
            };
            if state == SteeringState::Queued {
                let steer_path = dir.join("steer.jsonl");
                if steer_path.is_symlink() {
                    return Err(RuntimeError::Integrity(format!(
                        "refusing symlinked steering queue for {id}"
                    )));
                }
                let mut queue = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&steer_path)?;
                let len = queue.metadata()?.len();
                if let Err(error) =
                    append_line(&mut queue, &instruction).and_then(|_| log.append(kind))
                {
                    queue.set_len(len)?;
                    return Err(error);
                }
            } else {
                log.append(kind)?;
            }
            Ok(state)
        })
    }

    /// Atomically drain queued steering instructions for an interrupt/resume
    /// native CLI runner, transitioning each instruction to
    /// [`SteeringState::Delivered`] under the event-log lock.
    ///
    /// Callers must follow up with [`Self::mark_steers_applied`] once the
    /// resumed child spawns (`applied = true`) or fails to spawn (`applied = false`).
    pub fn take_queued_steers_for_interrupt(&self, id: &str) -> Result<Vec<String>> {
        let dir = self.dir(id)?;
        let steer_path = dir.join("steer.jsonl");
        if steer_path.is_symlink() {
            return Err(RuntimeError::Integrity(format!(
                "refusing symlinked steering queue for {id}"
            )));
        }
        if !steer_path.try_exists()? {
            return Ok(Vec::new());
        }
        let mut log = Log::open(&dir, id, None, None)?;
        log.locked(|log| {
            if log.finished || !worker_present(&dir)? {
                return Ok(Vec::new());
            }
            if !steer_path.try_exists()? {
                return Ok(Vec::new());
            }
            let queue = BufReader::new(File::open(&steer_path)?);
            let mut instructions = Vec::new();
            for line in queue.lines() {
                let instruction: String = serde_json::from_str(&line?)?;
                log.append(Kind::SteeringUpdated {
                    state: SteeringState::Delivered,
                    instruction: instruction.clone(),
                })?;
                instructions.push(instruction);
            }
            fs::remove_file(&steer_path)?;
            Ok(instructions)
        })
    }

    /// Record the outcome of an interrupt/resume steering handoff:
    /// [`SteeringState::Applied`] ONLY after the resumed child actually spawns,
    /// or [`SteeringState::Rejected`] if resume construction/spawn failed.
    pub fn mark_steers_applied(
        &self,
        id: &str,
        instructions: &[String],
        applied: bool,
    ) -> Result<()> {
        if instructions.is_empty() {
            return Ok(());
        }
        let dir = self.dir(id)?;
        let state = if applied {
            SteeringState::Applied
        } else {
            SteeringState::Rejected
        };
        let mut log = Log::open(&dir, id, None, None)?;
        log.locked(|log| {
            for instruction in instructions {
                log.append(Kind::SteeringUpdated {
                    state,
                    instruction: instruction.clone(),
                })?;
            }
            Ok(())
        })
    }

    /// Persist a native sub-agent child event safely under
    /// `<profile>/agents/<child_id>/events.jsonl` with symlink rejection,
    /// `lineage.json` linking `parent_conversation_id = parent_id`, and
    /// serialized `Log::locked` appends (`KI-6` / `SUBAGENT-001`).
    pub fn record_native_subagent_event(&self, parent_id: &str, event: AgentEvent) -> Result<()> {
        let parent_dir = self.dir(parent_id)?;
        let child_id = event.agent_id.clone();
        if child_id == parent_id {
            return Err(RuntimeError::Tool(
                "native sub-agent id must differ from parent id".into(),
            ));
        }
        let child_dir = self.dir(&child_id)?;
        let parent_lineage = read_lineage_file(&parent_dir)?;
        let lineage_path = child_dir.join("lineage.json");
        if lineage_path.is_symlink() {
            return Err(RuntimeError::Integrity(format!(
                "refusing symlinked agent lineage for {child_id}"
            )));
        }
        fs::create_dir_all(&child_dir)?;

        let run_id = event
            .run_id
            .clone()
            .or_else(|| parent_lineage.as_ref().and_then(|l| l.run_id.clone()));
        let root_conversation_id = parent_lineage
            .as_ref()
            .and_then(|l| l.root_conversation_id.clone())
            .or_else(|| Some(parent_id.to_string()));

        if matches!(event.kind, Kind::Spawned { .. }) || !lineage_path.exists() {
            let role = match &event.kind {
                Kind::Spawned { role, .. } => role.clone(),
                _ => "subagent".to_string(),
            };
            let lineage = SessionLineageRecord {
                lineage: SessionLineage {
                    parent_conversation_id: Some(parent_id.to_string()),
                    agent_id: Some(child_id.clone()),
                    task_id: event.task_id.clone(),
                    run_id: run_id.clone(),
                    role: Some(role),
                },
                root_conversation_id,
            };
            write_lineage_file(&child_dir, &lineage)?;
        }

        let mut log = Log::open(&child_dir, &child_id, run_id, event.task_id)?;
        log.locked(|log| log.append(event.kind))
    }

    /// Tee one dispatch into the profile while retaining the original TUI
    /// callback and its short, step-local ids. The lease dies with the worker.
    pub fn monitor(
        &self,
        config: &DispatchConfig,
        lineage: &SessionLineageRecord,
    ) -> Result<DispatchConfig> {
        let id = lineage
            .agent_id
            .as_deref()
            .ok_or_else(|| RuntimeError::Tool("missing agent id".into()))?;
        let dir = self.dir(id)?;
        fs::create_dir_all(&dir)?;
        write_lineage_file(&dir, lineage)?;
        let lock_path = dir.join("worker.lock");
        if lock_path.is_symlink() {
            return Err(RuntimeError::Integrity(format!(
                "refusing symlinked worker lock for {id}"
            )));
        }
        let lease = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        lease
            .try_lock()
            .map_err(|err| RuntimeError::Tool(format!("cannot claim agent {id:?}: {err}")))?;
        let lease = WorkerLease(lease);
        let log = Mutex::new(Log::open(
            &dir,
            id,
            lineage.run_id.clone(),
            lineage.task_id.clone(),
        )?);
        let mut monitored = config.clone();
        let previous = monitored.monitor.take();
        monitored.monitor = Some(Arc::new(move |event| {
            let _lease = &lease;
            let kind = AgentEvent::from_dispatch(None, None, 0, &event).kind;
            let result = log.lock().unwrap_or_else(|e| e.into_inner()).locked(|log| {
                if terminal(&kind) || matches!(kind, Kind::Spawned { .. }) {
                    clear_native_session_file(&log.dir)?;
                    log.drain(None)?;
                } else if log.finished {
                    return Ok(());
                }
                log.append(kind)
            });
            if let Err(error) = result {
                crate::diagnostics::record_runtime_error(Some("agent monitor"), &error);
                eprintln!("agent monitor: {error}");
            }
            if let Some(sink) = &previous {
                sink(event);
            }
        }));
        Ok(monitored)
    }

    /// Only a delegated built-in loop calls this, with the actual child tab.
    pub(crate) fn consume(&self, id: &str, mut apply: impl FnMut(&str)) -> Result<()> {
        let dir = self.dir(id)?;
        let steer_path = dir.join("steer.jsonl");
        if steer_path.is_symlink() {
            return Err(RuntimeError::Integrity(format!(
                "refusing symlinked steering queue for {id}"
            )));
        }
        if !steer_path.try_exists()? {
            return Ok(());
        }
        let mut log = Log::open(&dir, id, None, None)?;
        log.locked(|log| {
            if !log.finished && worker_present(&dir)? {
                log.drain(Some(&mut apply))?;
            }
            Ok(())
        })
    }

    /// Send a structured message to an active (`running`) or scheduled
    /// (`pending`) recipient, enforcing sender authorization, bounded fields,
    /// receipt offloading for oversized bodies, durable storage, and atomic
    /// `MessageReceived` event emission.
    pub fn send_message(&self, draft: AgentMessageDraft) -> Result<AgentMessage> {
        let from_agent = draft.from_agent.trim();
        let to_agent = draft.to_agent.trim();
        if !valid_id(from_agent) || self.profile.join("agents").join(from_agent).is_symlink() {
            return Err(RuntimeError::Tool(format!(
                "invalid sender agent id {from_agent:?}"
            )));
        }
        let dir = self.dir(to_agent)?;
        if from_agent == to_agent {
            return Err(RuntimeError::Tool(
                "agent cannot send a message to itself".into(),
            ));
        }

        let summary = draft.summary.trim();
        if summary.is_empty() {
            return Err(RuntimeError::Tool(
                "message summary must not be blank".into(),
            ));
        }
        if summary.len() > AGENT_MESSAGE_MAX_SUMMARY_BYTES {
            return Err(RuntimeError::Tool(format!(
                "message summary exceeds {AGENT_MESSAGE_MAX_SUMMARY_BYTES} bytes"
            )));
        }

        let validated_body = match draft.body {
            Some(body) => {
                if body.trim().is_empty() {
                    return Err(RuntimeError::Tool("message body must not be blank".into()));
                }
                if body.len() > AGENT_MESSAGE_MAX_BODY_BYTES {
                    return Err(RuntimeError::Tool(format!(
                        "message body exceeds {AGENT_MESSAGE_MAX_BODY_BYTES} bytes"
                    )));
                }
                Some(body)
            }
            None => None,
        };

        if draft.artifact_refs.len() > AGENT_MESSAGE_MAX_ARTIFACT_REFS {
            return Err(RuntimeError::Tool(format!(
                "too many artifact references (max {AGENT_MESSAGE_MAX_ARTIFACT_REFS})"
            )));
        }
        let mut artifact_refs = Vec::with_capacity(draft.artifact_refs.len());
        for raw_ref in draft.artifact_refs {
            let trimmed = raw_ref.trim();
            if trimmed.is_empty() {
                return Err(RuntimeError::Tool(
                    "artifact reference must not be blank".into(),
                ));
            }
            if trimmed.len() > AGENT_MESSAGE_MAX_REF_BYTES {
                return Err(RuntimeError::Tool(format!(
                    "artifact reference exceeds {AGENT_MESSAGE_MAX_REF_BYTES} bytes"
                )));
            }
            if trimmed.chars().any(char::is_control) {
                return Err(RuntimeError::Tool(
                    "artifact reference must not contain control characters".into(),
                ));
            }
            artifact_refs.push(trimmed.to_string());
        }

        let reply_to = match draft.reply_to {
            Some(raw) => {
                let trimmed = raw.trim();
                if !valid_id(trimmed) || trimmed.len() > 128 {
                    return Err(RuntimeError::Tool(format!(
                        "invalid reply_to message id {trimmed:?}"
                    )));
                }
                Some(trimmed.to_string())
            }
            None => None,
        };

        let recipient = self.inspect_without_messages(to_agent)?;
        if !matches!(recipient.status.as_str(), "running" | "pending") {
            return Err(RuntimeError::Tool(format!(
                "agent {to_agent:?} is {} and cannot receive messages",
                recipient.status
            )));
        }

        self.authorize_sender(from_agent, &recipient)?;

        let (body, body_handle, body_bytes) = match validated_body {
            Some(raw) if raw.len() > AGENT_MESSAGE_INLINE_LIMIT_BYTES => {
                let receipt = MemoryStore::open(&self.profile)?.put_receipt(raw.as_bytes())?;
                (None, Some(receipt.handle), receipt.bytes)
            }
            Some(raw) => {
                let len = raw.len() as u64;
                (Some(raw), None, len)
            }
            None => (None, None, 0),
        };

        let mut log = Log::open(
            &dir,
            to_agent,
            recipient.run_id.clone(),
            recipient.task_id.clone(),
        )?;
        log.locked(|log| {
            let present = worker_present(&dir)?;
            let active = if recipient.status == "pending" {
                if let (Some(run_id), Some(task_id)) =
                    (recipient.run_id.as_deref(), recipient.task_id.as_deref())
                {
                    let plan_path =
                        PlanJournal::plans_dir(&self.profile).join(format!("{run_id}.json"));
                    if plan_path.is_file() {
                        let run = PlanJournal::read(&self.profile, run_id)?;
                        if run.status != PlanRunStatus::Running {
                            false
                        } else {
                            match run
                                .steps
                                .iter()
                                .find(|step| step.id == task_id)
                                .map(|step| step.status.as_str())
                            {
                                Some("pending") => true,
                                Some("running") => !log.finished && present,
                                _ => false,
                            }
                        }
                    } else {
                        false
                    }
                } else {
                    !log.finished && present
                }
            } else {
                !log.finished && present
            };
            if !active {
                return Err(RuntimeError::Tool(format!(
                    "agent {to_agent:?} is no longer active and cannot receive messages"
                )));
            }
            let inbox_path = dir.join("messages.jsonl");
            if inbox_path.is_symlink() {
                return Err(RuntimeError::Integrity(format!(
                    "refusing symlinked inbox for agent {to_agent}"
                )));
            }
            let existing = read_raw_messages(&dir, to_agent)?;
            if existing.len() >= AGENT_MESSAGE_INBOX_LIMIT {
                return Err(RuntimeError::Tool(format!(
                    "inbox for agent {to_agent:?} reached the {AGENT_MESSAGE_INBOX_LIMIT}-message limit"
                )));
            }
            let next_seq = existing
                .last()
                .map(|m| m.sequence)
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(|| RuntimeError::Integrity("message sequence overflow".into()))?;
            let message = AgentMessage {
                id: format!("msg-{next_seq}"),
                sequence: next_seq,
                from_agent: from_agent.to_string(),
                to_agent: to_agent.to_string(),
                run_id: recipient.run_id.clone(),
                kind: draft.kind,
                summary: summary.to_string(),
                body,
                body_handle,
                body_bytes,
                artifact_refs,
                reply_to,
                created_at_unix_ms: crate::now_unix_ms(),
                delivered_at_unix_ms: None,
            };
            let mut inbox = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&inbox_path)?;
            let prev_len = inbox.metadata()?.len();
            let event_kind = Kind::MessageReceived {
                from_agent: message.from_agent.clone(),
                summary: message.summary.clone(),
            };
            if let Err(error) =
                append_line(&mut inbox, &message).and_then(|_| log.append(event_kind))
            {
                let _ = inbox.set_len(prev_len);
                return Err(error);
            }
            Ok(message)
        })
    }

    /// List durable messages received by `id`. When `unread_only` is true,
    /// returns only messages not yet delivered via [`Self::consume_messages`].
    pub fn messages(&self, id: &str, unread_only: bool) -> Result<Vec<AgentMessage>> {
        let _ = self.inspect_without_messages(id)?;
        let dir = self.dir(id)?;
        read_messages(&dir, id, unread_only)
    }

    /// List authorized peer agents that `id` may communicate with in the same
    /// run or sibling lineage.
    pub fn peers(&self, id: &str) -> Result<Vec<Agent>> {
        let me = self.inspect_without_messages(id)?;
        let my_lineage = read_lineage_file(&self.dir(id)?)?;
        let all = self.list()?;
        let mut peers = Vec::new();
        for other in all {
            if other.id == me.id {
                continue;
            }
            match (&me.run_id, &other.run_id) {
                (Some(my_run), Some(other_run)) if my_run == other_run => peers.push(other),
                (None, None) => {
                    let other_dir = match self.dir(&other.id) {
                        Ok(dir) => dir,
                        Err(_) => continue,
                    };
                    let other_lineage = read_lineage_file(&other_dir)?;
                    if lineages_compatible(my_lineage.as_ref(), other_lineage.as_ref()) {
                        peers.push(other);
                    }
                }
                _ => {}
            }
        }
        Ok(peers)
    }

    /// Atomically consume all undelivered messages for `id` with at-most-once
    /// semantics, advancing the durable delivery cursor before invoking `apply`
    /// with each compact receipt-referenced message block.
    pub fn consume_messages(&self, id: &str, mut apply: impl FnMut(&str)) -> Result<usize> {
        let dir = self.dir(id)?;
        let inbox_path = dir.join("messages.jsonl");
        if inbox_path.is_symlink() {
            return Err(RuntimeError::Integrity(format!(
                "refusing symlinked inbox for agent {id}"
            )));
        }
        if !inbox_path.try_exists()? {
            return Ok(0);
        }
        let mut log = Log::open(&dir, id, None, None)?;
        log.locked(|log| {
            if log.finished || !worker_present(&dir)? {
                return Ok(0);
            }
            let mut cursor = read_cursor(&dir, id)?;
            let raw = read_raw_messages(&dir, id)?;
            let unread: Vec<AgentMessage> = raw
                .into_iter()
                .filter(|msg| msg.sequence > cursor.last_delivered_sequence)
                .collect();
            if unread.is_empty() {
                return Ok(0);
            }
            let now = crate::now_unix_ms();
            for msg in &unread {
                if msg.sequence > cursor.last_delivered_sequence {
                    cursor.last_delivered_sequence = msg.sequence;
                }
                cursor.delivered_at.insert(msg.sequence, now);
            }
            write_cursor(&dir, id, &cursor)?;
            for mut msg in unread.iter().cloned() {
                msg.delivered_at_unix_ms = Some(now);
                let block = format_agent_message_block(&msg);
                apply(&block);
            }
            Ok(unread.len())
        })
    }

    fn authorize_sender(&self, from_agent: &str, recipient: &Agent) -> Result<()> {
        if from_agent == "operator" {
            return Ok(());
        }
        if let Some(run_id) = recipient.run_id.as_deref() {
            let plan_path = PlanJournal::plans_dir(&self.profile).join(format!("{run_id}.json"));
            if plan_path.is_file() {
                let run = PlanJournal::read(&self.profile, run_id)?;
                if from_agent == run.tab || run.root_conversation_id.as_deref() == Some(from_agent)
                {
                    return Ok(());
                }
            }
            let sender = self.inspect_without_messages(from_agent).map_err(|_| {
                RuntimeError::Tool(format!(
                    "unauthorized sender {from_agent:?} for agent {:?}",
                    recipient.id
                ))
            })?;
            if sender.run_id.as_deref() == Some(run_id) {
                return Ok(());
            }
            return Err(RuntimeError::Tool(format!(
                "cross-run message rejected: sender {from_agent:?} is not in run {run_id:?}"
            )));
        }

        // Direct-dispatch (non-plan) recipient.
        let recipient_lineage = read_lineage_file(&self.dir(&recipient.id)?)?;
        if let Some(lineage) = recipient_lineage.as_ref() {
            if lineage.parent_conversation_id.as_deref() == Some(from_agent)
                || lineage.root_conversation_id.as_deref() == Some(from_agent)
            {
                return Ok(());
            }
        }
        let sender = self.inspect_without_messages(from_agent).map_err(|_| {
            RuntimeError::Tool(format!(
                "unauthorized sender {from_agent:?} for agent {:?}",
                recipient.id
            ))
        })?;
        if sender.run_id.is_some() {
            return Err(RuntimeError::Tool(format!(
                "cross-run message rejected: sender {from_agent:?} belongs to run {:?}, but {:?} is not in that run",
                sender.run_id.as_deref().unwrap_or_default(),
                recipient.id
            )));
        }
        let sender_lineage = read_lineage_file(&self.dir(&sender.id)?)?;
        if lineages_compatible(sender_lineage.as_ref(), recipient_lineage.as_ref()) {
            return Ok(());
        }
        Err(RuntimeError::Tool(format!(
            "unauthorized sender {from_agent:?}: not a sibling or parent of {:?}",
            recipient.id
        )))
    }
}

fn write_atomic_json(dir: &Path, filename: &str, value: &impl Serialize) -> Result<()> {
    let target = dir.join(filename);
    if target.is_symlink() {
        return Err(RuntimeError::Integrity(format!(
            "refusing symlinked agent file {filename}"
        )));
    }
    let bytes = serde_json::to_vec(value)?;
    let seq = CURSOR_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{filename}.tmp.{}.{seq}", std::process::id()));
    fs::write(&tmp, &bytes)?;
    if let Err(err) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

fn write_lineage_file(dir: &Path, lineage: &SessionLineageRecord) -> Result<()> {
    write_atomic_json(dir, "lineage.json", lineage)
}

fn read_native_session_file(dir: &Path, id: &str) -> Result<Option<(String, String)>> {
    let path = dir.join("native_session.json");
    if path.is_symlink() {
        return Err(RuntimeError::Integrity(format!(
            "refusing symlinked native session for {id}"
        )));
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let record: NativeSessionRecord = serde_json::from_slice(&bytes)?;
    if record.harness.trim().is_empty()
        || !crate::adapters::is_valid_native_session_id(&record.session_id)
    {
        return Ok(None);
    }
    Ok(Some((record.harness, record.session_id)))
}

fn clear_native_session_file(dir: &Path) -> Result<()> {
    let path = dir.join("native_session.json");
    if path.is_symlink() {
        return Err(RuntimeError::Integrity(
            "refusing symlinked native session".into(),
        ));
    }
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn resolve_steer_mode(dir: &Path, id: &str, harness: &str) -> Result<&'static str> {
    if matches!(harness, "builtin" | "morpheus") {
        return Ok("native_mid_turn");
    }
    if crate::adapters::supports_interrupt_resume_steering(harness) {
        let canonical = crate::adapters::harness_spec(harness)
            .map(|spec| spec.name)
            .unwrap_or(harness);
        if let Some((recorded_harness, session_id)) = read_native_session_file(dir, id)? {
            let recorded_canonical = crate::adapters::harness_spec(&recorded_harness)
                .map(|spec| spec.name)
                .unwrap_or(recorded_harness.as_str());
            if recorded_canonical == canonical && !session_id.is_empty() {
                return Ok("interrupt_resume");
            }
        }
    }
    Ok("unsupported")
}

fn read_lineage_file(dir: &Path) -> Result<Option<SessionLineageRecord>> {
    let path = dir.join("lineage.json");
    if path.is_symlink() {
        return Err(RuntimeError::Integrity(
            "refusing symlinked agent lineage".into(),
        ));
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let record: SessionLineageRecord = serde_json::from_slice(&bytes)?;
    Ok(Some(record))
}

fn lineages_compatible(
    left: Option<&SessionLineageRecord>,
    right: Option<&SessionLineageRecord>,
) -> bool {
    match (left, right) {
        (Some(a), Some(b)) => {
            if let (Some(ra), Some(rb)) = (
                a.root_conversation_id.as_deref(),
                b.root_conversation_id.as_deref(),
            ) {
                if ra == rb {
                    return true;
                }
            }
            if let (Some(pa), Some(pb)) = (
                a.parent_conversation_id.as_deref(),
                b.parent_conversation_id.as_deref(),
            ) {
                if pa == pb {
                    return true;
                }
            }
            false
        }
        // Fail closed when either side lacks explicit lineage metadata.
        _ => false,
    }
}

fn read_cursor(dir: &Path, id: &str) -> Result<MessageCursor> {
    let path = dir.join("messages.cursor");
    if path.is_symlink() {
        return Err(RuntimeError::Integrity(format!(
            "refusing symlinked message cursor for {id}"
        )));
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(MessageCursor::default()),
        Err(e) => return Err(e.into()),
    };
    let cursor: MessageCursor = serde_json::from_slice(&bytes)?;
    Ok(cursor)
}

fn write_cursor(dir: &Path, id: &str, cursor: &MessageCursor) -> Result<()> {
    let path = dir.join("messages.cursor");
    if path.is_symlink() {
        return Err(RuntimeError::Integrity(format!(
            "refusing symlinked message cursor for {id}"
        )));
    }
    write_atomic_json(dir, "messages.cursor", cursor)
}

fn read_raw_messages(dir: &Path, id: &str) -> Result<Vec<AgentMessage>> {
    let path = dir.join("messages.jsonl");
    if path.is_symlink() {
        return Err(RuntimeError::Integrity(format!(
            "refusing symlinked inbox for {id}"
        )));
    }
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let end = file.metadata()?.len();
    let mut reader = BufReader::new(file.take(end));
    let mut line = Vec::new();
    let mut out = Vec::new();
    loop {
        line.clear();
        reader.read_until(b'\n', &mut line)?;
        if !line.ends_with(b"\n") {
            break;
        }
        let message: AgentMessage = serde_json::from_slice(&line)?;
        if message.to_agent != id {
            return Err(RuntimeError::Integrity(format!(
                "wrong recipient in inbox for {id}"
            )));
        }
        out.push(message);
    }
    Ok(out)
}

fn read_messages(dir: &Path, id: &str, unread_only: bool) -> Result<Vec<AgentMessage>> {
    let cursor = read_cursor(dir, id)?;
    let raw = read_raw_messages(dir, id)?;
    let mut out = Vec::with_capacity(raw.len());
    for mut msg in raw {
        let delivered = msg.sequence <= cursor.last_delivered_sequence;
        if delivered {
            msg.delivered_at_unix_ms = cursor
                .delivered_at
                .get(&msg.sequence)
                .copied()
                .or(Some(msg.created_at_unix_ms));
            if unread_only {
                continue;
            }
        }
        out.push(msg);
    }
    Ok(out)
}

fn add_steps(rows: &mut BTreeMap<String, Agent>, run: &PlanRun, only: Option<&str>) {
    for step in &run.steps {
        let lineage = SessionLineageRecord::delegated(
            &run.tab,
            None,
            &step.role,
            Some(&step.id),
            Some(&run.id),
        );
        let Some(id) = lineage.lineage.agent_id else {
            continue;
        };
        if !valid_id(&id) || only.is_some_and(|wanted| wanted != id) {
            continue;
        }
        let target = match step.role.as_str() {
            "implementer" => run.roster.implementer.as_ref(),
            "reviewer" => run.roster.reviewer.as_ref(),
            _ => None,
        };
        let mut status = step.status.clone();
        if matches!(status.as_str(), "running" | "pending") && run.status != PlanRunStatus::Running
        {
            status = run.status.label().into();
        }
        rows.insert(
            id.clone(),
            Agent {
                id,
                run_id: Some(run.id.clone()),
                task_id: Some(step.id.clone()),
                role: step.role.clone(),
                harness: target.map(|t| t.harness.clone()).unwrap_or_default(),
                model: target.map(|t| t.model.clone()).unwrap_or_default(),
                status,
                run_status: Some(run.status),
                attempts: step.attempts.len(),
                updated_at_unix_ms: run.updated_at_unix_ms,
                task: only.and_then(|_| {
                    run.plan
                        .steps
                        .iter()
                        .find(|s| s.id == step.id)
                        .map(|s| s.task.clone())
                }),
                output: only.and_then(|_| step.attempts.last().map(|a| a.output.clone())),
                ..Agent::default()
            },
        );
    }
}

/// RAII guard for a worker's `worker.lock` open-file-description lease.
/// Explicitly unlocks before closing the descriptor so a sibling thread caught
/// between `fork()` and `execve()` cannot keep the `flock(2)` lock alive after
/// the monitor is dropped.
struct WorkerLease(File);

impl Drop for WorkerLease {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

// No lease file means a legacy or imported recording. An unlocked lease on a
// non-terminal stream is evidence the recording process went away.
fn worker_present(dir: &Path) -> Result<bool> {
    let path = dir.join("worker.lock");
    if path.is_symlink() {
        return Err(RuntimeError::Integrity(
            "refusing symlinked worker lock".into(),
        ));
    }
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e.into()),
    };
    match file.try_lock_shared() {
        Ok(()) => {
            let _ = file.unlock();
            Ok(false)
        }
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

fn read_agent(dir: &Path, id: &str, agent: &mut Agent, detail: bool) -> Result<()> {
    let journal_status = agent.status.clone();
    replay(dir, id, &mut 0, |event| {
        if agent.id.is_empty() {
            agent.id = id.into();
            agent.run_id.clone_from(&event.run_id);
            agent.task_id.clone_from(&event.task_id);
            agent.status = "running".into();
        }
        agent.observe(&event, detail);
        Ok(true)
    })?;
    if !journal_status.is_empty() && journal_status != "running" {
        agent.status = journal_status;
    }
    if agent.status == "running" && !worker_present(dir)? {
        agent.status = "interrupted".into();
    }
    Ok(())
}

fn replay(
    dir: &Path,
    id: &str,
    offset: &mut u64,
    mut visit: impl FnMut(AgentEvent) -> Result<bool>,
) -> Result<()> {
    let path = dir.join("events.jsonl");
    if path.is_symlink() {
        return Err(RuntimeError::Integrity(format!(
            "refusing symlinked event stream for {id}"
        )));
    }
    let mut file = match File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    // Bound a snapshot even if a busy writer outpaces the reader.
    let end = file.metadata()?.len();
    if end == *offset {
        return Ok(());
    }
    if end < *offset {
        return Err(RuntimeError::Integrity(format!(
            "truncated event stream for {id}"
        )));
    }
    file.seek(SeekFrom::Start(*offset))?;
    let mut reader = BufReader::new(file.take(end - *offset));
    let mut line = Vec::new();
    loop {
        line.clear();
        reader.read_until(b'\n', &mut line)?;
        if !line.ends_with(b"\n") {
            break;
        }
        let event: AgentEvent = serde_json::from_slice(&line)?;
        if event.agent_id != id {
            return Err(RuntimeError::Integrity(format!(
                "wrong agent in stream for {id}"
            )));
        }
        *offset += line.len() as u64;
        if !visit(event)? {
            break;
        }
    }
    Ok(())
}

fn append_line(file: &mut File, value: &impl Serialize) -> Result<u64> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    file.write_all(&bytes)?;
    Ok(bytes.len() as u64)
}

/// All publishers (including CLI steer and the worker) serialize on the
/// event file. The monitor keeps its descriptor and reads only intervening
/// records when another publisher advanced the sequence.
struct Log {
    dir: PathBuf,
    file: File,
    id: String,
    run_id: Option<String>,
    task_id: Option<String>,
    sequence: u64,
    offset: u64,
    finished: bool,
}

impl Log {
    fn open(dir: &Path, id: &str, run_id: Option<String>, task_id: Option<String>) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join("events.jsonl");
        if path.is_symlink() {
            return Err(RuntimeError::Integrity(format!(
                "refusing symlinked event stream for {id}"
            )));
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(path)?;
        Ok(Self {
            dir: dir.into(),
            file,
            id: id.into(),
            run_id,
            task_id,
            sequence: 0,
            offset: 0,
            finished: false,
        })
    }

    fn locked<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.file.lock()?;
        let result = self.refresh().and_then(|_| f(self));
        self.file.unlock()?;
        result
    }

    fn refresh(&mut self) -> Result<()> {
        let len = self.file.metadata()?.len();
        if self.offset == len {
            return Ok(());
        }
        // Another writer appended. Read just the last complete row, growing
        // the window for unusually long prompts or terminal output.
        let mut window = 1024;
        let mut bytes = Vec::new();
        loop {
            let start = len.saturating_sub(window);
            self.file.seek(SeekFrom::Start(start))?;
            bytes.clear();
            self.file.read_to_end(&mut bytes)?;
            let Some(rows) = bytes.strip_suffix(b"\n") else {
                return Err(RuntimeError::Integrity(format!(
                    "partial event for agent {}",
                    self.id
                )));
            };
            let line = match rows.iter().rposition(|b| *b == b'\n') {
                Some(pos) => &rows[pos + 1..],
                None if start == 0 => rows,
                None => {
                    window = window.saturating_mul(2);
                    continue;
                }
            };
            let event: AgentEvent = serde_json::from_slice(line)?;
            if event.agent_id != self.id || (self.run_id.is_some() && self.run_id != event.run_id) {
                return Err(RuntimeError::Integrity(format!(
                    "wrong agent or run in stream for {}",
                    self.id
                )));
            }
            self.sequence = event.sequence;
            self.run_id = event.run_id;
            self.task_id = event.task_id;
            self.finished = terminal(&event.kind);
            self.offset = len;
            return Ok(());
        }
    }

    fn append(&mut self, kind: Kind) -> Result<()> {
        let event = AgentEvent {
            agent_id: self.id.clone(),
            run_id: self.run_id.clone(),
            task_id: self.task_id.clone(),
            sequence: self
                .sequence
                .checked_add(1)
                .ok_or_else(|| RuntimeError::Integrity("agent sequence overflow".into()))?,
            timestamp_unix_ms: crate::now_unix_ms(),
            kind,
        };
        self.offset += append_line(&mut self.file, &event)?;
        self.sequence = event.sequence;
        self.finished = terminal(&event.kind);
        Ok(())
    }

    fn drain(&mut self, mut apply: Option<&mut dyn FnMut(&str)>) -> Result<()> {
        let path = self.dir.join("steer.jsonl");
        if path.is_symlink() {
            return Err(RuntimeError::Integrity(format!(
                "refusing symlinked steering queue for {}",
                self.id
            )));
        }
        if !path.try_exists()? {
            return Ok(());
        }
        let queue = BufReader::new(File::open(&path)?);
        for line in queue.lines() {
            let instruction: String = serde_json::from_str(&line?)?;
            if let Some(push) = apply.as_mut() {
                self.append(Kind::SteeringUpdated {
                    state: SteeringState::Delivered,
                    instruction: instruction.clone(),
                })?;
                push(&instruction);
            }
            self.append(Kind::SteeringUpdated {
                state: if apply.is_some() {
                    SteeringState::Applied
                } else {
                    SteeringState::Expired
                },
                instruction,
            })?;
        }
        fs::remove_file(path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_support::temp_dir, DispatchEvent, TeamPlan};
    use serde_json::json;

    fn started(harness: &str) -> DispatchEvent {
        DispatchEvent::Started {
            id: "local".into(),
            role: "reviewer".into(),
            harness: harness.into(),
            model: "model".into(),
            task: "review the change".into(),
        }
    }

    fn finished() -> DispatchEvent {
        DispatchEvent::Finished {
            id: "local".into(),
            status: "ok".into(),
            output: "done".into(),
            is_error: false,
            duration_ms: 5,
        }
    }

    fn events(store: &AgentStore, id: &str) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        store
            .watch(id, false, |event| {
                events.push(event);
                Ok(())
            })
            .unwrap();
        events
    }

    #[test]
    fn journal_steps_are_distinct_read_only_and_terminal_state_wins() {
        let dir = temp_dir("agent-journal");
        let store = AgentStore::new(&dir);
        let plan: TeamPlan = serde_json::from_value(json!({
            "goal": "compare",
            "steps": [
                {"role": "reviewer", "id": "red/team", "task": "review"},
                {"role": "reviewer", "id": "red-team", "task": "compare"}
            ]
        }))
        .unwrap();
        let config = DispatchConfig::default();
        let mut run = PlanRun::new(&dir, "main", &plan, "compare", &config);
        run.record_started("red/team", "reviewer");
        let journal = PlanJournal::create(&dir, run).unwrap();
        let original = fs::read(journal.path()).unwrap();
        let lineage = journal.step_lineage("red/team", "reviewer");
        let id = lineage.agent_id.as_deref().unwrap();
        let rows = store.list().unwrap();
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0].id, rows[1].id);
        assert_eq!(store.inspect(id).unwrap().status, "running");
        let pending = rows.iter().find(|row| row.id != id).unwrap();
        assert_eq!(pending.status, "pending");
        assert!(store.steer(&pending.id, "later").is_err());
        assert_eq!(fs::read(journal.path()).unwrap(), original);
        let monitor = store.monitor(&config, &lineage).unwrap();
        monitor.emit(started("morpheus"));
        assert_eq!(store.list().unwrap().len(), 2);
        journal
            .update(|run| run.status = PlanRunStatus::Cancelled)
            .unwrap();
        assert_eq!(store.inspect(id).unwrap().status, "cancelled");
        assert!(store.steer(id, "too late").is_err());
        assert_eq!(events(&store, id).len(), 1);
        drop(monitor);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn competing_steers_keep_one_sequence_and_are_consumed_once() {
        let dir = temp_dir("agent-mailbox");
        let store = AgentStore::new(&dir);
        let lineage = SessionLineageRecord::delegated("main", None, "reviewer", None, None);
        let id = lineage.agent_id.as_deref().unwrap();
        let monitor = store.monitor(&DispatchConfig::default(), &lineage).unwrap();
        monitor.emit(started("morpheus"));
        assert!(store.steer(id, "  ").is_err());
        std::thread::scope(|scope| {
            for index in 0..8 {
                let store = &store;
                scope.spawn(move || {
                    assert_eq!(
                        store.steer(id, &format!("note {index}\nline two")).unwrap(),
                        SteeringState::Queued
                    );
                });
            }
        });
        monitor.emit(DispatchEvent::Connected { id: "local".into() });
        let mut seen = Vec::new();
        store
            .consume(id, |text| seen.push(text.to_owned()))
            .unwrap();
        store
            .consume(id, |_| panic!("replayed a delivered steer"))
            .unwrap();
        assert_eq!(seen.len(), 8);
        let all = events(&store, id);
        assert_eq!(all.len(), 26);
        for (i, event) in all.iter().enumerate() {
            assert_eq!(event.agent_id, id);
            assert_eq!(event.sequence, i as u64 + 1);
        }
        for (i, text) in seen.into_iter().enumerate() {
            for (pos, state) in [
                (i + 1, SteeringState::Queued),
                (10 + 2 * i, SteeringState::Delivered),
                (11 + 2 * i, SteeringState::Applied),
            ] {
                assert_eq!(
                    all[pos].kind,
                    Kind::SteeringUpdated {
                        state,
                        instruction: text.clone()
                    }
                );
            }
        }
        store.steer(id, "missed the final boundary").unwrap();
        monitor.emit(finished());
        assert_eq!(
            store.inspect(id).unwrap().steering,
            Some(SteeringState::Expired)
        );
        assert!(store.steer(id, "after completion").is_err());
        monitor.emit(started("morpheus"));
        store
            .consume(id, |_| panic!("expired steer reached the next attempt"))
            .unwrap();
        drop(monitor);
        assert_eq!(store.inspect(id).unwrap().status, "interrupted");
        assert!(store.steer(id, "orphan").is_err());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn external_steering_is_observably_unsupported() {
        let dir = temp_dir("agent-external");
        let store = AgentStore::new(&dir);
        let lineage = SessionLineageRecord::delegated("parent", None, "reviewer", None, None);
        let id = lineage.agent_id.as_deref().unwrap();
        let monitor = store.monitor(&DispatchConfig::default(), &lineage).unwrap();
        monitor.emit(started("claude"));
        assert_eq!(
            store.steer(id, "do it").unwrap(),
            SteeringState::Unsupported
        );
        assert!(!store.dir(id).unwrap().join("steer.jsonl").exists());
        assert_eq!(
            store.inspect(id).unwrap().steering,
            Some(SteeringState::Unsupported)
        );
        monitor.emit(finished());
        let mut replayed = 0;
        store
            .watch(id, true, |_| {
                replayed += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(replayed, 3);
        drop(monitor);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn all_seven_message_kinds_roundtrip_and_deliver_to_running_and_pending_agents() {
        let dir = temp_dir("agent-msg-kinds");
        let store = AgentStore::new(&dir);
        let plan: TeamPlan = serde_json::from_value(json!({
            "goal": "ship feature",
            "steps": [
                {"role": "implementer", "id": "impl", "task": "build it"},
                {"role": "reviewer", "id": "rev", "task": "review it", "depends_on": ["impl"]}
            ]
        }))
        .unwrap();
        let config = DispatchConfig::default();
        let mut run = PlanRun::new(&dir, "main", &plan, "ship feature", &config);
        run.record_started("impl", "implementer");
        let journal = PlanJournal::create(&dir, run).unwrap();
        let impl_lineage = journal.step_lineage("impl", "implementer");
        let rev_lineage = journal.step_lineage("rev", "reviewer");
        let impl_id = impl_lineage.agent_id.as_deref().unwrap();
        let rev_id = rev_lineage.agent_id.as_deref().unwrap();
        let monitor = store.monitor(&config, &impl_lineage).unwrap();
        monitor.emit(started("morpheus"));

        // Peers in the same run discover each other and exclude self.
        let impl_peers = store.peers(impl_id).unwrap();
        assert_eq!(impl_peers.len(), 1);
        assert_eq!(impl_peers[0].id, rev_id);
        assert_eq!(impl_peers[0].status, "pending");

        // Send all 7 kinds from running implementer to pending reviewer.
        for (idx, kind) in AgentMessageKind::ALL.into_iter().enumerate() {
            let wire = serde_json::to_value(kind).unwrap();
            assert_eq!(wire.as_str(), Some(kind.as_str()));
            assert_eq!(kind.as_str().parse::<AgentMessageKind>().unwrap(), kind);

            let sent = store
                .send_message(AgentMessageDraft {
                    from_agent: impl_id.to_string(),
                    to_agent: rev_id.to_string(),
                    kind,
                    summary: format!("msg {idx}: {}", kind.as_str()),
                    body: Some(format!("detail {idx}")),
                    artifact_refs: vec![format!("src/file_{idx}.rs")],
                    reply_to: (idx > 0).then(|| format!("msg-{idx}")),
                })
                .unwrap();
            assert_eq!(sent.id, format!("msg-{}", idx + 1));
            assert_eq!(sent.sequence, (idx + 1) as u64);
            assert_eq!(sent.kind, kind);
            assert_eq!(sent.run_id.as_deref(), Some(journal.run_id().as_str()));
            assert!(sent.delivered_at_unix_ms.is_none());
        }

        // Pending reviewer stays pending, inspect exposes all 7 messages,
        // and events.jsonl recorded 7 MessageReceived events in sequence.
        let inspected = store.inspect(rev_id).unwrap();
        assert_eq!(inspected.status, "pending");
        assert_eq!(inspected.messages.len(), 7);
        assert_eq!(store.messages(rev_id, true).unwrap().len(), 7);
        let rev_events = events(&store, rev_id);
        assert_eq!(rev_events.len(), 7);
        for (i, event) in rev_events.iter().enumerate() {
            assert_eq!(event.sequence, (i + 1) as u64);
            assert!(matches!(
                &event.kind,
                Kind::MessageReceived { from_agent, .. } if from_agent == impl_id
            ));
        }

        // Consuming delivers all 7 once and advances the cursor atomically.
        let mut delivered = Vec::new();
        let count = store
            .consume_messages(rev_id, |block| delivered.push(block.to_owned()))
            .unwrap();
        assert_eq!(count, 7);
        assert_eq!(delivered.len(), 7);
        assert!(delivered[0].contains("kind=question"));
        assert!(delivered[6].contains("kind=assistance_request"));
        assert_eq!(store.messages(rev_id, true).unwrap().len(), 0);
        assert_eq!(store.messages(rev_id, false).unwrap().len(), 7);
        assert!(store
            .messages(rev_id, false)
            .unwrap()
            .iter()
            .all(|m| m.delivered_at_unix_ms.is_some()));
        let second = store
            .consume_messages(rev_id, |_| panic!("message delivered twice"))
            .unwrap();
        assert_eq!(second, 0);

        // Owning parent tab of the run can also message the running implementer.
        let from_parent = store
            .send_message(AgentMessageDraft {
                from_agent: "main".into(),
                to_agent: impl_id.into(),
                kind: AgentMessageKind::Correction,
                summary: "keep API compatible".into(),
                body: None,
                artifact_refs: Vec::new(),
                reply_to: None,
            })
            .unwrap();
        assert_eq!(from_parent.from_agent, "main");
        assert_eq!(from_parent.body_bytes, 0);

        drop(monitor);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn authorization_rejects_cross_run_spoofed_self_and_terminal_messages() {
        let dir = temp_dir("agent-msg-authz");
        let store = AgentStore::new(&dir);
        let config = DispatchConfig::default();

        let plan_a: TeamPlan = serde_json::from_value(json!({
            "goal": "run a",
            "steps": [{"role": "implementer", "id": "s1", "task": "a"}]
        }))
        .unwrap();
        let mut run_a = PlanRun::new(&dir, "tab-a", &plan_a, "a", &config);
        run_a.record_started("s1", "implementer");
        let journal_a = PlanJournal::create(&dir, run_a).unwrap();
        let lin_a = journal_a.step_lineage("s1", "implementer");
        let id_a = lin_a.agent_id.as_deref().unwrap();
        let mon_a = store.monitor(&config, &lin_a).unwrap();
        mon_a.emit(started("morpheus"));

        // Ensure a distinct run id for run B.
        std::thread::sleep(Duration::from_millis(2));
        let plan_b: TeamPlan = serde_json::from_value(json!({
            "goal": "run b",
            "steps": [{"role": "reviewer", "id": "s1", "task": "b"}]
        }))
        .unwrap();
        let mut run_b = PlanRun::new(&dir, "tab-b", &plan_b, "b", &config);
        run_b.record_started("s1", "reviewer");
        let journal_b = PlanJournal::create(&dir, run_b).unwrap();
        let lin_b = journal_b.step_lineage("s1", "reviewer");
        let id_b = lin_b.agent_id.as_deref().unwrap();
        let mon_b = store.monitor(&config, &lin_b).unwrap();
        mon_b.emit(started("morpheus"));

        // Direct-dispatch siblings under parent "main" and unrelated parent "other".
        let lin_d1 = SessionLineageRecord::delegated("main", None, "implementer", None, None);
        let lin_d2 = SessionLineageRecord::delegated("main", None, "reviewer", None, None);
        let lin_d3 = SessionLineageRecord::delegated("other", None, "reviewer", None, None);
        let id_d1 = lin_d1.agent_id.as_deref().unwrap();
        let id_d2 = lin_d2.agent_id.as_deref().unwrap();
        let id_d3 = lin_d3.agent_id.as_deref().unwrap();
        let mon_d1 = store.monitor(&config, &lin_d1).unwrap();
        let mon_d2 = store.monitor(&config, &lin_d2).unwrap();
        let mon_d3 = store.monitor(&config, &lin_d3).unwrap();
        mon_d1.emit(started("morpheus"));
        mon_d2.emit(started("morpheus"));
        mon_d3.emit(started("morpheus"));

        let draft = |from: &str, to: &str| AgentMessageDraft {
            from_agent: from.into(),
            to_agent: to.into(),
            kind: AgentMessageKind::Finding,
            summary: "check invariant".into(),
            body: None,
            artifact_refs: Vec::new(),
            reply_to: None,
        };

        // Cross-run and unknown senders must be rejected.
        assert!(store.send_message(draft(id_a, id_b)).is_err());
        assert!(store.send_message(draft(id_a, id_d1)).is_err());
        assert!(store.send_message(draft(id_d1, id_a)).is_err());
        assert!(store.send_message(draft("spoofed-agent", id_a)).is_err());
        assert!(store.send_message(draft("spoofed-agent", id_d1)).is_err());
        assert!(store.send_message(draft(id_d3, id_d1)).is_err());
        // Self-messaging rejected.
        assert!(store.send_message(draft(id_a, id_a)).is_err());
        // Peers are isolated by run / lineage.
        assert!(store.peers(id_a).unwrap().is_empty());
        assert_eq!(store.peers(id_d1).unwrap().len(), 1);
        assert_eq!(store.peers(id_d1).unwrap()[0].id, id_d2);

        // Authorized direct sibling, parent tab, and operator succeed.
        assert!(store.send_message(draft(id_d1, id_d2)).is_ok());
        assert!(store.send_message(draft("main", id_d2)).is_ok());
        assert!(store.send_message(draft("operator", id_a)).is_ok());

        // Validation bounds: blank summary, blank body, oversized summary/body, too many refs.
        assert!(store
            .send_message(AgentMessageDraft {
                summary: "   ".into(),
                ..draft("operator", id_a)
            })
            .is_err());
        assert!(store
            .send_message(AgentMessageDraft {
                summary: "x".repeat(AGENT_MESSAGE_MAX_SUMMARY_BYTES + 1),
                ..draft("operator", id_a)
            })
            .is_err());
        assert!(store
            .send_message(AgentMessageDraft {
                body: Some("  \n ".into()),
                ..draft("operator", id_a)
            })
            .is_err());
        assert!(store
            .send_message(AgentMessageDraft {
                body: Some("b".repeat(AGENT_MESSAGE_MAX_BODY_BYTES + 1)),
                ..draft("operator", id_a)
            })
            .is_err());
        assert!(store
            .send_message(AgentMessageDraft {
                artifact_refs: (0..=AGENT_MESSAGE_MAX_ARTIFACT_REFS)
                    .map(|i| format!("a{i}"))
                    .collect(),
                ..draft("operator", id_a)
            })
            .is_err());

        // Terminal recipients (completed, failed, cancelled, interrupted) rejected.
        mon_a.emit(finished());
        assert!(store.send_message(draft("operator", id_a)).is_err());

        mon_b.emit(DispatchEvent::Finished {
            id: "local".into(),
            status: "failed".into(),
            output: "boom".into(),
            is_error: true,
            duration_ms: 1,
        });
        assert!(store.send_message(draft("operator", id_b)).is_err());

        mon_d1.emit(DispatchEvent::Finished {
            id: "local".into(),
            status: "cancelled".into(),
            output: "stop".into(),
            is_error: true,
            duration_ms: 1,
        });
        assert!(store.send_message(draft("operator", id_d1)).is_err());

        drop(mon_d2);
        assert_eq!(store.inspect(id_d2).unwrap().status, "interrupted");
        assert!(store.send_message(draft("operator", id_d2)).is_err());

        drop(mon_a);
        drop(mon_b);
        drop(mon_d1);
        drop(mon_d3);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn large_body_offloads_to_receipt_handle_and_recovers_verbatim() {
        let dir = temp_dir("agent-msg-receipt");
        let store = AgentStore::new(&dir);
        let lineage = SessionLineageRecord::delegated("main", None, "implementer", None, None);
        let id = lineage.agent_id.as_deref().unwrap();
        let monitor = store.monitor(&DispatchConfig::default(), &lineage).unwrap();
        monitor.emit(started("morpheus"));

        let large_body = "FINDING_DETAIL:".repeat(300);
        assert!(large_body.len() > AGENT_MESSAGE_INLINE_LIMIT_BYTES);

        let sent = store
            .send_message(AgentMessageDraft {
                from_agent: "operator".into(),
                to_agent: id.into(),
                kind: AgentMessageKind::ArtifactReference,
                summary: "full stack trace attached".into(),
                body: Some(large_body.clone()),
                artifact_refs: vec!["logs/trace.txt".into()],
                reply_to: None,
            })
            .unwrap();

        assert!(
            sent.body.is_none(),
            "large body must be offloaded, not stored inline"
        );
        let handle = sent.body_handle.as_deref().expect("receipt handle");
        assert!(handle.starts_with("sha256:"));
        assert_eq!(sent.body_bytes, large_body.len() as u64);

        // Verify the handle recovers exact bytes through MemoryStore::read_handle.
        let recovered = MemoryStore::open(&dir)
            .unwrap()
            .read_handle(handle)
            .unwrap();
        assert_eq!(String::from_utf8(recovered).unwrap(), large_body);

        // Formatted delivery block references the receipt instead of repeating payload.
        let mut blocks = Vec::new();
        store
            .consume_messages(id, |block| blocks.push(block.to_owned()))
            .unwrap();
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].contains(handle));
        assert!(blocks[0].contains("read_handle"));
        assert!(!blocks[0].contains(&large_body));

        drop(monitor);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_senders_preserve_monotonic_sequences_and_enforce_inbox_cap() {
        let dir = temp_dir("agent-msg-concurrent");
        let store = AgentStore::new(&dir);
        let lineage = SessionLineageRecord::delegated("main", None, "implementer", None, None);
        let id = lineage.agent_id.as_deref().unwrap();
        let monitor = store.monitor(&DispatchConfig::default(), &lineage).unwrap();
        monitor.emit(started("morpheus"));

        std::thread::scope(|scope| {
            for index in 0..12 {
                let store = &store;
                scope.spawn(move || {
                    store
                        .send_message(AgentMessageDraft {
                            from_agent: "operator".into(),
                            to_agent: id.into(),
                            kind: AgentMessageKind::DependencyNotification,
                            summary: format!("dep ready {index}"),
                            body: Some(format!("payload {index}")),
                            artifact_refs: Vec::new(),
                            reply_to: None,
                        })
                        .unwrap();
                });
            }
        });

        let all_events = events(&store, id);
        assert_eq!(all_events.len(), 13);
        for (i, event) in all_events.iter().enumerate() {
            assert_eq!(event.sequence, (i + 1) as u64);
        }

        let msgs = store.messages(id, false).unwrap();
        assert_eq!(msgs.len(), 12);
        for (i, msg) in msgs.iter().enumerate() {
            assert_eq!(msg.sequence, (i + 1) as u64);
            assert_eq!(msg.id, format!("msg-{}", i + 1));
        }

        // Fill up to inbox cap (64) and verify the 65th message is rejected.
        for i in 12..AGENT_MESSAGE_INBOX_LIMIT {
            store
                .send_message(AgentMessageDraft {
                    from_agent: "operator".into(),
                    to_agent: id.into(),
                    kind: AgentMessageKind::Question,
                    summary: format!("q {i}"),
                    body: None,
                    artifact_refs: Vec::new(),
                    reply_to: None,
                })
                .unwrap();
        }
        let overflow = store.send_message(AgentMessageDraft {
            from_agent: "operator".into(),
            to_agent: id.into(),
            kind: AgentMessageKind::Question,
            summary: "overflow".into(),
            body: None,
            artifact_refs: Vec::new(),
            reply_to: None,
        });
        assert!(overflow.is_err());
        assert_eq!(
            store.messages(id, false).unwrap().len(),
            AGENT_MESSAGE_INBOX_LIMIT
        );

        drop(monitor);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_agent_files_are_rejected_with_integrity_error() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("agent-symlink-integrity");
        let outside = temp_dir("agent-symlink-outside");
        let store = AgentStore::new(&dir);

        // 1. Symlinked events.jsonl pointing outside must fail inspect and watch with Integrity.
        let id = "symlink-events-agent";
        let external_events = outside.join("leaked-events.jsonl");
        let leaked_event = AgentEvent {
            agent_id: id.into(),
            run_id: None,
            task_id: None,
            sequence: 1,
            timestamp_unix_ms: 1,
            kind: Kind::Spawned {
                role: "reviewer".into(),
                harness: "morpheus".into(),
                model: "model".into(),
                task: "secret external task".into(),
            },
        };
        fs::write(
            &external_events,
            format!("{}\n", serde_json::to_string(&leaked_event).unwrap()),
        )
        .unwrap();
        let agent_dir = dir.join("agents").join(id);
        fs::create_dir_all(&agent_dir).unwrap();
        symlink(&external_events, agent_dir.join("events.jsonl")).unwrap();

        let inspect_err = store.inspect(id).unwrap_err();
        assert!(
            matches!(inspect_err, RuntimeError::Integrity(ref msg) if msg.contains("symlinked event stream")),
            "expected Integrity error on inspect, got: {inspect_err:?}"
        );
        let watch_err = store.watch(id, false, |_| Ok(())).unwrap_err();
        assert!(
            matches!(watch_err, RuntimeError::Integrity(ref msg) if msg.contains("symlinked event stream")),
            "expected Integrity error on watch, got: {watch_err:?}"
        );

        // 2. Symlinked worker.lock must fail monitor, inspect, and watch with Integrity.
        let lock_id = "symlink-lock-agent";
        let lock_dir = dir.join("agents").join(lock_id);
        fs::create_dir_all(&lock_dir).unwrap();
        let external_lock = outside.join("external.lock");
        fs::write(&external_lock, b"").unwrap();
        symlink(&external_lock, lock_dir.join("worker.lock")).unwrap();
        let lock_lineage = SessionLineageRecord::delegated("main", None, "reviewer", None, None);
        let mut custom_lock_lineage = lock_lineage;
        custom_lock_lineage.lineage.agent_id = Some(lock_id.into());
        let monitor_err = store
            .monitor(&DispatchConfig::default(), &custom_lock_lineage)
            .unwrap_err();
        assert!(
            matches!(monitor_err, RuntimeError::Integrity(ref msg) if msg.contains("symlinked worker lock")),
            "expected Integrity error on monitor with symlinked worker.lock, got: {monitor_err:?}"
        );
        let lock_event = AgentEvent {
            agent_id: lock_id.into(),
            ..leaked_event
        };
        fs::write(
            lock_dir.join("events.jsonl"),
            format!("{}\n", serde_json::to_string(&lock_event).unwrap()),
        )
        .unwrap();
        let lock_inspect_err = store.inspect(lock_id).unwrap_err();
        assert!(
            matches!(lock_inspect_err, RuntimeError::Integrity(ref msg) if msg.contains("symlinked worker lock")),
            "expected Integrity error on inspect with symlinked worker.lock, got: {lock_inspect_err:?}"
        );

        // 3. Symlinked steer.jsonl must fail steer and consume with Integrity.
        let steer_lineage =
            SessionLineageRecord::delegated("main", None, "implementer", None, None);
        let steer_id = steer_lineage.agent_id.as_deref().unwrap();
        let monitor = store
            .monitor(&DispatchConfig::default(), &steer_lineage)
            .unwrap();
        monitor.emit(started("morpheus"));
        let external_steer = outside.join("external-steer.jsonl");
        fs::write(&external_steer, "\"injected\"\n").unwrap();
        symlink(
            &external_steer,
            store.dir(steer_id).unwrap().join("steer.jsonl"),
        )
        .unwrap();
        let steer_err = store.steer(steer_id, "legit steer").unwrap_err();
        assert!(
            matches!(steer_err, RuntimeError::Integrity(ref msg) if msg.contains("symlinked steering queue")),
            "expected Integrity error on steer, got: {steer_err:?}"
        );
        let consume_err = store.consume(steer_id, |_| {}).unwrap_err();
        assert!(
            matches!(consume_err, RuntimeError::Integrity(ref msg) if msg.contains("symlinked steering queue")),
            "expected Integrity error on consume, got: {consume_err:?}"
        );

        drop(monitor);
        fs::remove_dir_all(dir).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn direct_dispatch_lineage_authorization_fails_closed_without_lineage_file() {
        let dir = temp_dir("agent-lineage-fail-closed");
        let store = AgentStore::new(&dir);
        let config = DispatchConfig::default();

        // Monitored direct-dispatch agent with explicit lineage.json.
        let with_lineage = SessionLineageRecord::delegated("main", None, "implementer", None, None);
        let with_id = with_lineage.agent_id.as_deref().unwrap();
        let mon_with = store.monitor(&config, &with_lineage).unwrap();
        mon_with.emit(started("morpheus"));

        // Two running direct-dispatch agents without lineage.json.
        let lin_a = SessionLineageRecord::delegated("main", None, "reviewer", None, None);
        let id_a = lin_a.agent_id.as_deref().unwrap();
        let mon_a = store.monitor(&config, &lin_a).unwrap();
        mon_a.emit(started("morpheus"));
        fs::remove_file(store.dir(id_a).unwrap().join("lineage.json")).unwrap();

        let lin_b = SessionLineageRecord::delegated("other", None, "reviewer", None, None);
        let id_b = lin_b.agent_id.as_deref().unwrap();
        let mon_b = store.monitor(&config, &lin_b).unwrap();
        mon_b.emit(started("morpheus"));
        fs::remove_file(store.dir(id_b).unwrap().join("lineage.json")).unwrap();

        let draft = |from: &str, to: &str| AgentMessageDraft {
            from_agent: from.into(),
            to_agent: to.into(),
            kind: AgentMessageKind::Finding,
            summary: "unauthorized probe".into(),
            body: None,
            artifact_refs: Vec::new(),
            reply_to: None,
        };

        // Lineage-less agents must not appear in peers() of monitored or other lineage-less agents.
        assert!(store.peers(with_id).unwrap().is_empty());
        assert!(store.peers(id_a).unwrap().is_empty());
        assert!(store.peers(id_b).unwrap().is_empty());

        // (None, Some), (Some, None), and (None, None) must all fail closed.
        assert!(store.send_message(draft(id_a, with_id)).is_err());
        assert!(store.send_message(draft(with_id, id_a)).is_err());
        assert!(store.send_message(draft(id_a, id_b)).is_err());

        // Parent tab sending directly to its monitored child and operator messaging still work.
        assert!(store.send_message(draft("main", with_id)).is_ok());
        assert!(store.send_message(draft("operator", id_a)).is_ok());

        drop(mon_with);
        drop(mon_a);
        drop(mon_b);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn watch_follow_stays_attached_for_pending_plan_step_with_messages_until_completion() {
        let dir = temp_dir("agent-watch-pending-msg");
        let store = AgentStore::new(&dir);
        let plan: TeamPlan = serde_json::from_value(json!({
            "goal": "watch pending step",
            "steps": [
                {"role": "implementer", "id": "impl", "task": "build"},
                {"role": "reviewer", "id": "rev", "task": "review", "depends_on": ["impl"]}
            ]
        }))
        .unwrap();
        let config = DispatchConfig::default();
        let mut run = PlanRun::new(&dir, "main", &plan, "watch pending step", &config);
        run.record_started("impl", "implementer");
        let journal = PlanJournal::create(&dir, run).unwrap();
        let rev_lineage = journal.step_lineage("rev", "reviewer");
        let rev_id = rev_lineage.agent_id.as_deref().unwrap().to_string();

        // Queue a message while `rev` is still pending (no worker.lock yet).
        store
            .send_message(AgentMessageDraft {
                from_agent: "operator".into(),
                to_agent: rev_id.clone(),
                kind: AgentMessageKind::ReviewRequest,
                summary: "check edge cases".into(),
                body: None,
                artifact_refs: Vec::new(),
                reply_to: None,
            })
            .unwrap();
        assert!(!store.dir(&rev_id).unwrap().join("worker.lock").exists());

        let watch_store = store.clone();
        let watch_id = rev_id.clone();
        let watcher = std::thread::spawn(move || {
            let mut seen = Vec::new();
            watch_store
                .watch(&watch_id, true, |event| {
                    seen.push(event);
                    Ok(())
                })
                .unwrap();
            seen
        });

        // Wait across multiple watch poll intervals to verify follow does not exit while pending.
        std::thread::sleep(Duration::from_millis(250));
        assert!(
            !watcher.is_finished(),
            "watch(follow=true) exited early for pending step with queued message"
        );

        journal
            .update(|run| run.record_started("rev", "reviewer"))
            .unwrap();
        let monitor = store.monitor(&config, &rev_lineage).unwrap();
        monitor.emit(started("morpheus"));
        monitor.emit(finished());
        drop(monitor);

        let seen = watcher.join().expect("watcher thread panicked");
        assert_eq!(
            seen.len(),
            3,
            "expected MessageReceived, Spawned, Completed"
        );
        assert!(matches!(seen[0].kind, Kind::MessageReceived { .. }));
        assert!(matches!(seen[1].kind, Kind::Spawned { .. }));
        assert!(matches!(seen[2].kind, Kind::Completed { .. }));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn send_message_and_consume_work_for_plan_step_reset_to_pending_after_failure() {
        let dir = temp_dir("agent-msg-retry-pending");
        let store = AgentStore::new(&dir);
        let plan: TeamPlan = serde_json::from_value(json!({
            "goal": "retry failed step",
            "steps": [
                {"role": "reviewer", "id": "rev", "task": "review"}
            ]
        }))
        .unwrap();
        let config = DispatchConfig::default();
        let mut run = PlanRun::new(&dir, "main", &plan, "retry failed step", &config);
        run.record_started("rev", "reviewer");
        let journal = PlanJournal::create(&dir, run).unwrap();
        let rev_lineage = journal.step_lineage("rev", "reviewer");
        let rev_id = rev_lineage.agent_id.as_deref().unwrap();

        // Attempt 1 runs and fails, leaving Kind::Failed and an unlocked worker.lock.
        let monitor1 = store.monitor(&config, &rev_lineage).unwrap();
        monitor1.emit(started("claude"));
        monitor1.emit(DispatchEvent::Finished {
            id: "rev".into(),
            status: "failed".into(),
            output: "transient failure".into(),
            is_error: true,
            duration_ms: 10,
        });
        drop(monitor1);
        journal
            .update(|run| {
                run.record_finished("rev", "reviewer", 1, "failed", "transient", true, 10)
            })
            .unwrap();

        let draft = |summary: &str| AgentMessageDraft {
            from_agent: "operator".into(),
            to_agent: rev_id.into(),
            kind: AgentMessageKind::Correction,
            summary: summary.into(),
            body: Some("fix the timeout".into()),
            artifact_refs: Vec::new(),
            reply_to: None,
        };

        // Failed recipient must reject messages.
        assert!(store.send_message(draft("while failed")).is_err());

        // Reset step to pending inside a running plan (stale Kind::Failed + unlocked worker.lock).
        journal
            .update(|run| {
                run.status = PlanRunStatus::Running;
                for step in &mut run.steps {
                    if step.id == "rev" {
                        step.status = "pending".into();
                    }
                }
            })
            .unwrap();
        assert_eq!(store.inspect(rev_id).unwrap().status, "pending");

        // Sending to the reset pending step must succeed despite stale Kind::Failed / unlocked worker.lock.
        let sent = store.send_message(draft("retry guidance")).unwrap();
        assert_eq!(sent.sequence, 1);

        // Attempt 2 starts (monitor acquires worker.lock + emits Started/Spawned), then drains.
        journal
            .update(|run| run.record_started("rev", "reviewer"))
            .unwrap();
        let monitor2 = store.monitor(&config, &rev_lineage).unwrap();
        monitor2.emit(started("claude"));
        let mut drained = Vec::new();
        let count = store
            .consume_messages(rev_id, |block| drained.push(block.to_owned()))
            .unwrap();
        assert_eq!(count, 1);
        assert!(drained[0].contains("retry guidance"));
        assert!(store.messages(rev_id, true).unwrap().is_empty());

        drop(monitor2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn native_subagent_tracker_parses_claude_codex_and_opencode_and_persists_to_store() {
        let dir = temp_dir("native-subagents");
        let store = AgentStore::new(&dir);

        // 1. Claude: Task/Agent tool_use -> nested parent_tool_use_id tool + delta -> tool_result.
        let mut claude = NativeSubagentTracker::new("tab-main", "claude", "sonnet")
            .with_run_id(Some("run-1".into()));
        let spawn_events = claude.observe_line(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_task_1","name":"Task","input":{"subagent_type":"Explore","description":"Audit auth","prompt":"Inspect auth.rs"}}]}}"#,
        );
        assert_eq!(spawn_events.len(), 1);
        let child_id = spawn_events[0].agent_id.clone();
        assert!(child_id.starts_with("tab-main__sub_"), "{child_id}");
        assert!(valid_id(&child_id));
        assert!(matches!(
            &spawn_events[0].kind,
            Kind::Spawned { role, harness, task, .. }
                if role == "Explore" && harness == "claude" && task.contains("Audit auth")
        ));

        let nested_tool = claude.observe_line(
            r#"{"type":"assistant","parent_tool_use_id":"toolu_task_1","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_inner","name":"Read","input":{"file_path":"src/auth.rs"}},{"type":"text","text":"Found no issues"}]}}"#,
        );
        assert_eq!(nested_tool.len(), 2);
        assert!(matches!(
            &nested_tool[0].kind,
            Kind::ToolStarted { tool, summary } if tool == "Read" && summary == "src/auth.rs"
        ));
        assert!(matches!(
            &nested_tool[1].kind,
            Kind::AssistantDelta { text } if text == "Found no issues"
        ));

        let nested_delta = claude.observe_line(
            r#"{"type":"stream_event","parent_tool_use_id":"toolu_task_1","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":" in auth.rs"}}}"#,
        );
        assert_eq!(nested_delta.len(), 1);
        assert!(matches!(
            &nested_delta[0].kind,
            Kind::AssistantDelta { text } if text == " in auth.rs"
        ));

        let done_events = claude.observe_line(
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_task_1","is_error":false,"content":[{"type":"text","text":"Audit clean"}]}]}}"#,
        );
        assert_eq!(done_events.len(), 1);
        assert!(matches!(
            &done_events[0].kind,
            Kind::Completed { status, output, .. } if status == "completed" && output == "Audit clean"
        ));

        // Persist all Claude child events via AgentStore::record_native_subagent_event.
        for ev in spawn_events
            .into_iter()
            .chain(nested_tool)
            .chain(nested_delta)
            .chain(done_events)
        {
            store.record_native_subagent_event("tab-main", ev).unwrap();
        }
        let listed = store.list().unwrap();
        assert!(listed
            .iter()
            .any(|a| a.id == child_id && a.status == "completed"));
        let inspected = store.inspect(&child_id).unwrap();
        assert_eq!(inspected.role, "Explore");
        assert_eq!(inspected.harness, "claude");
        assert_eq!(inspected.output.as_deref(), Some("Audit clean"));
        let child_lineage = read_lineage_file(&store.dir(&child_id).unwrap())
            .unwrap()
            .expect("child lineage.json");
        assert_eq!(
            child_lineage.parent_conversation_id.as_deref(),
            Some("tab-main")
        );
        let watched = events(&store, &child_id);
        assert_eq!(watched.len(), 5);
        for (idx, ev) in watched.iter().enumerate() {
            assert_eq!(ev.sequence, (idx + 1) as u64);
        }

        // Claude Agent tool_use with is_error = true -> Failed.
        let err_spawn = claude.observe_line(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_agent_2","name":"Agent","input":{"prompt":"Run failing check"}}]}}"#,
        );
        assert_eq!(err_spawn.len(), 1);
        let err_done = claude.observe_line(
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_agent_2","is_error":true,"content":"permission denied"}]}}"#,
        );
        assert_eq!(err_done.len(), 1);
        assert!(matches!(
            &err_done[0].kind,
            Kind::Failed { output, .. } if output == "permission denied"
        ));

        // 2. Codex: item.started / item.updated / item.completed on collab_tool_call & subagent.
        let mut codex = NativeSubagentTracker::new("codex-parent", "codex", "gpt-5");
        let c1 = codex.observe_line(
            r#"{"type":"item.started","item":{"id":"call_1","type":"collab_tool_call","tool":"spawn_agent","role":"reviewer","arguments":{"prompt":"Check parser"}}}"#,
        );
        assert_eq!(c1.len(), 2);
        assert!(
            matches!(&c1[0].kind, Kind::Spawned { harness, role, task, .. } if harness == "codex" && role == "reviewer" && task == "Check parser")
        );
        assert!(matches!(&c1[1].kind, Kind::ToolStarted { tool, .. } if tool == "spawn_agent"));
        let c2 = codex.observe_line(
            r#"{"type":"item.updated","item":{"id":"call_1","type":"collab_tool_call","delta":"Scanning AST"}}"#,
        );
        assert_eq!(c2.len(), 1);
        assert!(matches!(&c2[0].kind, Kind::AssistantDelta { text } if text == "Scanning AST"));
        let c3 = codex.observe_line(
            r#"{"type":"item.completed","item":{"id":"call_1","type":"collab_tool_call","status":"completed","output":"Parser OK"}}"#,
        );
        assert_eq!(c3.len(), 1);
        assert!(matches!(&c3[0].kind, Kind::Completed { output, .. } if output == "Parser OK"));

        let c_err = codex.observe_line(
            r#"{"type":"item.completed","item":{"id":"call_2","type":"spawn_agent","status":"failed","error":"timeout"}}"#,
        );
        assert_eq!(c_err.len(), 2);
        assert!(matches!(&c_err[0].kind, Kind::Spawned { .. }));
        assert!(matches!(&c_err[1].kind, Kind::Failed { output, .. } if output == "timeout"));

        // 3. OpenCode: tool_use where part.tool is task/subtask/agent.
        let mut oc = NativeSubagentTracker::new("oc-parent", "opencode", "default");
        let o1 = oc.observe_line(
            r#"{"type":"tool_use","part":{"callID":"oc_call_1","tool":"subtask","state":{"status":"running","title":"Investigate cache","input":{"subagent_type":"general","description":"Inspect cache.rs"}}}}"#,
        );
        assert_eq!(o1.len(), 2);
        assert!(
            matches!(&o1[0].kind, Kind::Spawned { harness, role, .. } if harness == "opencode" && role == "general")
        );
        assert!(
            matches!(&o1[1].kind, Kind::ToolStarted { tool, summary } if tool == "subtask" && summary == "Investigate cache")
        );
        let o2 = oc.observe_line(
            r#"{"type":"tool_use","part":{"callID":"oc_call_1","tool":"subtask","state":{"status":"completed","output":"Cache verified"}}}"#,
        );
        assert_eq!(o2.len(), 1);
        assert!(
            matches!(&o2[0].kind, Kind::Completed { output, .. } if output == "Cache verified")
        );
        let o_err = oc.observe_line(
            r#"{"type":"tool_use","part":{"callID":"oc_call_2","tool":"agent","state":{"status":"error","error":"boom"}}}"#,
        );
        assert_eq!(o_err.len(), 2);
        assert!(matches!(&o_err[1].kind, Kind::Failed { output, .. } if output == "boom"));

        // 4. Cap enforcement (max_children) and malformed JSON safety.
        let mut bounded =
            NativeSubagentTracker::new("cap-parent", "claude", "sonnet").with_max_children(3);
        for i in 0..10 {
            let line = format!(
                r#"{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t_{i}","name":"Task","input":{{"prompt":"{}"}}}}]}}}}"#,
                "x".repeat(5000)
            );
            let evs = bounded.observe_line(&line);
            if i < 3 {
                assert_eq!(evs.len(), 1);
                if let Kind::Spawned { task, .. } = &evs[0].kind {
                    assert!(task.len() <= MAX_SUBAGENT_TASK_BYTES);
                } else {
                    panic!("expected Spawned");
                }
            } else {
                assert!(evs.is_empty(), "must cap tracked children at 3");
            }
        }
        assert_eq!(bounded.tracked_count(), 3);
        assert!(bounded.observe_line("{not valid json").is_empty());
        assert!(bounded.observe_line("").is_empty());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupt_resume_steering_contract_and_explicit_receipts() {
        let dir = temp_dir("agent-interrupt-resume-steer");
        let store = AgentStore::new(&dir);
        let lineage = SessionLineageRecord::delegated("main", None, "implementer", None, None);
        let id = lineage.agent_id.as_deref().unwrap();
        let monitor = store.monitor(&DispatchConfig::default(), &lineage).unwrap();
        monitor.emit(started("claude"));

        // Without an active native_session.json, external steering stays Unsupported.
        assert_eq!(store.steer_mode(id).unwrap(), "unsupported");
        assert_eq!(
            store.steer(id, "before session id").unwrap(),
            SteeringState::Unsupported
        );

        // Once the active native session ID is recorded, steering switches to interrupt_resume.
        store
            .record_native_session(id, "claude", "sid-xyz-7")
            .unwrap();
        assert_eq!(
            store.native_session(id).unwrap(),
            Some(("claude".to_string(), "sid-xyz-7".to_string()))
        );
        assert_eq!(store.steer_mode(id).unwrap(), "interrupt_resume");
        assert_eq!(store.steer(id, "redirect").unwrap(), SteeringState::Queued);

        // Interrupting transitions queued steers to Delivered.
        let taken = store.take_queued_steers_for_interrupt(id).unwrap();
        assert_eq!(taken, vec!["redirect".to_string()]);
        assert!(store
            .take_queued_steers_for_interrupt(id)
            .unwrap()
            .is_empty());

        // Spawn success transitions Delivered -> Applied; failure -> Rejected.
        store.mark_steers_applied(id, &taken, true).unwrap();
        assert_eq!(store.steer(id, "second").unwrap(), SteeringState::Queued);
        let taken2 = store.take_queued_steers_for_interrupt(id).unwrap();
        store.mark_steers_applied(id, &taken2, false).unwrap();

        let recorded = events(&store, id);
        let steer_states: Vec<(SteeringState, String)> = recorded
            .iter()
            .filter_map(|e| match &e.kind {
                Kind::SteeringUpdated { state, instruction } => Some((*state, instruction.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            steer_states,
            vec![
                (SteeringState::Unsupported, "before session id".to_string()),
                (SteeringState::Queued, "redirect".to_string()),
                (SteeringState::Delivered, "redirect".to_string()),
                (SteeringState::Applied, "redirect".to_string()),
                (SteeringState::Queued, "second".to_string()),
                (SteeringState::Delivered, "second".to_string()),
                (SteeringState::Rejected, "second".to_string()),
            ]
        );

        // Non-resumable harness stays unsupported even if native_session.json is written.
        let rx_lin = SessionLineageRecord::delegated("main", None, "reviewer", None, None);
        let rx_id = rx_lin.agent_id.as_deref().unwrap();
        let rx_mon = store.monitor(&DispatchConfig::default(), &rx_lin).unwrap();
        rx_mon.emit(started("reasonix"));
        store
            .record_native_session(rx_id, "reasonix", "rx-sid-1")
            .unwrap();
        assert_eq!(store.steer_mode(rx_id).unwrap(), "unsupported");
        assert_eq!(
            store.steer(rx_id, "redirect").unwrap(),
            SteeringState::Unsupported
        );

        drop(monitor);
        drop(rx_mon);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn native_session_cleared_on_terminal_and_non_running_steer_mode_not_interrupt_resume() {
        let dir = temp_dir("agent-native-session-terminal");
        let store = AgentStore::new(&dir);

        // 1. Terminal completion clears native_session.json and gates steer_mode.
        let comp_lin = SessionLineageRecord::delegated("main", None, "implementer", None, None);
        let comp_id = comp_lin.agent_id.as_deref().unwrap();
        let comp_mon = store
            .monitor(&DispatchConfig::default(), &comp_lin)
            .unwrap();
        comp_mon.emit(started("claude"));
        store
            .record_native_session(comp_id, "claude", "sid-comp-1")
            .unwrap();
        assert_eq!(store.steer_mode(comp_id).unwrap(), "interrupt_resume");
        comp_mon.emit(DispatchEvent::Finished {
            id: "s1".into(),
            status: "completed".into(),
            output: "done".into(),
            is_error: false,
            duration_ms: 5,
        });
        assert_eq!(store.native_session(comp_id).unwrap(), None);
        assert_ne!(store.steer_mode(comp_id).unwrap(), "interrupt_resume");
        assert_eq!(store.steer_mode(comp_id).unwrap(), "unsupported");
        // Even if a stale native_session.json reappears after completion, steer_mode stays unsupported.
        store
            .record_native_session(comp_id, "claude", "sid-stale-after-complete")
            .unwrap();
        assert_ne!(store.steer_mode(comp_id).unwrap(), "interrupt_resume");
        assert_eq!(store.steer_mode(comp_id).unwrap(), "unsupported");
        drop(comp_mon);

        // 2. Terminal failure clears native_session.json and gates steer_mode.
        let fail_lin = SessionLineageRecord::delegated("main", None, "reviewer", None, None);
        let fail_id = fail_lin.agent_id.as_deref().unwrap();
        let fail_mon = store
            .monitor(&DispatchConfig::default(), &fail_lin)
            .unwrap();
        fail_mon.emit(started("claude"));
        store
            .record_native_session(fail_id, "claude", "sid-fail-1")
            .unwrap();
        assert_eq!(store.steer_mode(fail_id).unwrap(), "interrupt_resume");
        fail_mon.emit(DispatchEvent::Finished {
            id: "s2".into(),
            status: "failed".into(),
            output: "boom".into(),
            is_error: true,
            duration_ms: 5,
        });
        assert_eq!(store.native_session(fail_id).unwrap(), None);
        assert_ne!(store.steer_mode(fail_id).unwrap(), "interrupt_resume");
        assert_eq!(store.steer_mode(fail_id).unwrap(), "unsupported");
        drop(fail_mon);

        // 3. Interrupted agent (lease dropped without terminal event) never reports interrupt_resume.
        let int_lin = SessionLineageRecord::delegated("main", None, "orphan", None, None);
        let int_id = int_lin.agent_id.as_deref().unwrap();
        assert_ne!(int_id, comp_id);
        let int_mon = store.monitor(&DispatchConfig::default(), &int_lin).unwrap();
        int_mon.emit(started("claude"));
        store
            .record_native_session(int_id, "claude", "sid-int-1")
            .unwrap();
        assert_eq!(store.steer_mode(int_id).unwrap(), "interrupt_resume");
        drop(int_mon);
        assert_eq!(store.inspect(int_id).unwrap().status, "interrupted");
        assert_ne!(store.steer_mode(int_id).unwrap(), "interrupt_resume");
        assert_eq!(store.steer_mode(int_id).unwrap(), "unsupported");

        // 4. clear_native_session removes regular files and rejects symlinked native_session.json.
        store.clear_native_session(int_id).unwrap();
        assert_eq!(store.native_session(int_id).unwrap(), None);
        #[cfg(unix)]
        {
            let ext = dir.join("external_session.json");
            fs::write(
                &ext,
                r#"{"harness":"claude","session_id":"ext","updated_at_unix_ms":1}"#,
            )
            .unwrap();
            let sym_path = store.dir(int_id).unwrap().join("native_session.json");
            std::os::unix::fs::symlink(&ext, &sym_path).unwrap();
            let err = store.clear_native_session(int_id).unwrap_err();
            assert!(
                matches!(err, RuntimeError::Integrity(_)),
                "expected Integrity error on symlinked native_session.json, got {err:?}"
            );
            assert!(
                ext.exists(),
                "external symlink target must remain untouched"
            );
        }

        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn record_native_subagent_event_rejects_symlinked_lineage_on_every_event() {
        let dir = temp_dir("agent-subagent-symlink-lineage");
        let store = AgentStore::new(&dir);

        let ext = dir.join("external_lineage.json");
        fs::write(&ext, r#"{"parent_conversation_id":"p","agent_id":"c"}"#).unwrap();

        let make_events = |child_id: &str| -> Vec<AgentEvent> {
            vec![
                AgentEvent {
                    sequence: 0,
                    timestamp_unix_ms: 1,
                    agent_id: child_id.to_string(),
                    run_id: None,
                    task_id: None,
                    kind: Kind::ToolStarted {
                        tool: "Read".into(),
                        summary: "src/lib.rs".into(),
                    },
                },
                AgentEvent {
                    sequence: 0,
                    timestamp_unix_ms: 2,
                    agent_id: child_id.to_string(),
                    run_id: None,
                    task_id: None,
                    kind: Kind::AssistantDelta {
                        text: "checking".into(),
                    },
                },
                AgentEvent {
                    sequence: 0,
                    timestamp_unix_ms: 3,
                    agent_id: child_id.to_string(),
                    run_id: None,
                    task_id: None,
                    kind: Kind::Completed {
                        status: "completed".into(),
                        output: "ok".into(),
                        duration_ms: 10,
                    },
                },
            ]
        };

        // Case A: Child lineage.json is a symlink pointing to an existing external file.
        let child_id = "parent-a__sub_child1";
        let child_dir = store.dir(child_id).unwrap();
        fs::create_dir_all(&child_dir).unwrap();
        std::os::unix::fs::symlink(&ext, child_dir.join("lineage.json")).unwrap();
        for ev in make_events(child_id) {
            let err = store
                .record_native_subagent_event("parent-a", ev)
                .unwrap_err();
            assert!(
                matches!(err, RuntimeError::Integrity(_)),
                "expected Integrity error on symlinked child lineage.json, got {err:?}"
            );
        }

        // Case B: Parent lineage.json is a symlink pointing to an existing external file.
        let parent_dir = store.dir("parent-b").unwrap();
        fs::create_dir_all(&parent_dir).unwrap();
        std::os::unix::fs::symlink(&ext, parent_dir.join("lineage.json")).unwrap();
        for ev in make_events("parent-b__sub_child2") {
            let err = store
                .record_native_subagent_event("parent-b", ev)
                .unwrap_err();
            assert!(
                matches!(err, RuntimeError::Integrity(_)),
                "expected Integrity error on symlinked parent lineage.json, got {err:?}"
            );
        }

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn read_native_session_file_rejects_whitespace_padded_session_id() {
        let dir = temp_dir("agent-native-session-ws");
        let store = AgentStore::new(&dir);
        let agent_dir = store.dir("agent-ws").unwrap();
        fs::create_dir_all(&agent_dir).unwrap();

        for bad_sid in ["  sess_1\r\n", "\tsess_1\n", "sess_1 ", " sess_1"] {
            assert!(
                store
                    .record_native_session("agent-ws", "claude", bad_sid)
                    .is_err(),
                "record_native_session must reject untrimmed session_id {bad_sid:?}"
            );
            let record = NativeSessionRecord {
                harness: "claude".into(),
                session_id: bad_sid.into(),
                updated_at_unix_ms: 1,
            };
            write_atomic_json(&agent_dir, "native_session.json", &record).unwrap();
            assert_eq!(
                read_native_session_file(&agent_dir, "agent-ws").unwrap(),
                None,
                "read_native_session_file must reject untrimmed session_id {bad_sid:?}"
            );
            assert_eq!(store.native_session("agent-ws").unwrap(), None);
        }

        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn monitor_drop_releases_worker_lock_under_concurrent_subprocess_spawns() {
        use std::process::{Command, Stdio};
        use std::sync::atomic::AtomicBool;

        let dir = temp_dir("agent-monitor-drop-fork-race");
        let store = AgentStore::new(&dir);
        let lin = SessionLineageRecord::delegated("main", None, "fork-race", None, None);
        let id = lin.agent_id.as_deref().unwrap();
        let agent_dir = store.dir(id).unwrap();

        let stop = AtomicBool::new(false);
        struct StopGuard<'a>(&'a AtomicBool);
        impl Drop for StopGuard<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        std::thread::scope(|scope| {
            let _stop_guard = StopGuard(&stop);
            for _ in 0..4 {
                let stop = &stop;
                let cwd = &dir;
                scope.spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let _ = Command::new("/bin/sh")
                            .args(["-c", ""])
                            .current_dir(cwd)
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                });
            }

            for iter in 0..100 {
                let mon = store
                    .monitor(&DispatchConfig::default(), &lin)
                    .unwrap_or_else(|err| panic!("re-claim failed on iter {iter}: {err}"));
                if iter == 0 {
                    mon.emit(started("claude"));
                }
                assert!(
                    worker_present(&agent_dir).unwrap(),
                    "worker.lock must appear held while monitor is alive (iter {iter})"
                );
                drop(mon);
                assert!(
                    !worker_present(&agent_dir).unwrap(),
                    "drop(monitor) must release worker.lock immediately (iter {iter})"
                );
                assert_eq!(
                    store.inspect(id).unwrap().status,
                    "interrupted",
                    "inspect must report interrupted immediately after drop(monitor) (iter {iter})"
                );
            }
        });

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn native_subagent_tracker_observe_opencode_recognizes_subagent_tool() {
        let mut tracker = NativeSubagentTracker::new("opencode", "parent-1", "test-model");
        let line = serde_json::json!({
            "type": "tool_use",
            "part": {
                "type": "tool",
                "callID": "call_sub_1",
                "tool": "subagent",
                "state": {
                    "status": "completed",
                    "input": {
                        "agent": "reviewer",
                        "description": "Audit opencode adapter"
                    },
                    "output": "PASS"
                }
            }
        });
        let events = tracker.observe_opencode(&line);
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev.kind, crate::tools::AgentEventKind::Spawned { .. })),
            "expected Spawned event for opencode subagent tool: {events:?}"
        );
        assert!(
            events.iter().any(|ev| matches!(
                &ev.kind,
                crate::tools::AgentEventKind::Completed { output, .. } if output == "PASS"
            )),
            "expected Completed event for opencode subagent tool: {events:?}"
        );
    }
}
