//! Opt-in async shadow `/advisor` watcher.
//!
//! Strictly opt-in: when disabled, zero threads are spawned and zero provider
//! calls are made. When enabled for a built-in turn, [`AdvisorWatcher`]
//! observes completed tool batches and asynchronously asks a shadow advisor
//! model (read-only, zero tools) whether the loop is on track, has a concern,
//! or hit a blocker. Only `CONCERN:` and `BLOCKER:` verdicts are injected into
//! the turn's [`SteerMailbox`]; `OK` / `ON_TRACK` and any unrecognized output
//! fail silent.

use crate::builtin_loop::SteerMailbox;
use crate::diagnostics::{self, DiagnosticEventKind};
use crate::providers::{Message, Provider, ProviderRequest};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Maximum characters preserved in a single sanitized advisor message.
pub const MAX_ADVISOR_MESSAGE_CHARS: usize = 240;

/// Maximum number of recent tool-batch summary lines retained in memory.
const MAX_RETAINED_SUMMARIES: usize = 64;

/// Maximum tokens requested from the shadow advisor model.
const ADVISOR_MAX_OUTPUT_TOKENS: u64 = 160;

/// Configuration for [`AdvisorWatcher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvisorConfig {
    /// Minimum number of observed tool batches before the first advisor check
    /// runs.
    pub min_tool_steps: usize,
    /// Hard cap on how many steering nudges the advisor may emit per turn.
    pub max_nudges_per_turn: usize,
    /// Hard byte budget on the goal + recent tool summaries sent to the
    /// advisor model.
    pub max_context_bytes: usize,
}

impl Default for AdvisorConfig {
    fn default() -> Self {
        Self {
            min_tool_steps: 2,
            max_nudges_per_turn: 2,
            max_context_bytes: 8_192,
        }
    }
}

/// Structured verdict parsed from the shadow advisor model's reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdvisorVerdict {
    /// Agent is on track (silent, no steer injected).
    OnTrack,
    /// Non-fatal course correction injected as `[advisor: concern] ...`.
    Concern(String),
    /// Severe issue injected as `[advisor: blocker] ...`.
    Blocker(String),
}

/// Strip ANSI CSI/OSC/DCS/C1 escape sequences, C0/C1 control characters,
/// Unicode BOM/zero-width format controls, and bidirectional override/isolate
/// characters, collapsing whitespace to a single line and capping at `max_chars`.
pub fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    let stripped = strip_ansi_sequences(raw);
    let mut cleaned = String::with_capacity(stripped.len().min(max_chars.saturating_mul(4)));
    let mut prev_space = true;
    let mut char_count = 0usize;
    for ch in stripped.chars() {
        if is_invisible_format_control(ch) {
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space && char_count < max_chars {
                cleaned.push(' ');
                char_count += 1;
                prev_space = true;
            }
            continue;
        }
        if char_count >= max_chars {
            break;
        }
        cleaned.push(ch);
        char_count += 1;
        prev_space = false;
    }
    while cleaned.ends_with(' ') {
        cleaned.pop();
    }
    cleaned
}

pub(crate) fn is_invisible_format_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{FEFF}'
            | '\u{200B}'..='\u{200D}'
            | '\u{2060}'
            | '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

fn consume_csi_body(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    for ch in chars.by_ref() {
        if ch.is_ascii() && ('@'..='~').contains(&ch) {
            break;
        }
    }
}

fn consume_osc_body(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(ch) = chars.next() {
        if ch == '\x07' || ch == '\u{009C}' {
            break;
        }
        if ch == '\x1B' && chars.peek() == Some(&'\\') {
            let _ = chars.next();
            break;
        }
    }
}

fn consume_st_terminated_body(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(ch) = chars.next() {
        if ch == '\u{009C}' {
            break;
        }
        if ch == '\x1B' && chars.peek() == Some(&'\\') {
            let _ = chars.next();
            break;
        }
    }
}

pub(crate) fn strip_ansi_sequences(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\x1B' => match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    consume_csi_body(&mut chars);
                }
                Some(']') => {
                    let _ = chars.next();
                    consume_osc_body(&mut chars);
                }
                Some('P' | 'X' | '^' | '_') => {
                    let _ = chars.next();
                    consume_st_terminated_body(&mut chars);
                }
                Some(next) if next.is_ascii() && (' '..='/').contains(&next) => {
                    // nF escape sequence (e.g. `\x1b(B`): intermediate bytes 0x20..=0x2F
                    // followed by final byte 0x30..=0x7E.
                    let _ = chars.next();
                    while let Some(&c) = chars.peek() {
                        if c.is_ascii() && (' '..='/').contains(&c) {
                            let _ = chars.next();
                        } else if c.is_ascii() && ('0'..='~').contains(&c) {
                            let _ = chars.next();
                            break;
                        } else {
                            break;
                        }
                    }
                }
                Some(next) if next.is_ascii() && ('@'..='~').contains(&next) => {
                    let _ = chars.next();
                }
                _ => {
                    // Preserve non-ASCII UTF-8 characters (e.g. `\x1b\u{00e9}`) and
                    // trailing ESC without panicking.
                }
            },
            '\u{009B}' => consume_csi_body(&mut chars),
            '\u{009D}' => consume_osc_body(&mut chars),
            '\u{0090}' | '\u{0098}' | '\u{009E}' | '\u{009F}' => {
                consume_st_terminated_body(&mut chars);
            }
            other => out.push(other),
        }
    }
    out
}

fn unwrap_markdown_fence(raw: &str) -> String {
    let stripped = strip_ansi_sequences(raw);
    let cleaned: String = stripped
        .chars()
        .filter(|&ch| !is_invisible_format_control(ch))
        .collect();
    let trimmed = cleaned.trim();
    for fence in ["```", "~~~"] {
        if let Some(after_open) = trimmed.strip_prefix(fence) {
            let body = if let Some((_, rest)) = after_open.split_once('\n') {
                rest
            } else {
                after_open
                    .trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            };
            let body = body.trim();
            let body = body.strip_suffix(fence).unwrap_or(body).trim();
            return body.to_string();
        }
    }
    trimmed.to_string()
}

fn strip_verdict_label<'a>(input: &'a str, label: &str) -> Option<&'a str> {
    let s = input.trim_start_matches(['*', '_', '`']).trim_start();
    let after_label = strip_prefix_ignore_ascii_case(s, label)?;
    let after_label = after_label.trim_start_matches(['*', '_', '`']).trim_start();
    let after_colon = after_label.strip_prefix(':')?;
    let body = after_colon.trim_start_matches(['*', '_', '`']).trim();
    Some(body)
}

fn is_noop_verdict_body(msg: &str) -> bool {
    let normalized = msg
        .trim()
        .trim_end_matches(['.', '!', '?', ';', ':', ',', '`', '*'])
        .trim()
        .to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "" | "none"
            | "n/a"
            | "nothing"
            | "no issues"
            | "no concerns"
            | "no blockers"
            | "all clear"
            | "ok"
            | "on track"
            | "on_track"
            | "-"
    )
}

fn scrub_egress_line(raw: &str, max_chars: usize) -> String {
    let pre = sanitize_single_line(raw, max_chars.saturating_mul(2).max(4096));
    let redacted = diagnostics::sanitize_text(&pre);
    sanitize_single_line(&redacted, max_chars)
}

/// Parse raw advisor model output into an [`AdvisorVerdict`].
///
/// - `OK` / `ON_TRACK` (case-insensitive) -> [`AdvisorVerdict::OnTrack`]
/// - `CONCERN: <msg>` -> [`AdvisorVerdict::Concern`] (sanitized single line, <= 240 chars)
/// - `BLOCKER: <msg>` -> [`AdvisorVerdict::Blocker`] (sanitized single line, <= 240 chars)
/// - Any empty, no-op, or unrecognized text fails silent as [`AdvisorVerdict::OnTrack`].
pub fn parse_advisor_verdict(raw: &str) -> AdvisorVerdict {
    let unwrapped = unwrap_markdown_fence(raw);
    let collapsed = sanitize_single_line(&unwrapped, MAX_ADVISOR_MESSAGE_CHARS + 64);
    let mut trimmed = collapsed.as_str();
    loop {
        if trimmed.len() >= 2 && trimmed.starts_with('`') && trimmed.ends_with('`') {
            trimmed = trimmed[1..trimmed.len() - 1].trim();
            continue;
        }
        if trimmed.len() >= 4
            && ((trimmed.starts_with("**") && trimmed.ends_with("**"))
                || (trimmed.starts_with("__") && trimmed.ends_with("__")))
        {
            trimmed = trimmed[2..trimmed.len() - 2].trim();
            continue;
        }
        break;
    }
    if trimmed.is_empty() {
        return AdvisorVerdict::OnTrack;
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper == "OK"
        || upper == "ON_TRACK"
        || upper.starts_with("OK:")
        || upper.starts_with("ON_TRACK:")
        || upper.starts_with("OK ")
        || upper.starts_with("ON_TRACK ")
    {
        return AdvisorVerdict::OnTrack;
    }
    if let Some(rest) = strip_verdict_label(trimmed, "BLOCKER") {
        let msg = sanitize_single_line(rest, MAX_ADVISOR_MESSAGE_CHARS);
        if is_noop_verdict_body(&msg) {
            return AdvisorVerdict::OnTrack;
        }
        return AdvisorVerdict::Blocker(msg);
    }
    if let Some(rest) = strip_verdict_label(trimmed, "CONCERN") {
        let msg = sanitize_single_line(rest, MAX_ADVISOR_MESSAGE_CHARS);
        if is_noop_verdict_body(&msg) {
            return AdvisorVerdict::OnTrack;
        }
        return AdvisorVerdict::Concern(msg);
    }
    // Unrecognized output fails silent so noisy text never spams the steering
    // mailbox.
    AdvisorVerdict::OnTrack
}

fn strip_prefix_ignore_ascii_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if input.len() < prefix.len() || !input.is_char_boundary(prefix.len()) {
        return None;
    }
    let (head, tail) = input.split_at(prefix.len());
    if head.eq_ignore_ascii_case(prefix) {
        Some(tail)
    } else {
        None
    }
}

/// Format an [`AdvisorVerdict`] into a steering message for [`SteerMailbox`].
/// Returns `None` for [`AdvisorVerdict::OnTrack`].
pub fn format_advisor_steer(verdict: &AdvisorVerdict) -> Option<String> {
    match verdict {
        AdvisorVerdict::OnTrack => None,
        AdvisorVerdict::Concern(msg) => Some(format!("[advisor: concern] {msg}")),
        AdvisorVerdict::Blocker(msg) => Some(format!("[advisor: blocker] {msg}")),
    }
}

struct InFlightGuard {
    in_flight: Arc<AtomicBool>,
    done: Arc<(Mutex<bool>, Condvar)>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.in_flight.store(false, Ordering::Release);
        let (lock, cvar) = &*self.done;
        let mut finished = lock.lock().unwrap_or_else(|p| p.into_inner());
        *finished = true;
        cvar.notify_all();
    }
}

type WorkerEntry = (JoinHandle<()>, Arc<(Mutex<bool>, Condvar)>);

/// Asynchronous, single-flight shadow advisor watcher for a built-in loop turn.
///
/// Spawns at most one background thread at a time, enforces `min_tool_steps`
/// and `max_nudges_per_turn`, and cleanly cancels and joins any in-flight
/// worker on [`AdvisorWatcher::shutdown`] or [`Drop`].
pub struct AdvisorWatcher {
    goal: String,
    provider: Arc<dyn Provider>,
    model: String,
    steer: SteerMailbox,
    config: AdvisorConfig,
    steps: AtomicUsize,
    nudges_emitted: Arc<AtomicUsize>,
    in_flight: Arc<AtomicBool>,
    cancel: Arc<AtomicBool>,
    recent_summaries: Mutex<VecDeque<String>>,
    worker: Mutex<Option<WorkerEntry>>,
}

impl AdvisorWatcher {
    /// Construct a new watcher. Does NOT spawn any threads or make any calls.
    pub fn new(
        goal: String,
        provider: Arc<dyn Provider>,
        model: String,
        steer: SteerMailbox,
        config: AdvisorConfig,
    ) -> Self {
        let scrubbed_goal = scrub_egress_line(&goal, 2048);
        Self {
            goal: scrubbed_goal,
            provider,
            model,
            steer,
            config,
            steps: AtomicUsize::new(0),
            nudges_emitted: Arc::new(AtomicUsize::new(0)),
            in_flight: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(AtomicBool::new(false)),
            recent_summaries: Mutex::new(VecDeque::new()),
            worker: Mutex::new(None),
        }
    }

    /// Return a cloned handle to the advisor's steering mailbox so the built-in
    /// loop can drain advisor nudges separately from operator steers.
    pub fn mailbox(&self) -> SteerMailbox {
        Arc::clone(&self.steer)
    }

    /// Observe a completed tool batch.
    ///
    /// Returns in O(1) without spawning when cancelled, when
    /// `steps < min_tool_steps`, when `nudges >= max_nudges_per_turn`, or when
    /// another advisor check is already in flight.
    pub fn observe_tool_batch(&self, turn: u64, batch_summaries: &[String]) {
        if self.cancel.load(Ordering::Acquire) {
            return;
        }
        let step = self.steps.fetch_add(1, Ordering::AcqRel) + 1;
        if self.nudges_emitted.load(Ordering::Acquire) >= self.config.max_nudges_per_turn {
            return;
        }

        // Record bounded recent summaries so when the threshold is reached the
        // advisor has context from earlier steps too.
        if !batch_summaries.is_empty() {
            let mut recent = self
                .recent_summaries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for summary in batch_summaries {
                let clean = scrub_egress_line(summary, 240);
                if !clean.is_empty() {
                    recent.push_back(format!("turn {turn}: {clean}"));
                    while recent.len() > MAX_RETAINED_SUMMARIES {
                        recent.pop_front();
                    }
                }
            }
        }

        if step < self.config.min_tool_steps {
            return;
        }
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        // Hold `worker_slot` across reaping, cancel check, thread spawn, and
        // storing the new handle so `shutdown()` cannot race past a newly
        // spawned worker thread.
        let mut worker_slot = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((prev, prev_done)) = worker_slot.take() {
            let (lock, cvar) = &*prev_done;
            let done = lock.lock().unwrap_or_else(|p| p.into_inner());
            let (done, _) = cvar
                .wait_timeout_while(done, Duration::from_millis(50), |finished| !*finished)
                .unwrap_or_else(|p| p.into_inner());
            let finished = *done;
            drop(done);
            if finished {
                let _ = prev.join();
            }
        }

        if self.cancel.load(Ordering::Acquire) {
            self.in_flight.store(false, Ordering::Release);
            return;
        }

        let prompt = self.build_prompt(turn, step);
        let request = ProviderRequest {
            model: self.model.clone(),
            system: ADVISOR_SYSTEM_PROMPT.to_string(),
            messages: Arc::new(vec![Message::user_text(prompt)]),
            tools: Arc::new(Vec::new()),
            max_tokens: ADVISOR_MAX_OUTPUT_TOKENS,
            temperature: Some(0.0),
            thinking_effort: None,
        };

        let provider = Arc::clone(&self.provider);
        let steer = Arc::clone(&self.steer);
        let nudges_emitted = Arc::clone(&self.nudges_emitted);
        let in_flight = Arc::clone(&self.in_flight);
        let cancel = Arc::clone(&self.cancel);
        let max_nudges = self.config.max_nudges_per_turn;
        let done_signal = Arc::new((Mutex::new(false), Condvar::new()));
        let done_signal_worker = Arc::clone(&done_signal);

        let spawned = std::thread::Builder::new()
            .name("morpheus-advisor".into())
            .spawn(move || {
                let _guard = InFlightGuard {
                    in_flight,
                    done: done_signal_worker,
                };
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let Ok(response) = provider.complete(&request) else {
                    return;
                };
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let verdict = parse_advisor_verdict(&response.text);
                let Some(steer_msg) = format_advisor_steer(&verdict) else {
                    return;
                };
                let mut reserved = false;
                let mut current = nudges_emitted.load(Ordering::Acquire);
                while current < max_nudges {
                    match nudges_emitted.compare_exchange_weak(
                        current,
                        current + 1,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            reserved = true;
                            break;
                        }
                        Err(actual) => current = actual,
                    }
                }
                if !reserved {
                    return;
                }
                let pushed = {
                    let mut mailbox = steer
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if cancel.load(Ordering::Acquire) {
                        false
                    } else {
                        mailbox.push(steer_msg);
                        true
                    }
                };
                if !pushed {
                    return;
                }
                let kind_label = match verdict {
                    AdvisorVerdict::Concern(_) => "concern",
                    AdvisorVerdict::Blocker(_) => "blocker",
                    AdvisorVerdict::OnTrack => "on_track",
                };
                diagnostics::record(
                    DiagnosticEventKind::Note,
                    Some("advisor"),
                    format!("turn {turn} verdict={kind_label}"),
                );
            });

        match spawned {
            Ok(handle) => {
                *worker_slot = Some((handle, done_signal));
            }
            Err(_) => {
                self.in_flight.store(false, Ordering::Release);
            }
        }
    }

    fn build_prompt(&self, turn: u64, step: usize) -> String {
        let budget = self.config.max_context_bytes.max(128);
        let goal_cap = (budget / 2).min(2048);
        let goal_excerpt = truncate_utf8(&self.goal, goal_cap);

        let mut out =
            format!("Goal:\n{goal_excerpt}\n\nRecent tool activity (turn {turn}, step {step}):\n");
        let remaining = budget.saturating_sub(out.len());
        if remaining == 0 {
            return truncate_utf8(&out, budget).to_string();
        }

        let lines: Vec<String> = self
            .recent_summaries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect();

        // Keep the newest lines that fit inside `remaining` bytes.
        let mut selected: Vec<&str> = Vec::new();
        let mut used = 0usize;
        for line in lines.iter().rev() {
            let needed = line.len() + 3; // "- " + "\n"
            if used + needed > remaining {
                break;
            }
            selected.push(line.as_str());
            used += needed;
        }
        selected.reverse();
        for line in selected {
            out.push_str("- ");
            out.push_str(line);
            out.push('\n');
        }
        if out.len() > budget {
            truncate_utf8(&out, budget).to_string()
        } else {
            out
        }
    }

    /// Number of steering nudges emitted so far.
    pub fn nudges_emitted(&self) -> usize {
        self.nudges_emitted.load(Ordering::Acquire)
    }

    /// Cancel any pending advisor check and join the background worker thread
    /// cleanly (bounded to 250ms so a hung provider never deadlocks shutdown).
    /// Safe to call multiple times; also called automatically on [`Drop`].
    pub fn shutdown(&self) {
        self.cancel.store(true, Ordering::Release);
        // Synchronization barrier on the steer mailbox so any worker that
        // acquires the lock after this point is guaranteed to observe
        // `cancel == true` and will never push a stale steer.
        {
            let _barrier = self
                .steer
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        let entry = {
            let mut slot = self
                .worker
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.take()
        };
        if let Some((handle, done_signal)) = entry {
            let (lock, cvar) = &*done_signal;
            let done = lock.lock().unwrap_or_else(|p| p.into_inner());
            let (done, _) = cvar
                .wait_timeout_while(done, Duration::from_millis(250), |finished| !*finished)
                .unwrap_or_else(|p| p.into_inner());
            let finished = *done;
            drop(done);
            if finished {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for AdvisorWatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

const ADVISOR_SYSTEM_PROMPT: &str = "\
You are a silent shadow advisor observing an autonomous coding agent's tool steps.
Reply with EXACTLY ONE line:
- `ON_TRACK` if the agent is making reasonable progress toward the goal.
- `CONCERN: <short actionable single-line course correction>` if the agent is drifting, repeating itself, or missing an important check.
- `BLOCKER: <short actionable single-line warning>` if the agent is about to break something critical or is stuck in a loop.
Do not include markdown, explanations, or extra lines.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Result;
    use crate::providers::{ProviderResponse, ScriptedProvider};
    use std::sync::Barrier;
    use std::time::{Duration, Instant};

    #[test]
    fn parse_advisor_verdict_handles_ok_concern_blocker_and_noise() {
        assert_eq!(parse_advisor_verdict("OK"), AdvisorVerdict::OnTrack);
        assert_eq!(
            parse_advisor_verdict("  on_track  "),
            AdvisorVerdict::OnTrack
        );
        assert_eq!(
            parse_advisor_verdict("ON_TRACK: looks good"),
            AdvisorVerdict::OnTrack
        );
        assert_eq!(parse_advisor_verdict(""), AdvisorVerdict::OnTrack);
        assert_eq!(
            parse_advisor_verdict("Sure! Here are my thoughts on the agent..."),
            AdvisorVerdict::OnTrack
        );
        assert_eq!(
            parse_advisor_verdict("CONCERN:   "),
            AdvisorVerdict::OnTrack
        );
        assert_eq!(
            parse_advisor_verdict("BLOCKER:   "),
            AdvisorVerdict::OnTrack
        );

        assert_eq!(
            parse_advisor_verdict("CONCERN: run cargo test before editing more files"),
            AdvisorVerdict::Concern("run cargo test before editing more files".into())
        );
        assert_eq!(
            parse_advisor_verdict("blocker: editing generated file instead of source"),
            AdvisorVerdict::Blocker("editing generated file instead of source".into())
        );

        assert_eq!(format_advisor_steer(&AdvisorVerdict::OnTrack), None);
        assert_eq!(
            format_advisor_steer(&AdvisorVerdict::Concern("check tests".into())),
            Some("[advisor: concern] check tests".into())
        );
        assert_eq!(
            format_advisor_steer(&AdvisorVerdict::Blocker("wrong branch".into())),
            Some("[advisor: blocker] wrong branch".into())
        );
    }

    #[test]
    fn parse_advisor_verdict_sanitizes_ansi_control_bidi_and_caps_length() {
        let noisy = "CONCERN: \x1b[31mred\x1b[0m \x1b]0;title\x07\u{202E}rtl\u{2066}iso\tline1\nline2\x00end";
        let verdict = parse_advisor_verdict(noisy);
        assert_eq!(
            verdict,
            AdvisorVerdict::Concern("red rtliso line1 line2 end".into())
        );

        let long_msg = format!("BLOCKER: {}", "x".repeat(400));
        match parse_advisor_verdict(&long_msg) {
            AdvisorVerdict::Blocker(msg) => {
                assert_eq!(msg.chars().count(), MAX_ADVISOR_MESSAGE_CHARS);
            }
            other => panic!("expected Blocker, got {other:?}"),
        }
    }

    #[test]
    fn advisor_watcher_ok_stays_silent_and_respects_min_tool_steps() {
        let provider = Arc::new(ScriptedProvider::new(
            "mock",
            vec![ProviderResponse::final_text("ON_TRACK", 10, 2)],
        ));
        let steer: SteerMailbox = Arc::new(Mutex::new(Vec::new()));
        let watcher = AdvisorWatcher::new(
            "Fix parser bug".into(),
            provider.clone(),
            "mock-model".into(),
            Arc::clone(&steer),
            AdvisorConfig {
                min_tool_steps: 2,
                max_nudges_per_turn: 2,
                max_context_bytes: 4096,
            },
        );

        // Step 1: below min_tool_steps -> no call.
        watcher.observe_tool_batch(1, &["read src/lib.rs (ok)".into()]);
        assert_eq!(provider.call_count(), 0);

        // Step 2: triggers advisor check; ON_TRACK -> silent.
        watcher.observe_tool_batch(2, &["edit src/lib.rs (ok)".into()]);
        let deadline = Instant::now() + Duration::from_secs(2);
        while watcher.in_flight.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        watcher.shutdown();

        assert_eq!(provider.call_count(), 1);
        assert_eq!(watcher.nudges_emitted(), 0);
        assert!(steer.lock().unwrap().is_empty());
        // Verify zero tools were passed to the shadow advisor.
        let reqs = provider.requests();
        assert!(reqs[0].tools.is_empty());
    }

    #[test]
    fn advisor_watcher_injects_concern_and_blocker_and_caps_max_nudges() {
        let provider = Arc::new(ScriptedProvider::new(
            "mock",
            vec![
                ProviderResponse::final_text("CONCERN: check edge case", 10, 5),
                ProviderResponse::final_text("BLOCKER: stop editing wrong file", 10, 5),
                ProviderResponse::final_text("CONCERN: should not be called", 10, 5),
            ],
        ));
        let steer: SteerMailbox = Arc::new(Mutex::new(Vec::new()));
        let watcher = AdvisorWatcher::new(
            "Refactor module".into(),
            provider.clone(),
            "mock-model".into(),
            Arc::clone(&steer),
            AdvisorConfig {
                min_tool_steps: 1,
                max_nudges_per_turn: 2,
                max_context_bytes: 4096,
            },
        );

        let wait_idle = |w: &AdvisorWatcher| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while w.in_flight.load(Ordering::Acquire) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        watcher.observe_tool_batch(1, &["edit a.rs".into()]);
        wait_idle(&watcher);
        watcher.observe_tool_batch(2, &["edit b.rs".into()]);
        wait_idle(&watcher);
        // Third observation must be ignored because max_nudges_per_turn == 2.
        watcher.observe_tool_batch(3, &["edit c.rs".into()]);
        watcher.shutdown();

        assert_eq!(provider.call_count(), 2);
        assert_eq!(watcher.nudges_emitted(), 2);
        let msgs = steer.lock().unwrap().clone();
        assert_eq!(
            msgs,
            vec![
                "[advisor: concern] check edge case".to_string(),
                "[advisor: blocker] stop editing wrong file".to_string(),
            ]
        );
    }

    struct BlockingProvider {
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
        calls: AtomicUsize,
    }

    impl Provider for BlockingProvider {
        fn name(&self) -> &str {
            "blocking"
        }

        fn complete(&self, _request: &ProviderRequest) -> Result<ProviderResponse> {
            self.calls.fetch_add(1, Ordering::AcqRel);
            self.entered.wait();
            self.release.wait();
            Ok(ProviderResponse::final_text(
                "CONCERN: slow check finished",
                5,
                5,
            ))
        }
    }

    #[test]
    fn advisor_watcher_enforces_single_flight_and_clean_drop_join() {
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let provider = Arc::new(BlockingProvider {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            calls: AtomicUsize::new(0),
        });
        let steer: SteerMailbox = Arc::new(Mutex::new(Vec::new()));
        let watcher = AdvisorWatcher::new(
            "Ship feature".into(),
            provider.clone(),
            "mock-model".into(),
            Arc::clone(&steer),
            AdvisorConfig {
                min_tool_steps: 1,
                max_nudges_per_turn: 2,
                max_context_bytes: 2048,
            },
        );

        watcher.observe_tool_batch(1, &["bash cargo test".into()]);
        entered.wait();

        // While first request is in flight, second observe must return in O(1)
        // without spawning or calling the provider again.
        watcher.observe_tool_batch(2, &["edit src/main.rs".into()]);
        assert_eq!(provider.calls.load(Ordering::Acquire), 1);

        // Release worker and verify Drop joins cleanly without leaking.
        let release_thread = std::thread::spawn(move || {
            release.wait();
        });
        drop(watcher);
        release_thread.join().unwrap();

        assert_eq!(provider.calls.load(Ordering::Acquire), 1);
        // Because Drop set `cancel = true` before the worker returned, the
        // cancelled check must NOT push a late steer message.
        assert!(steer.lock().unwrap().is_empty());
    }

    #[test]
    fn parse_advisor_verdict_handles_multibyte_after_esc_and_bom_and_c1() {
        // Non-ASCII UTF-8 immediately after ESC must not panic and must preserve the char.
        assert_eq!(
            parse_advisor_verdict("CONCERN: \x1b\u{00e9}"),
            AdvisorVerdict::Concern("\u{00e9}".into())
        );
        // Leading BOM must be stripped before prefix matching.
        assert_eq!(
            parse_advisor_verdict("\u{FEFF}BLOCKER: critical data loss"),
            AdvisorVerdict::Blocker("critical data loss".into())
        );
        // Embedded BOM and zero-width format controls must be stripped.
        assert_eq!(
            parse_advisor_verdict("CONCERN: bad\u{FEFF}token"),
            AdvisorVerdict::Concern("badtoken".into())
        );
        assert_eq!(
            parse_advisor_verdict("CONCERN: zero\u{200b}width\u{200d}\u{2060}clean"),
            AdvisorVerdict::Concern("zerowidthclean".into())
        );
        // 8-bit C1 CSI/OSC and DCS/APC sequences must be stripped cleanly.
        assert_eq!(
            parse_advisor_verdict(
                "CONCERN: \u{009b}31mred\u{009b}0m \u{009d}0;title\x07\x1bPignored\x1b\\ok"
            ),
            AdvisorVerdict::Concern("red ok".into())
        );
    }

    #[test]
    fn advisor_watcher_concurrent_observe_and_shutdown_and_poison_recovery() {
        // Concurrent observe_tool_batch + shutdown() must never leak a worker or panic.
        for _ in 0..16 {
            let provider = Arc::new(ScriptedProvider::new(
                "mock",
                vec![ProviderResponse::final_text("CONCERN: check", 4, 2)],
            ));
            let steer: SteerMailbox = Arc::new(Mutex::new(Vec::new()));
            let watcher = Arc::new(AdvisorWatcher::new(
                "Concurrent goal".into(),
                provider,
                "mock-model".into(),
                Arc::clone(&steer),
                AdvisorConfig {
                    min_tool_steps: 1,
                    max_nudges_per_turn: 2,
                    max_context_bytes: 2048,
                },
            ));
            let start = Arc::new(Barrier::new(2));
            let w_obs = Arc::clone(&watcher);
            let s_obs = Arc::clone(&start);
            let t = std::thread::spawn(move || {
                s_obs.wait();
                w_obs.observe_tool_batch(1, &["edit src/lib.rs".into()]);
            });
            start.wait();
            watcher.shutdown();
            t.join().unwrap();
            // After shutdown, calling shutdown again is idempotent and worker slot is empty.
            watcher.shutdown();
            assert!(watcher
                .worker
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_none());
        }

        // Poisoned steer and worker mutexes must recover instead of dropping nudges or leaking threads.
        let steer: SteerMailbox = Arc::new(Mutex::new(Vec::new()));
        let steer_poison = Arc::clone(&steer);
        let _ = std::thread::spawn(move || {
            let _g = steer_poison.lock().unwrap();
            panic!("poison steer mutex");
        })
        .join();
        assert!(steer.lock().is_err());

        let provider = Arc::new(ScriptedProvider::new(
            "mock",
            vec![ProviderResponse::final_text(
                "CONCERN: recovered after poison",
                5,
                3,
            )],
        ));
        let watcher = Arc::new(AdvisorWatcher::new(
            "Poison recovery".into(),
            provider,
            "mock-model".into(),
            Arc::clone(&steer),
            AdvisorConfig {
                min_tool_steps: 1,
                max_nudges_per_turn: 2,
                max_context_bytes: 2048,
            },
        ));
        let w_poison = Arc::clone(&watcher);
        let _ = std::thread::spawn(move || {
            let _g = w_poison.worker.lock().unwrap();
            panic!("poison worker mutex");
        })
        .join();
        assert!(watcher.worker.lock().is_err());

        watcher.observe_tool_batch(1, &["edit a.rs".into()]);
        let deadline = Instant::now() + Duration::from_secs(2);
        while watcher.in_flight.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        watcher.shutdown();
        let msgs = steer.lock().unwrap_or_else(|p| p.into_inner()).clone();
        assert_eq!(
            msgs,
            vec!["[advisor: concern] recovered after poison".to_string()]
        );
    }

    #[test]
    fn parse_advisor_verdict_handles_nf_escape_fences_backticks_bold_and_noops() {
        // nF escape sequence `\x1b(B` must leave zero `(B` residue.
        assert_eq!(
            parse_advisor_verdict("CONCERN: \x1b(Bclean\x1b(0text"),
            AdvisorVerdict::Concern("cleantext".into())
        );

        // Fenced, backtick-wrapped, and bold-wrapped BLOCKER/CONCERN verdicts.
        assert_eq!(
            parse_advisor_verdict("```\nBLOCKER: stop modifying prod config\n```"),
            AdvisorVerdict::Blocker("stop modifying prod config".into())
        );
        assert_eq!(
            parse_advisor_verdict("```text\nCONCERN: add unit test\n```"),
            AdvisorVerdict::Concern("add unit test".into())
        );
        assert_eq!(
            parse_advisor_verdict("`BLOCKER: missing migration`"),
            AdvisorVerdict::Blocker("missing migration".into())
        );
        assert_eq!(
            parse_advisor_verdict("**BLOCKER:** wrong target crate"),
            AdvisorVerdict::Blocker("wrong target crate".into())
        );
        assert_eq!(
            parse_advisor_verdict("**CONCERN**: check error path"),
            AdvisorVerdict::Concern("check error path".into())
        );

        // No-op bodies must collapse to OnTrack (silent).
        for noop in [
            "CONCERN: none",
            "CONCERN: None.",
            "CONCERN: N/A",
            "CONCERN: nothing!",
            "CONCERN: no issues.",
            "CONCERN: no concerns",
            "BLOCKER: no blockers.",
            "CONCERN: all clear",
            "CONCERN: ok",
            "CONCERN: on track",
            "CONCERN: on_track",
            "CONCERN: -",
            "BLOCKER: none",
        ] {
            assert_eq!(
                parse_advisor_verdict(noop),
                AdvisorVerdict::OnTrack,
                "expected no-op verdict {noop:?} to parse as OnTrack"
            );
        }
    }

    #[test]
    fn advisor_watcher_scrubs_secrets_url_creds_ansi_and_bidi_from_egress() {
        let provider = Arc::new(ScriptedProvider::new(
            "mock",
            vec![ProviderResponse::final_text("ON_TRACK", 10, 2)],
        ));
        let steer: SteerMailbox = Arc::new(Mutex::new(Vec::new()));
        let watcher = AdvisorWatcher::new(
            "Fix \x1b(Bauth with Bearer sk-proj-supersecretkey1234567890 and https://alice:hunter2@api.example.com/v1 \u{202E}rtl".into(),
            provider.clone(),
            "mock-model".into(),
            Arc::clone(&steer),
            AdvisorConfig {
                min_tool_steps: 1,
                max_nudges_per_turn: 2,
                max_context_bytes: 4096,
            },
        );
        watcher.observe_tool_batch(
            1,
            &[
                "bash curl -H 'Authorization: Bearer ghp_1234567890abcdefghijklmnop123456' https://bob:s3cr3t@internal.local/x \x1b[31m\u{202E}bad".into(),
            ],
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while watcher.in_flight.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        watcher.shutdown();

        let reqs = provider.requests();
        assert_eq!(reqs.len(), 1);
        let sent_text = serde_json::to_string(&reqs[0].messages[0]).unwrap();
        assert!(
            !sent_text.contains("sk-proj-supersecretkey1234567890"),
            "OpenAI key leaked in advisor egress: {sent_text}"
        );
        assert!(
            !sent_text.contains("ghp_1234567890abcdefghijklmnop123456"),
            "GitHub token leaked in advisor egress: {sent_text}"
        );
        assert!(
            !sent_text.contains("hunter2") && !sent_text.contains("s3cr3t"),
            "URL credentials leaked in advisor egress: {sent_text}"
        );
        assert!(
            !sent_text.contains('\x1b')
                && !sent_text.contains("(B")
                && !sent_text.contains('\u{202E}'),
            "ANSI/Bidi leaked in advisor egress: {sent_text}"
        );
    }

    #[test]
    fn advisor_watcher_shutdown_bounds_hung_provider_and_blocks_stale_steers() {
        struct HungProvider {
            entered: Arc<Barrier>,
            release: Arc<Mutex<bool>>,
            cvar: Arc<Condvar>,
        }
        impl Provider for HungProvider {
            fn name(&self) -> &str {
                "hung"
            }
            fn complete(&self, _request: &ProviderRequest) -> Result<ProviderResponse> {
                self.entered.wait();
                let guard = self.release.lock().unwrap();
                let _ = self
                    .cvar
                    .wait_timeout_while(guard, Duration::from_secs(3), |done| !*done);
                Ok(ProviderResponse::final_text(
                    "BLOCKER: late stale steer after shutdown",
                    5,
                    5,
                ))
            }
        }

        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Mutex::new(false));
        let cvar = Arc::new(Condvar::new());
        let provider = Arc::new(HungProvider {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            cvar: Arc::clone(&cvar),
        });
        let steer: SteerMailbox = Arc::new(Mutex::new(Vec::new()));
        let watcher = AdvisorWatcher::new(
            "Hung goal".into(),
            provider,
            "mock-model".into(),
            Arc::clone(&steer),
            AdvisorConfig {
                min_tool_steps: 1,
                max_nudges_per_turn: 2,
                max_context_bytes: 2048,
            },
        );
        watcher.observe_tool_batch(1, &["edit a.rs".into()]);
        entered.wait();

        let t0 = Instant::now();
        watcher.shutdown();
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "shutdown on hung advisor provider must complete within 500ms, took {elapsed:?}"
        );

        // Now wake the detached hung worker and verify it cannot push a stale steer.
        {
            let mut flag = release.lock().unwrap();
            *flag = true;
            cvar.notify_all();
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            steer.lock().unwrap().is_empty(),
            "detached worker must not push stale steer after shutdown"
        );
    }
}
