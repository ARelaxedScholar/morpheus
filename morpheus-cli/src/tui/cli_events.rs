//! Live tool/thought event extraction from native CLI JSONL streams.

use super::WorkerMsg;
use serde_json::Value;

#[cfg(test)]
pub(super) fn extract_cli_live_events(line: &str) -> Vec<WorkerMsg> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return Vec::new();
    };
    extract_cli_live_events_val(&val)
}

pub(super) fn extract_cli_live_events_val(val: &Value) -> Vec<WorkerMsg> {
    let mut out = Vec::new();

    // OpenCode wraps tool and reasoning parts in `{"type": ..., "part": {...}}`.
    // Handle the `part` envelope FIRST and return so `{"type":"tool_use","part":{...}}`
    // never falls through to the top-level `"tool_use"` arm and spawns nameless
    // `"tool"` zombie pills.
    if let Some(part) = val.get("part") {
        match part.get("type").and_then(Value::as_str) {
            Some("reasoning" | "thinking") => {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    if !t.is_empty() {
                        out.push(WorkerMsg::ThoughtChunk(t.to_string()));
                    }
                }
            }
            Some("tool") => {
                let tool = part
                    .get("tool")
                    .or_else(|| part.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let call_id = non_empty_str(
                    part.get("callID")
                        .or_else(|| part.get("call_id"))
                        .or_else(|| part.get("id")),
                );
                let state = part.get("state");
                let status = state
                    .and_then(|s| s.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let summary = opencode_tool_summary(part, &tool);
                let duration_ms = state.and_then(|s| s.get("time")).and_then(|time| {
                    let start = time.get("start").and_then(Value::as_u64)?;
                    let end = time.get("end").and_then(Value::as_u64)?;
                    end.checked_sub(start)
                });
                if status == "completed" || status == "error" {
                    out.push(WorkerMsg::ToolStart {
                        call_id: call_id.clone(),
                        tool: tool.clone(),
                        summary,
                    });
                    out.push(WorkerMsg::ToolEnd {
                        call_id,
                        tool,
                        is_error: status == "error",
                        duration_ms,
                    });
                } else {
                    out.push(WorkerMsg::ToolStart {
                        call_id,
                        tool,
                        summary,
                    });
                }
            }
            _ => {}
        }
        return out;
    }

    let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "thinking" | "reasoning" => {
            if let Some(t) = val
                .get("text")
                .or_else(|| val.get("delta"))
                .and_then(Value::as_str)
            {
                if !t.is_empty() {
                    out.push(WorkerMsg::ThoughtChunk(t.to_string()));
                }
            }
        }
        "tool_use" | "tool_call" | "tool_execution_start" => {
            let tool = val
                .get("toolName")
                .or_else(|| val.get("name"))
                .or_else(|| val.get("tool"))
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let call_id = non_empty_str(
                val.get("toolCallId")
                    .or_else(|| val.get("callID"))
                    .or_else(|| val.get("call_id"))
                    .or_else(|| val.get("id")),
            );
            let title = val
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(&tool))
                .map(str::to_string);
            let summary = title
                .or_else(|| {
                    val.get("input")
                        .or_else(|| val.get("args"))
                        .or_else(|| val.get("arguments"))
                        .and_then(|input| summarize_tool_input(input, &tool))
                })
                .unwrap_or_default();
            out.push(WorkerMsg::ToolStart {
                call_id,
                tool,
                summary,
            });
        }
        "tool_execution_update" => {
            let tool = val
                .get("toolName")
                .or_else(|| val.get("name"))
                .or_else(|| val.get("tool"))
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let call_id = non_empty_str(
                val.get("toolCallId")
                    .or_else(|| val.get("callID"))
                    .or_else(|| val.get("call_id"))
                    .or_else(|| val.get("id")),
            );
            let title = val
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(&tool))
                .map(str::to_string);
            let summary = title
                .or_else(|| {
                    val.get("input")
                        .or_else(|| val.get("args"))
                        .or_else(|| val.get("arguments"))
                        .and_then(|input| summarize_tool_input(input, &tool))
                })
                .unwrap_or_default();
            if !summary.is_empty() {
                out.push(WorkerMsg::ToolUpdate {
                    call_id,
                    tool,
                    summary,
                });
            }
        }
        "tool_execution_end" | "tool_result" => {
            let tool = val
                .get("toolName")
                .or_else(|| val.get("name"))
                .or_else(|| val.get("tool"))
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let call_id = non_empty_str(
                val.get("toolCallId")
                    .or_else(|| val.get("callID"))
                    .or_else(|| val.get("call_id"))
                    .or_else(|| val.get("id")),
            );
            let is_error = val
                .get("isError")
                .or_else(|| val.get("is_error"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            out.push(WorkerMsg::ToolEnd {
                call_id,
                tool,
                is_error,
                duration_ms: None,
            });
        }
        "item.started" => {
            if let Some(item) = val.get("item") {
                let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
                if itype == "command_execution" {
                    let call_id = non_empty_str(item.get("id"));
                    let cmd = item
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    out.push(WorkerMsg::ToolStart {
                        call_id,
                        tool: "bash".into(),
                        summary: cmd,
                    });
                } else if itype == "reasoning" {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        if !t.is_empty() {
                            out.push(WorkerMsg::ThoughtChunk(t.to_string()));
                        }
                    }
                }
            }
        }
        "item.completed" => {
            if let Some(item) = val.get("item") {
                let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
                if itype == "command_execution" {
                    let call_id = non_empty_str(item.get("id"));
                    let exit = item.get("exit_code").and_then(Value::as_i64).unwrap_or(0);
                    out.push(WorkerMsg::ToolEnd {
                        call_id,
                        tool: "bash".into(),
                        is_error: exit != 0,
                        duration_ms: None,
                    });
                }
            }
        }
        "stream_event" => {
            if let Some(ev) = val.get("event") {
                match ev.get("type").and_then(Value::as_str) {
                    Some("content_block_delta") => {
                        if let Some(delta) = ev.get("delta") {
                            if delta.get("type").and_then(Value::as_str) == Some("thinking_delta") {
                                if let Some(t) = delta.get("thinking").and_then(Value::as_str) {
                                    if !t.is_empty() {
                                        out.push(WorkerMsg::ThoughtChunk(t.to_string()));
                                    }
                                }
                            }
                        }
                    }
                    Some("content_block_start") => {
                        if let Some(cb) = ev.get("content_block") {
                            if cb.get("type").and_then(Value::as_str) == Some("tool_use") {
                                let call_id = non_empty_str(cb.get("id"));
                                let tool = cb
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("tool")
                                    .to_string();
                                out.push(WorkerMsg::ToolStart {
                                    call_id,
                                    tool,
                                    summary: String::new(),
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        "message_update" => {
            if let Some(ev) = val.get("assistantMessageEvent") {
                if ev.get("type").and_then(Value::as_str) == Some("thinking_delta") {
                    if let Some(t) = ev.get("delta").and_then(Value::as_str) {
                        if !t.is_empty() {
                            out.push(WorkerMsg::ThoughtChunk(t.to_string()));
                        }
                    }
                }
            }
        }
        _ => {}
    }

    out
}

fn non_empty_str(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn opencode_tool_summary(part: &Value, tool: &str) -> String {
    let state = part.get("state");
    if let Some(title) = state
        .and_then(|s| s.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
    {
        if !title.is_empty() && !title.eq_ignore_ascii_case(tool) {
            return clamp_single_line(title, 72).unwrap_or_default();
        }
    }
    let input = state
        .and_then(|s| s.get("input"))
        .or_else(|| part.get("input"))
        .or_else(|| part.get("args"));
    if let Some(inp) = input {
        if let Some(summary) = summarize_tool_input(inp, tool) {
            return summary;
        }
    }
    String::new()
}

fn summarize_tool_input(input: &Value, tool: &str) -> Option<String> {
    let owned;
    let obj = match input {
        Value::Object(_) => input,
        Value::String(raw) => {
            owned = serde_json::from_str::<Value>(raw).ok()?;
            if !owned.is_object() {
                return clamp_single_line(raw, 72);
            }
            &owned
        }
        _ => return None,
    };

    let is_shell = matches!(
        tool.to_ascii_lowercase().as_str(),
        "bash"
            | "shell"
            | "sh"
            | "zsh"
            | "execute"
            | "exec"
            | "terminal"
            | "run_command"
            | "command"
    );

    if is_shell {
        for key in ["command", "CommandLine", "cmd"] {
            if let Some(raw) = obj.get(key).and_then(Value::as_str) {
                if let Some(clamped) = clamp_single_line(raw, 72) {
                    return Some(clamped);
                }
            }
        }
    }

    for key in [
        "filePath",
        "file_path",
        "Path",
        "path",
        "file",
        "TargetFile",
    ] {
        if let Some(raw_path) = obj.get(key).and_then(Value::as_str) {
            let cleaned = raw_path.trim().trim_matches('"');
            if !cleaned.is_empty() {
                return Some(compact_path(cleaned));
            }
        }
    }

    if let Some(patch) = obj.get("patchText").and_then(Value::as_str) {
        if let Some(target) = extract_patch_target_file(patch) {
            return Some(target);
        }
    }

    for key in [
        "command",
        "CommandLine",
        "cmd",
        "pattern",
        "query",
        "url",
        "code",
        "description",
        "prompt",
    ] {
        if let Some(raw) = obj.get(key).and_then(Value::as_str) {
            if let Some(clamped) = clamp_single_line(raw, 72) {
                return Some(clamped);
            }
        }
    }

    None
}

fn extract_patch_target_file(patch: &str) -> Option<String> {
    for line in patch.lines() {
        let trimmed = line.trim();
        for prefix in [
            "*** Update File:",
            "*** Add File:",
            "*** Delete File:",
            "+++ b/",
            "--- a/",
        ] {
            if let Some(rest) = trimmed.strip_prefix(prefix) {
                let path = rest.trim().trim_matches('"');
                if !path.is_empty() && path != "/dev/null" {
                    return Some(compact_path(path));
                }
            }
        }
    }
    None
}

fn compact_path(path: &str) -> String {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() > 2 {
        format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    } else {
        path.to_string()
    }
}

fn clamp_single_line(raw: &str, max_chars: usize) -> Option<String> {
    let line = raw.lines().find(|l| !l.trim().is_empty())?.trim();
    if line.is_empty() {
        return None;
    }
    let mut clamped: String = line.chars().take(max_chars).collect();
    if line.chars().count() > max_chars {
        clamped.push_str("...");
    }
    Some(clamped)
}
