//! Structured conversation checkpoint compaction.
//!
//! Produces a high-signal, zero-tool structured checkpoint preserving:
//! - Goal (and optional operator focus)
//! - Key Decisions
//! - Modified Files & Symbols
//! - Open Errors / Blockers
//! - Verified Marks & Receipt Handles (preserved verbatim)
//! - Next Steps
//!
//! When a [`Provider`] is available, [`compact_with_provider`] runs a single
//! zero-tool completion and verifies that every supplied Mark and `sha256:`
//! receipt handle survives verbatim. If the provider fails or returns empty
//! output, it falls back cleanly to [`compact_deterministic`].

use crate::providers::{ContentBlock, Message, MessageRole, Provider, ProviderRequest};
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::Arc;

/// Percentage of a model's context window at which auto-compaction triggers.
pub const AUTO_COMPACT_THRESHOLD_PCT: u64 = 80;

/// Maximum output tokens requested for a structured compaction checkpoint.
pub const COMPACTION_MAX_OUTPUT_TOKENS: u64 = 2_048;

/// Maximum serialized transcript bytes fed into the compaction prompt so the
/// compaction call itself never overflows the context window.
pub const MAX_COMPACTION_TRANSCRIPT_BYTES: usize = 48 * 1024;

/// Trait alias matching the LLM provider contract used by compaction callers.
pub use crate::providers::Provider as LlmProvider;

/// Inputs to the structured compactor.
#[derive(Debug, Clone)]
pub struct CompactionInput<'a> {
    pub messages: &'a [Message],
    pub focus: Option<&'a str>,
    pub verified_marks: &'a [String],
    pub active_handles: &'a [String],
}

/// Alias matching the compaction request naming convention.
pub type CompactionRequest<'a> = CompactionInput<'a>;

impl<'a> CompactionInput<'a> {
    pub fn new(messages: &'a [Message]) -> Self {
        Self {
            messages,
            focus: None,
            verified_marks: &[],
            active_handles: &[],
        }
    }

    pub fn with_focus(mut self, focus: Option<&'a str>) -> Self {
        self.focus = focus.map(str::trim).filter(|s| !s.is_empty());
        self
    }

    pub fn with_verified_marks(mut self, verified_marks: &'a [String]) -> Self {
        self.verified_marks = verified_marks;
        self
    }

    pub fn with_active_handles(mut self, active_handles: &'a [String]) -> Self {
        self.active_handles = active_handles;
        self
    }
}

/// Output produced by [`compact_with_provider`] or [`compact_deterministic`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionOutput {
    pub summary: String,
    pub used_llm: bool,
    pub original_messages: usize,
    pub dropped_turns: usize,
    pub preserved_handles: Vec<String>,
    pub estimated_tokens_before: u64,
    pub estimated_tokens_after: u64,
}

/// Alias matching the compaction result naming convention.
pub type CompactionResult = CompactionOutput;

/// Best-effort context window size (in tokens) inferred from a model id.
pub fn infer_context_window(model: &str) -> Option<u64> {
    let lower = model.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("gemini") {
        return Some(1_000_000);
    }
    if lower.contains("claude") {
        return Some(200_000);
    }
    if lower.contains("gpt-5") || lower.contains("gpt-4.1") || lower.contains("o3") || lower.contains("o4") {
        return Some(200_000);
    }
    if lower.contains("gpt-4o") || lower.contains("gpt-4-turbo") || lower.contains("deepseek") {
        return Some(128_000);
    }
    if lower.contains("qwen") || lower.contains("llama-3") || lower.contains("mistral") {
        return Some(128_000);
    }
    None
}

/// Return `true` when `used_tokens` has reached or exceeded 80% of
/// `context_window` (and `context_window > 0`).
pub fn should_auto_compact(used_tokens: u64, context_window: u64) -> bool {
    if context_window == 0 {
        return false;
    }
    (used_tokens as u128).saturating_mul(100)
        >= (context_window as u128).saturating_mul(AUTO_COMPACT_THRESHOLD_PCT as u128)
}

/// Produce a structured checkpoint using `provider.complete(...)` with zero
/// tools. Falls back cleanly to [`compact_deterministic`] if the provider
/// returns an error or empty output.
pub fn compact_with_provider(
    provider: &dyn Provider,
    model: &str,
    input: &CompactionInput<'_>,
) -> CompactionOutput {
    let estimated_tokens_before = estimate_messages_tokens(input.messages);
    let handles = collect_all_handles(input);
    let user_prompt = build_compaction_user_prompt(input, &handles);

    let request = ProviderRequest {
        model: model.to_string(),
        system: COMPACTION_SYSTEM_PROMPT.to_string(),
        messages: Arc::new(vec![Message::user_text(user_prompt)]),
        tools: Arc::new(Vec::new()),
        max_tokens: COMPACTION_MAX_OUTPUT_TOKENS,
        temperature: Some(0.0),
        thinking_effort: None,
    };

    match provider.complete(&request) {
        Ok(response) => {
            let trimmed = response.text.trim();
            if trimmed.is_empty() {
                return compact_deterministic(input);
            }
            let summary = ensure_preserved_artifacts(trimmed, input.verified_marks, &handles);
            let estimated_tokens_after = estimate_tokens(summary.len());
            CompactionOutput {
                summary,
                used_llm: true,
                original_messages: input.messages.len(),
                dropped_turns: input.messages.len(),
                preserved_handles: handles,
                estimated_tokens_before,
                estimated_tokens_after,
            }
        }
        Err(_) => compact_deterministic(input),
    }
}

/// High-signal offline/dry-run structured checkpoint fallback.
///
/// Extracts user goals, recent assistant decisions, modified/inspected file
/// paths and tool actions, errors, verified Marks, and `sha256:` receipt
/// handles verbatim.
pub fn compact_deterministic(input: &CompactionInput<'_>) -> CompactionOutput {
    let estimated_tokens_before = estimate_messages_tokens(input.messages);
    let handles = collect_all_handles(input);

    let mut user_goals: Vec<String> = Vec::new();
    let mut decisions: Vec<String> = Vec::new();
    let mut modified_files: Vec<String> = Vec::new();
    let mut modified_seen: BTreeSet<String> = BTreeSet::new();
    let mut read_files: Vec<String> = Vec::new();
    let mut read_seen: BTreeSet<String> = BTreeSet::new();
    let mut commands: Vec<String> = Vec::new();
    let mut command_seen: BTreeSet<String> = BTreeSet::new();
    let mut errors: Vec<String> = Vec::new();

    for message in input.messages {
        match message.role {
            MessageRole::User => {
                let text = join_text_blocks(message);
                let cleaned = collapse_whitespace(&text);
                if !cleaned.is_empty() {
                    user_goals.push(cleaned);
                }
            }
            MessageRole::Assistant => {
                let text = join_text_blocks(message);
                let cleaned = strip_code_fences_compact(&text);
                if !cleaned.is_empty() {
                    decisions.push(cleaned);
                }
                for block in &message.content {
                    if let ContentBlock::ToolUse { name, input, .. } = block {
                        record_tool_action(
                            name,
                            input,
                            &mut modified_files,
                            &mut modified_seen,
                            &mut read_files,
                            &mut read_seen,
                            &mut commands,
                            &mut command_seen,
                        );
                    }
                }
            }
            MessageRole::Tool => {
                for block in &message.content {
                    if let ContentBlock::ToolResult {
                        content, is_error, ..
                    } = block
                    {
                        if *is_error {
                            let snippet = clamp_chars(&collapse_whitespace(content), 240);
                            if !snippet.is_empty() {
                                errors.push(snippet);
                            }
                        } else if let Some(err_line) = extract_error_line(content) {
                            errors.push(clamp_chars(&err_line, 240));
                        }
                    }
                }
            }
            MessageRole::System => {}
        }
    }

    let mut out = String::new();

    // 1. Goal
    out.push_str("## Goal\n");
    if let Some(focus) = input.focus.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(&format!("- Focus: {}\n", clamp_chars(focus, 400)));
    }
    if let Some(first) = user_goals.first() {
        out.push_str(&format!("- Primary request: {}\n", clamp_chars(first, 600)));
    }
    if user_goals.len() > 1 {
        if let Some(last) = user_goals.last() {
            if Some(last) != user_goals.first() {
                out.push_str(&format!("- Latest user direction: {}\n", clamp_chars(last, 400)));
            }
        }
    }
    if user_goals.is_empty() && input.focus.map(str::trim).is_none_or(str::is_empty) {
        out.push_str("- (no explicit user goal in compacted turns)\n");
    }

    // 2. Key Decisions
    out.push_str("\n## Key Decisions\n");
    if decisions.is_empty() {
        out.push_str("- None recorded.\n");
    } else {
        let start = decisions.len().saturating_sub(4);
        for item in &decisions[start..] {
            out.push_str(&format!("- {}\n", clamp_chars(item, 300)));
        }
    }

    // 3. Modified Files & Symbols
    out.push_str("\n## Modified Files & Symbols\n");
    if modified_files.is_empty() && read_files.is_empty() && commands.is_empty() {
        out.push_str("- None recorded.\n");
    } else {
        for path in modified_files.iter().take(24) {
            out.push_str(&format!("- Modified: `{path}`\n"));
        }
        for path in read_files.iter().take(16) {
            if !modified_seen.contains(path) {
                out.push_str(&format!("- Inspected: `{path}`\n"));
            }
        }
        let cmd_start = commands.len().saturating_sub(8);
        for cmd in &commands[cmd_start..] {
            out.push_str(&format!("- Command: `{}`\n", clamp_chars(cmd, 160)));
        }
    }

    // 4. Open Errors / Blockers
    out.push_str("\n## Open Errors / Blockers\n");
    if errors.is_empty() {
        out.push_str("- None.\n");
    } else {
        let start = errors.len().saturating_sub(5);
        for err in &errors[start..] {
            out.push_str(&format!("- {err}\n"));
        }
    }

    // 5. Verified Marks & Receipt Handles
    out.push_str("\n## Verified Marks & Receipt Handles\n");
    if input.verified_marks.is_empty() && handles.is_empty() {
        out.push_str("- None.\n");
    } else {
        for mark in input.verified_marks {
            let trimmed = mark.trim();
            if !trimmed.is_empty() {
                out.push_str(&format!("- Mark: {trimmed}\n"));
            }
        }
        for handle in &handles {
            out.push_str(&format!("- Handle: {handle}\n"));
        }
    }

    // 6. Next Steps
    out.push_str("\n## Next Steps\n");
    if let Some(focus) = input.focus.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(&format!("- Prioritize focus: {}\n", clamp_chars(focus, 300)));
    }
    if !errors.is_empty() {
        out.push_str("- Resolve the open errors/blockers listed above before continuing.\n");
    } else {
        out.push_str("- Continue executing the active goal using the checkpoint state above.\n");
    }

    let summary = out.trim_end().to_string();
    let estimated_tokens_after = estimate_tokens(summary.len());
    CompactionOutput {
        summary,
        used_llm: false,
        original_messages: input.messages.len(),
        dropped_turns: input.messages.len(),
        preserved_handles: handles,
        estimated_tokens_before,
        estimated_tokens_after,
    }
}

const COMPACTION_SYSTEM_PROMPT: &str = "\
You are compacting a coding-agent conversation into a dense, lossless working checkpoint.
Output ONLY concise Markdown with these exact six headings in order:
## Goal
## Key Decisions
## Modified Files & Symbols
## Open Errors / Blockers
## Verified Marks & Receipt Handles
## Next Steps

Rules:
- Preserve every provided Verified Mark and every `sha256:` receipt handle VERBATIM (do not shorten, rewrite, or omit them).
- Preserve exact file paths, symbol names, commands, and error messages that matter for continuing work.
- Omit verbose tool logs, repeated file dumps, and conversational filler.
- Do not invent facts, paths, or hashes not present in the transcript.
- When a Focus instruction is given, prioritize preserving every detail relevant to that focus.";

fn build_compaction_user_prompt(input: &CompactionInput<'_>, handles: &[String]) -> String {
    let mut out = String::new();
    if let Some(focus) = input.focus.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str("FOCUS / PRIORITY INSTRUCTION:\n");
        out.push_str(focus);
        out.push_str("\n\n");
    }
    if !input.verified_marks.is_empty() {
        out.push_str("VERIFIED MARKS (must preserve verbatim):\n");
        for mark in input.verified_marks {
            let trimmed = mark.trim();
            if !trimmed.is_empty() {
                out.push_str("- ");
                out.push_str(trimmed);
                out.push('\n');
            }
        }
        out.push('\n');
    }
    if !handles.is_empty() {
        out.push_str("ACTIVE RECEIPT HANDLES (must preserve verbatim):\n");
        for handle in handles {
            out.push_str("- ");
            out.push_str(handle);
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str("CONVERSATION TRANSCRIPT:\n");
    out.push_str(&render_bounded_transcript(
        input.messages,
        MAX_COMPACTION_TRANSCRIPT_BYTES,
    ));
    out
}

fn render_bounded_transcript(messages: &[Message], max_bytes: usize) -> String {
    let mut entries: Vec<String> = Vec::with_capacity(messages.len());
    for (idx, msg) in messages.iter().enumerate() {
        let role = match msg.role {
            MessageRole::System => "system",
            MessageRole::User => "user",
            MessageRole::Assistant => "assistant",
            MessageRole::Tool => "tool",
        };
        let mut body = String::new();
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } => {
                    let t = text.trim();
                    if !t.is_empty() {
                        if !body.is_empty() {
                            body.push('\n');
                        }
                        body.push_str(&clamp_utf8_bytes(t, 4_000));
                    }
                }
                ContentBlock::ToolUse { name, input, .. } => {
                    if !body.is_empty() {
                        body.push('\n');
                    }
                    let args = clamp_utf8_bytes(&input.to_string(), 600);
                    body.push_str(&format!("[tool_use {name}({args})]"));
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    if !body.is_empty() {
                        body.push('\n');
                    }
                    let tag = if *is_error { "tool_error" } else { "tool_result" };
                    let snippet = clamp_utf8_bytes(content.trim(), 1_200);
                    body.push_str(&format!("[{tag} {tool_use_id}]: {snippet}"));
                }
            }
        }
        for img in &msg.images {
            if let Some(handle) = &img.handle {
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(&format!("[image {} {handle}]", img.media_type));
            }
        }
        if !body.is_empty() {
            entries.push(format!("[#{idx} {role}]\n{body}"));
        }
    }

    let joined = entries.join("\n\n");
    if joined.len() <= max_bytes {
        return joined;
    }

    // Preserve head (initial goal) and tail (most recent state/errors).
    let head_budget = max_bytes / 3;
    let tail_budget = max_bytes.saturating_sub(head_budget + 80);
    let head = clamp_utf8_bytes(&joined, head_budget);
    let tail = tail_utf8_bytes(&joined, tail_budget);
    format!("{head}\n\n[... middle of transcript omitted for compaction budget ...]\n\n{tail}")
}

fn ensure_preserved_artifacts(
    summary: &str,
    verified_marks: &[String],
    handles: &[String],
) -> String {
    let missing_marks: Vec<&str> = verified_marks
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty() && !summary.contains(*m))
        .collect();
    let missing_handles: Vec<&str> = handles
        .iter()
        .map(String::as_str)
        .filter(|h| !h.is_empty() && !summary.contains(*h))
        .collect();

    if missing_marks.is_empty() && missing_handles.is_empty() {
        return summary.to_string();
    }

    let mut out = summary.to_string();
    out.push_str("\n\n## Preserved Marks & Receipt Handles\n");
    for mark in missing_marks {
        out.push_str("- Mark: ");
        out.push_str(mark);
        out.push('\n');
    }
    for handle in missing_handles {
        out.push_str("- Handle: ");
        out.push_str(handle);
        out.push('\n');
    }
    out.trim_end().to_string()
}

fn collect_all_handles(input: &CompactionInput<'_>) -> Vec<String> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out: Vec<String> = Vec::new();
    let mut push = |handle: String| {
        if seen.insert(handle.clone()) {
            out.push(handle);
        }
    };

    for handle in input.active_handles {
        let trimmed = handle.trim();
        if !trimmed.is_empty() {
            push(trimmed.to_string());
        }
    }

    for msg in input.messages {
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } => {
                    for h in extract_sha256_handles(text) {
                        push(h);
                    }
                }
                ContentBlock::ToolResult { content, .. } => {
                    for h in extract_sha256_handles(content) {
                        push(h);
                    }
                }
                ContentBlock::ToolUse { input, .. } => {
                    for h in extract_sha256_handles(&input.to_string()) {
                        push(h);
                    }
                }
            }
        }
        for img in &msg.images {
            if let Some(handle) = &img.handle {
                let trimmed = handle.trim();
                if !trimmed.is_empty() {
                    push(trimmed.to_string());
                }
            }
        }
    }
    out
}

fn extract_sha256_handles(text: &str) -> Vec<String> {
    let mut handles = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find("sha256:") {
        let after = &rest[pos + "sha256:".len()..];
        let hex_len = after
            .bytes()
            .take_while(|b| b.is_ascii_hexdigit())
            .count();
        if hex_len >= 8 {
            handles.push(format!("sha256:{}", &after[..hex_len]));
            rest = &after[hex_len..];
        } else {
            rest = after;
        }
    }
    handles
}

#[allow(clippy::too_many_arguments)]
fn record_tool_action(
    name: &str,
    input: &Value,
    modified_files: &mut Vec<String>,
    modified_seen: &mut BTreeSet<String>,
    read_files: &mut Vec<String>,
    read_seen: &mut BTreeSet<String>,
    commands: &mut Vec<String>,
    command_seen: &mut BTreeSet<String>,
) {
    let lower = name.to_ascii_lowercase();
    let is_write = matches!(
        lower.as_str(),
        "write"
            | "edit"
            | "patch"
            | "apply_patch"
            | "write_file"
            | "edit_file"
            | "create_file"
            | "delete_file"
            | "multi_edit"
    ) || lower.contains("write")
        || lower.contains("edit")
        || lower.contains("patch");

    let is_read = matches!(
        lower.as_str(),
        "read" | "read_file" | "view" | "grep" | "glob" | "find"
    );

    let is_shell = matches!(
        lower.as_str(),
        "bash" | "shell" | "exec" | "run_command" | "terminal"
    );

    if is_shell {
        if let Some(cmd) = input
            .get("command")
            .or_else(|| input.get("cmd"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let collapsed = collapse_whitespace(cmd);
            if command_seen.insert(collapsed.clone()) {
                commands.push(collapsed);
            }
        }
        return;
    }

    let mut paths = Vec::new();
    for key in ["path", "file_path", "target_file", "file"] {
        if let Some(p) = input
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            paths.push(p.to_string());
        }
    }
    if let Some(arr) = input.get("paths").and_then(Value::as_array) {
        for item in arr {
            if let Some(p) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                paths.push(p.to_string());
            }
        }
    }

    for path in paths {
        if is_write {
            if modified_seen.insert(path.clone()) {
                modified_files.push(path);
            }
        } else if is_read && read_seen.insert(path.clone()) {
            read_files.push(path);
        }
    }
}

fn extract_error_line(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("error:")
            || lower.starts_with("error[")
            || lower.contains("thread '") && lower.contains("panicked at")
            || lower.starts_with("test result: failed")
        {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn estimate_tokens(bytes: usize) -> u64 {
    (bytes as u64).div_ceil(4)
}

fn estimate_messages_tokens(messages: &[Message]) -> u64 {
    let mut bytes = 0usize;
    for msg in messages {
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } => bytes = bytes.saturating_add(text.len()),
                ContentBlock::ToolUse { id, name, input } => {
                    bytes = bytes
                        .saturating_add(id.len())
                        .saturating_add(name.len())
                        .saturating_add(input.to_string().len());
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } => {
                    bytes = bytes
                        .saturating_add(tool_use_id.len())
                        .saturating_add(content.len());
                }
            }
        }
        for img in &msg.images {
            let img_bytes = img
                .handle
                .as_deref()
                .map_or(img.base64_data.len().min(4096), str::len);
            bytes = bytes.saturating_add(img_bytes);
        }
    }
    estimate_tokens(bytes)
}

fn join_text_blocks(msg: &Message) -> String {
    msg.content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn strip_code_fences_compact(text: &str) -> String {
    let mut out = Vec::new();
    let mut in_fence = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence && !trimmed.is_empty() {
            out.push(trimmed);
        }
    }
    collapse_whitespace(&out.join(" "))
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clamp_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn clamp_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

fn tail_utf8_bytes(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut start = text.len().saturating_sub(max_bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{Result, RuntimeError};
    use crate::providers::ProviderResponse;
    use crate::tools::ToolCall;
    use serde_json::json;
    use std::sync::Mutex;

    struct MockProvider {
        response: std::result::Result<String, String>,
        seen_requests: Mutex<Vec<ProviderRequest>>,
    }

    impl MockProvider {
        fn ok(text: impl Into<String>) -> Self {
            Self {
                response: Ok(text.into()),
                seen_requests: Mutex::new(Vec::new()),
            }
        }

        fn err(msg: impl Into<String>) -> Self {
            Self {
                response: Err(msg.into()),
                seen_requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl Provider for MockProvider {
        fn name(&self) -> &str {
            "mock-compactor"
        }

        fn complete(&self, request: &ProviderRequest) -> Result<ProviderResponse> {
            self.seen_requests.lock().unwrap().push(request.clone());
            match &self.response {
                Ok(text) => Ok(ProviderResponse::final_text(text.clone(), 120, 60)),
                Err(msg) => Err(RuntimeError::Provider(msg.clone())),
            }
        }
    }

    fn sample_messages() -> Vec<Message> {
        vec![
            Message::user_text("Refactor the MCP loader to use lazy tool discovery and keep read-only enforcement."),
            Message::assistant_turn(
                "I will inspect mcp.rs and add lazy inventory and search helpers.",
                &[
                    ToolCall {
                        id: "c1".into(),
                        name: "read".into(),
                        input: json!({"path": "morpheus-runtime/src/mcp.rs"}),
                    },
                    ToolCall {
                        id: "c2".into(),
                        name: "edit".into(),
                        input: json!({"path": "morpheus-runtime/src/mcp.rs"}),
                    },
                    ToolCall {
                        id: "c3".into(),
                        name: "bash".into(),
                        input: json!({"command": "cargo test -p morpheus-runtime"}),
                    },
                ],
            ),
            Message::tool_results(&[
                (
                    "c1".into(),
                    "Stored receipt sha256:deadbeefcafebabe1234567890abcdef".into(),
                    false,
                ),
                ("c2".into(), "Updated morpheus-runtime/src/mcp.rs".into(), false),
                (
                    "c3".into(),
                    "error[E0308]: mismatched types in mcp.rs:42".into(),
                    true,
                ),
            ]),
        ]
    }

    #[test]
    fn auto_compact_threshold_triggers_at_eighty_percent() {
        assert!(!should_auto_compact(0, 0));
        assert!(!should_auto_compact(100_000, 0));
        assert!(!should_auto_compact(0, 100_000));
        assert!(!should_auto_compact(79_999, 100_000));
        assert!(should_auto_compact(80_000, 100_000));
        assert!(should_auto_compact(95_000, 100_000));
        assert!(should_auto_compact(120_000, 100_000));
        assert!(!should_auto_compact(3, 5));
        assert!(should_auto_compact(4, 5));
        assert!(should_auto_compact(u64::MAX, u64::MAX));
    }

    #[test]
    fn compact_with_provider_sends_zero_tools_and_preserves_marks_and_handles() {
        let provider = MockProvider::ok(
            "## Goal\nImplement lazy MCP.\n\n## Key Decisions\n- Lazy above 12 tools.\n\n## Modified Files & Symbols\n- morpheus-runtime/src/mcp.rs\n\n## Open Errors / Blockers\n- E0308 in mcp.rs:42\n\n## Verified Marks & Receipt Handles\n- sha256:deadbeefcafebabe1234567890abcdef\n\n## Next Steps\n- Fix type mismatch.",
        );
        let messages = sample_messages();
        let marks = vec!["mark:tests-green@sha256:1111222233334444".to_string()];
        let handles = vec!["sha256:aaaabbbbccccdddd1111222233334444".to_string()];
        let input = CompactionInput {
            messages: &messages,
            focus: Some("preserve read-only MCP enforcement"),
            verified_marks: &marks,
            active_handles: &handles,
        };

        let out = compact_with_provider(&provider, "test-model", &input);
        assert!(out.used_llm);
        assert_eq!(out.original_messages, messages.len());
        assert_eq!(out.dropped_turns, messages.len());
        assert!(out
            .preserved_handles
            .iter()
            .any(|h| h == "sha256:aaaabbbbccccdddd1111222233334444"));
        assert!(out
            .preserved_handles
            .iter()
            .any(|h| h == "sha256:deadbeefcafebabe1234567890abcdef"));
        assert!(out.estimated_tokens_before > 0);
        assert!(out.estimated_tokens_after > 0);

        // Verify zero tools and focus/marks/handles passed to provider.
        let reqs = provider.seen_requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].tools.is_empty(), "compaction must send zero tools");
        assert_eq!(reqs[0].model, "test-model");
        let sent_user = join_text_blocks(&reqs[0].messages[0]);
        assert!(sent_user.contains("preserve read-only MCP enforcement"));
        assert!(sent_user.contains("mark:tests-green@sha256:1111222233334444"));
        assert!(sent_user.contains("sha256:aaaabbbbccccdddd1111222233334444"));
        assert!(sent_user.contains("sha256:deadbeefcafebabe1234567890abcdef"));

        // Even though mock LLM omitted the mark and active handle, post-check preserves them verbatim.
        assert!(out.summary.contains("mark:tests-green@sha256:1111222233334444"));
        assert!(out.summary.contains("sha256:aaaabbbbccccdddd1111222233334444"));
        assert!(out.summary.contains("sha256:deadbeefcafebabe1234567890abcdef"));
    }

    #[test]
    fn compact_with_provider_falls_back_on_error_or_empty_response() {
        let messages = sample_messages();
        let marks = vec!["mark:cargo-clippy-clean".to_string()];
        let handles = vec!["sha256:abcdef0123456789".to_string()];
        let input = CompactionInput {
            messages: &messages,
            focus: Some("finish lazy mcp"),
            verified_marks: &marks,
            active_handles: &handles,
        };

        let err_provider = MockProvider::err("network timeout");
        let out_err = compact_with_provider(&err_provider, "test-model", &input);
        assert!(!out_err.used_llm);
        assert!(out_err.summary.contains("## Goal"));
        assert!(out_err.summary.contains("mark:cargo-clippy-clean"));
        assert!(out_err.summary.contains("sha256:abcdef0123456789"));

        let empty_provider = MockProvider::ok("   \n  ");
        let out_empty = compact_with_provider(&empty_provider, "test-model", &input);
        assert!(!out_empty.used_llm);
        assert!(out_empty.summary.contains("## Verified Marks & Receipt Handles"));
    }

    #[test]
    fn compact_deterministic_extracts_goals_files_errors_marks_and_handles() {
        let messages = sample_messages();
        let marks = vec!["mark:edelweiss-verified".to_string()];
        let handles = vec!["sha256:feedface12345678".to_string()];
        let input = CompactionInput {
            messages: &messages,
            focus: Some("focus on readOnlyHint"),
            verified_marks: &marks,
            active_handles: &handles,
        };

        let out = compact_deterministic(&input);
        assert!(!out.used_llm);
        assert_eq!(out.original_messages, 3);
        assert!(out.summary.contains("## Goal"));
        assert!(out.summary.contains("focus on readOnlyHint"));
        assert!(out.summary.contains("Refactor the MCP loader"));
        assert!(out.summary.contains("Modified: `morpheus-runtime/src/mcp.rs`"));
        assert!(out.summary.contains("cargo test -p morpheus-runtime"));
        assert!(out.summary.contains("error[E0308]"));
        assert!(out.summary.contains("mark:edelweiss-verified"));
        assert!(out.summary.contains("sha256:feedface12345678"));
        assert!(out.summary.contains("sha256:deadbeefcafebabe1234567890abcdef"));
    }
}
