//! Bounded, privacy-preserving diagnostic capture.
//!
//! Morpheus keeps a small in-memory ring of operational events so an operator
//! can turn a defect into a useful GitHub report without reconstructing state
//! by hand. The buffer is **not** telemetry: nothing is written to disk, sent
//! over the network, or uploaded until the operator explicitly submits a
//! report. It is bounded in both event count and per-event detail size, so a
//! long-running agent cannot grow the process without limit.
//!
//! What is captured is deliberately an allowlist: lifecycle transitions,
//! execution phase, tool **names** (never arguments), tool result size and
//! error flag, dispatch worker transitions, error classifications and timings.
//! Conversation text, source code, raw tool arguments, environment variables
//! and filesystem paths are never recorded by the call sites. Free-form text
//! is still run through [`sanitize_text`] before it can enter a report.
//!
//! Sanitization is deterministic and local. It uses no model, no inference and
//! no network access.

use crate::error::RuntimeError;
use crate::hash::sha256_hex;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Version of the machine-readable diagnostic section embedded in an issue.
pub const DIAGNOSTIC_SCHEMA_VERSION: &str = "morpheus-diagnostic/v1";

/// Hard cap on retained events. Older events are dropped, not paged to disk.
pub const MAX_DIAGNOSTIC_EVENTS: usize = 256;

/// Hard cap on one event's free-form detail.
pub const MAX_EVENT_DETAIL_CHARS: usize = 512;

/// Hard cap on the operator-supplied description embedded in a report.
pub const MAX_SUMMARY_CHARS: usize = 8 * 1024;

/// Hard cap on a rendered issue body (the machine-readable section included).
pub const MAX_ISSUE_BODY_BYTES: usize = 64 * 1024;

/// Kinds of operational events the runtime records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DiagnosticEventKind {
    Phase,
    WorkerStart,
    WorkerFinish,
    ToolCall,
    ToolResult,
    Dispatch,
    Error,
    Refusal,
    Truncated,
    Note,
}

impl DiagnosticEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Phase => "phase",
            Self::WorkerStart => "worker_start",
            Self::WorkerFinish => "worker_finish",
            Self::ToolCall => "tool_call",
            Self::ToolResult => "tool_result",
            Self::Dispatch => "dispatch",
            Self::Error => "error",
            Self::Refusal => "refusal",
            Self::Truncated => "truncated",
            Self::Note => "note",
        }
    }
}

/// One retained event. There is intentionally no field for tool arguments,
/// message text, workspace paths or environment values.
#[derive(Debug, Clone)]
struct StoredEvent {
    seq: u64,
    at: Instant,
    kind: DiagnosticEventKind,
    class: Option<String>,
    phase: Option<String>,
    detail: String,
}

/// A point-in-time copy safe to render or export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedEvent {
    pub seq: u64,
    pub ago_ms: u64,
    pub kind: DiagnosticEventKind,
    pub class: Option<String>,
    pub phase: Option<String>,
    pub detail: String,
}

/// Snapshot of the bounded buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferSnapshot {
    pub events: Vec<RecordedEvent>,
    /// Events evicted because the buffer was full.
    pub dropped: u64,
    /// Total events ever recorded (including evicted ones).
    pub total: u64,
    pub capacity: usize,
}

#[derive(Debug)]
struct BufferInner {
    events: VecDeque<StoredEvent>,
    next_seq: u64,
    dropped: u64,
}

/// A fixed-capacity, thread-safe diagnostic event ring.
#[derive(Debug)]
pub struct DiagnosticBuffer {
    inner: Mutex<BufferInner>,
    capacity: usize,
}

impl DiagnosticBuffer {
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            inner: Mutex::new(BufferInner {
                events: VecDeque::with_capacity(capacity.min(32)),
                next_seq: 1,
                dropped: 0,
            }),
            capacity,
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Record one event. The detail is clamped by characters, and the ring
    /// evicts the oldest event when full. This must stay cheap: it runs on the
    /// tool and worker hot path.
    pub fn record(
        &self,
        kind: DiagnosticEventKind,
        phase: Option<&str>,
        detail: impl Into<String>,
    ) {
        self.record_classified(kind, None, phase, detail);
    }

    pub fn record_error(
        &self,
        class: impl Into<String>,
        phase: Option<&str>,
        detail: impl Into<String>,
    ) {
        self.record_classified(
            DiagnosticEventKind::Error,
            Some(class.into()),
            phase,
            detail,
        );
    }

    fn record_classified(
        &self,
        kind: DiagnosticEventKind,
        class: Option<String>,
        phase: Option<&str>,
        detail: impl Into<String>,
    ) {
        let phase = phase.map(|value| clamp_chars(value.trim(), 64));
        let class = class.map(|value| clamp_chars(value.trim(), 96));
        let detail = clamp_chars(detail.into().trim(), MAX_EVENT_DETAIL_CHARS);
        let Ok(mut inner) = self.inner.lock() else {
            return;
        };
        if inner.events.len() >= self.capacity {
            inner.events.pop_front();
            inner.dropped = inner.dropped.saturating_add(1);
        }
        let seq = inner.next_seq;
        inner.next_seq = inner.next_seq.saturating_add(1);
        inner.events.push_back(StoredEvent {
            seq,
            at: Instant::now(),
            kind,
            class,
            phase,
            detail,
        });
    }

    /// Copy the retained events, oldest first. Blocks only for the short time
    /// it takes to clone at most [`MAX_DIAGNOSTIC_EVENTS`] small strings.
    pub fn snapshot(&self) -> BufferSnapshot {
        let now = Instant::now();
        let Ok(inner) = self.inner.lock() else {
            return BufferSnapshot {
                events: Vec::new(),
                dropped: 0,
                total: 0,
                capacity: self.capacity,
            };
        };
        BufferSnapshot {
            events: inner
                .events
                .iter()
                .map(|event| RecordedEvent {
                    seq: event.seq,
                    ago_ms: now.saturating_duration_since(event.at).as_millis() as u64,
                    kind: event.kind,
                    class: event.class.clone(),
                    phase: event.phase.clone(),
                    detail: event.detail.clone(),
                })
                .collect(),
            dropped: inner.dropped,
            total: inner.next_seq.saturating_sub(1),
            capacity: self.capacity,
        }
    }

    pub fn clear(&self) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.events.clear();
            inner.dropped = 0;
            inner.next_seq = 1;
        }
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .map(|inner| inner.events.len())
            .unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

static BUFFER: OnceLock<DiagnosticBuffer> = OnceLock::new();

/// Process-wide bounded diagnostic buffer. Lazily allocated, never persisted.
pub fn buffer() -> &'static DiagnosticBuffer {
    BUFFER.get_or_init(|| DiagnosticBuffer::new(MAX_DIAGNOSTIC_EVENTS))
}

/// Record one operational event on the process-wide buffer.
pub fn record(kind: DiagnosticEventKind, phase: Option<&str>, detail: impl Into<String>) {
    buffer().record(kind, phase, detail);
}

/// Record a classified error. `class` must be a stable short category, never a
/// raw message: the message goes in `detail` and is sanitized on export.
pub fn record_error(class: impl Into<String>, phase: Option<&str>, detail: impl Into<String>) {
    buffer().record_error(class, phase, detail);
}

/// Stable classification for a runtime error. The categories are an
/// allowlist, not a leak of inner detail.
pub fn error_class(error: &RuntimeError) -> &'static str {
    match error {
        RuntimeError::Io(_) => "io",
        RuntimeError::Json(_) => "json",
        RuntimeError::Toml(_) => "toml",
        RuntimeError::Refused { .. } => "refusal",
        RuntimeError::UnknownHarness(_) => "unknown_harness",
        RuntimeError::UnknownProfile(_) => "unknown_profile",
        RuntimeError::InvalidProfile(_) => "invalid_profile",
        RuntimeError::UnknownName { .. } => "unknown_name",
        RuntimeError::Ledger(_) => "ledger",
        RuntimeError::ChainBroken { .. } => "ledger_chain",
        RuntimeError::Memory(_) => "memory",
        RuntimeError::PromotionRejected(_) => "promotion_rejected",
        RuntimeError::MalformedBarricadeArtifact(_) => "barricade_artifact",
        RuntimeError::Adapter(_) => "adapter",
        RuntimeError::Provider(_) => "provider",
        RuntimeError::Tool(_) => "tool",
        RuntimeError::Verification(_) => "verification",
        RuntimeError::Mcp(_) => "mcp",
        RuntimeError::Integrity(_) => "integrity",
        RuntimeError::Cancelled => "cancelled",
    }
}

/// Record a runtime error without recording conversation or tool content.
pub fn record_runtime_error(phase: Option<&str>, error: &RuntimeError) {
    let class = match error.refusal_reason() {
        Some(reason) => format!("refusal:{reason:?}"),
        None => error_class(error).to_string(),
    };
    record_error(class, phase, error.to_string());
}

/// Runtime context supplied by the front end. Every field is optional: an
/// unavailable value is omitted, never invented.
#[derive(Debug, Clone, Default, Serialize)]
pub struct DiagnosticContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission: Option<String>,
    /// Human-readable execution phase, e.g. `thinking`, `streaming`, `idle`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// `idle`, `starting`, `running`, `waiting`, `finished` or `cancelled`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_elapsed_ms: Option<u64>,
    pub uptime_ms: u64,
}

/// Allowlisted environment values. `TERM`, provider keys, usernames and host
/// names are deliberately absent.
#[derive(Debug, Clone, Serialize)]
pub struct DiagnosticEnvironment {
    pub morpheus_version: String,
    pub os: String,
    pub arch: String,
    pub family: String,
}

impl DiagnosticEnvironment {
    pub fn current() -> Self {
        Self {
            morpheus_version: env!("CARGO_PKG_VERSION").to_string(),
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            family: std::env::consts::FAMILY.to_string(),
        }
    }
}

/// Which diagnostic command produced the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueKind {
    Bug,
    GitIssue,
}

impl IssueKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bug => "bug",
            Self::GitIssue => "git_issue",
        }
    }

    pub fn title_prefix(self) -> &'static str {
        match self {
            Self::Bug => "[bug]",
            Self::GitIssue => "[issue]",
        }
    }
}

/// One complete, sanitized report ready to render or export.
#[derive(Debug, Clone)]
pub struct DiagnosticReport {
    pub kind: IssueKind,
    pub summary: String,
    pub environment: DiagnosticEnvironment,
    pub context: DiagnosticContext,
    pub events: Vec<RecordedEvent>,
    pub event_counts: BTreeMap<String, u64>,
    pub error_classes: Vec<String>,
    pub total_events: u64,
    pub dropped_events: u64,
    pub events_truncated: bool,
    pub fingerprint: String,
}

/// The exact title/body pair the operator reviews and the client submits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueDraft {
    pub kind: IssueKind,
    pub title: String,
    pub body: String,
    pub fingerprint: String,
}

/// Build a report from a user description and front-end context.
pub fn build_report(
    kind: IssueKind,
    description: &str,
    context: DiagnosticContext,
) -> DiagnosticReport {
    build_report_with_snapshot(kind, description, context, buffer().snapshot())
}

/// Build a report from an explicit, already-captured snapshot. The UI uses
/// [`build_report`]; tests use this to keep concurrent unrelated process events
/// out of a deterministic fingerprint assertion.
pub fn build_report_with_snapshot(
    kind: IssueKind,
    description: &str,
    context: DiagnosticContext,
    snapshot: BufferSnapshot,
) -> DiagnosticReport {
    let summary = clamp_chars(&sanitize_text(description.trim()), MAX_SUMMARY_CHARS);
    let environment = DiagnosticEnvironment::current();
    let context = sanitize_context(context);

    let mut events = Vec::with_capacity(snapshot.events.len());
    let mut event_counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut error_classes: Vec<String> = Vec::new();
    for event in snapshot.events {
        *event_counts
            .entry(event.kind.as_str().to_string())
            .or_default() += 1;
        if let Some(class) = event.class.as_deref() {
            let class = clamp_chars(&sanitize_text(class), 96);
            if !class.is_empty() && !error_classes.contains(&class) {
                error_classes.push(class);
            }
        }
        events.push(RecordedEvent {
            seq: event.seq,
            ago_ms: event.ago_ms,
            kind: event.kind,
            class: event
                .class
                .map(|value| clamp_chars(&sanitize_text(&value), 96)),
            phase: event
                .phase
                .map(|value| clamp_chars(&sanitize_text(&value), 64)),
            detail: clamp_chars(&sanitize_text(&event.detail), MAX_EVENT_DETAIL_CHARS),
        });
    }
    error_classes.sort();
    let fingerprint = fingerprint(&environment, &context, &error_classes);

    DiagnosticReport {
        kind,
        summary,
        environment,
        context,
        events,
        event_counts,
        error_classes,
        total_events: snapshot.total,
        dropped_events: snapshot.dropped,
        events_truncated: snapshot.dropped > 0,
        fingerprint,
    }
}

fn sanitize_context(mut context: DiagnosticContext) -> DiagnosticContext {
    fn clean(value: Option<String>, max: usize) -> Option<String> {
        value
            .map(|value| clamp_chars(&sanitize_text(value.trim()), max))
            .filter(|value| !value.is_empty())
    }
    context.role = clean(context.role, 64);
    context.harness = clean(context.harness, 64);
    context.model = clean(context.model, 128);
    context.provider = clean(context.provider, 64);
    context.permission = clean(context.permission, 32);
    context.phase = clean(context.phase, 96);
    context.worker_state = clean(context.worker_state, 32);
    context
}

impl DiagnosticReport {
    /// A deterministic issue title. Only the first line of the description is
    /// used, so a pasted stack trace cannot turn into an enormous title.
    pub fn issue_title(&self) -> String {
        let first = self.summary.lines().next().unwrap_or("").trim();
        let first = first.trim_start_matches('#').trim();
        let summary = if first.is_empty() {
            "diagnostic report".to_string()
        } else {
            clamp_chars(first, 96)
        };
        format!("{} {summary}", self.kind.title_prefix())
    }

    /// Render the exact issue body, trimming only the oldest retained events if
    /// the body would exceed [`MAX_ISSUE_BODY_BYTES`].
    pub fn issue_draft(&self, repo: &str, visibility: &str) -> IssueDraft {
        let title = self.issue_title();
        let mut events = self.events.clone();
        let mut truncated = self.events_truncated || events.len() < self.total_events as usize;
        loop {
            let body = self.render_body(repo, visibility, &events, truncated);
            if body.len() <= MAX_ISSUE_BODY_BYTES || events.is_empty() {
                return IssueDraft {
                    kind: self.kind,
                    title,
                    body,
                    fingerprint: self.fingerprint.clone(),
                };
            }
            let drop = (events.len() / 2).max(1);
            events.drain(..drop.min(events.len()));
            truncated = true;
        }
    }

    fn render_body(
        &self,
        repo: &str,
        visibility: &str,
        events: &[RecordedEvent],
        events_truncated: bool,
    ) -> String {
        let generated_at_unix_s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let event_values: Vec<Value> = events
            .iter()
            .map(|event| {
                json!({
                    "seq": event.seq,
                    "ago_ms": event.ago_ms,
                    "kind": event.kind.as_str(),
                    "class": event.class,
                    "phase": event.phase,
                    "detail": event.detail,
                })
            })
            .collect();
        let payload = json!({
            "schema": DIAGNOSTIC_SCHEMA_VERSION,
            "fingerprint": self.fingerprint,
            "generated_at_unix_s": generated_at_unix_s,
            "kind": self.kind,
            "environment": self.environment,
            "runtime": self.context,
            "target": {
                "repository": repo,
                "visibility": visibility,
            },
            "event_delivery": {
                "total": self.total_events,
                "dropped": self.dropped_events,
                "buffer_capacity": MAX_DIAGNOSTIC_EVENTS,
                "included": events.len(),
                "truncated": events_truncated,
                "by_kind": self.event_counts,
            },
            "error_classes": self.error_classes,
            "events": event_values,
        });
        let json = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".into());

        let mut body = String::new();
        let _ = writeln!(
            body,
            "<!-- {DIAGNOSTIC_SCHEMA_VERSION} fingerprint={} -->",
            self.fingerprint
        );
        body.push_str("## Description\n\n");
        if self.summary.is_empty() {
            body.push_str("_No description provided._\n");
        } else {
            body.push_str(&self.summary);
            body.push('\n');
        }
        body.push_str("\n## Environment\n\n");
        body.push_str(&format!(
            "- Morpheus `{}`\n- Platform `{}/{}`\n",
            self.environment.morpheus_version, self.environment.os, self.environment.arch
        ));
        if let Some(harness) = self.context.harness.as_deref() {
            body.push_str(&format!("- Harness `{harness}`\n"));
        }
        if let Some(model) = self.context.model.as_deref() {
            body.push_str(&format!("- Model `{model}`\n"));
        }
        if let Some(role) = self.context.role.as_deref() {
            body.push_str(&format!("- Role `{role}`\n"));
        }
        if let Some(provider) = self.context.provider.as_deref() {
            body.push_str(&format!("- Provider `{provider}`\n"));
        }
        if let Some(permission) = self.context.permission.as_deref() {
            body.push_str(&format!("- Permission posture `{permission}`\n"));
        }
        if let Some(phase) = self.context.phase.as_deref() {
            body.push_str(&format!("- Execution phase `{phase}`\n"));
        }
        if let Some(state) = self.context.worker_state.as_deref() {
            body.push_str(&format!("- Worker `{state}`"));
            if let Some(ms) = self.context.worker_elapsed_ms {
                body.push_str(&format!(" for {:.1}s", ms as f64 / 1000.0));
            }
            body.push('\n');
        }
        body.push_str(&format!(
            "- Uptime {:.1}s\n",
            self.context.uptime_ms as f64 / 1000.0
        ));
        body.push_str(&format!("- Target `{repo}` ({visibility})\n"));

        body.push_str("\n## Event delivery\n\n");
        body.push_str(&format!(
            "- Total recorded: {}\n- Retained: {}\n- Dropped: {}\n- Buffer capacity: {}\n",
            self.total_events,
            events.len(),
            self.dropped_events,
            MAX_DIAGNOSTIC_EVENTS
        ));
        if events_truncated {
            body.push_str("- Older events omitted from this body to stay within the size cap.\n");
        }
        if !self.event_counts.is_empty() {
            body.push_str("- By kind: ");
            let mut first = true;
            for (kind, count) in &self.event_counts {
                if !first {
                    body.push_str(", ");
                }
                first = false;
                let _ = write!(body, "`{kind}` {count}");
            }
            body.push('\n');
        }

        body.push_str("\n## Error classifications\n\n");
        if self.error_classes.is_empty() {
            body.push_str("_None recorded._\n");
        } else {
            for class in &self.error_classes {
                body.push_str(&format!("- `{class}`\n"));
            }
        }

        body.push_str(
            "\n## Diagnostic data\n\n\
             This section is versioned, machine-readable, and contains no conversation \
             text, tool arguments, source code, credentials, environment variables or \
             personal filesystem paths.\n\n```json\n",
        );
        body.push_str(&json);
        body.push_str("\n```\n\n---\n_Generated locally by Morpheus. Review before submitting._\n");
        body
    }
}

/// SHA-256 over the exact title and body shown for confirmation.
pub fn payload_digest(title: &str, body: &str) -> String {
    let mut bytes = Vec::with_capacity(title.len() + body.len() + 1);
    bytes.extend_from_slice(title.as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(body.as_bytes());
    sha256_hex(&bytes)
}

fn fingerprint(
    environment: &DiagnosticEnvironment,
    context: &DiagnosticContext,
    error_classes: &[String],
) -> String {
    // Deliberately excludes timings, event counts and the operator's
    // description: two reports of the same defect should share a fingerprint.
    let stable = json!({
        "schema": DIAGNOSTIC_SCHEMA_VERSION,
        "morpheus_version": environment.morpheus_version,
        "os": environment.os,
        "arch": environment.arch,
        "harness": context.harness,
        "role": context.role,
        "model": context.model,
        "provider": context.provider,
        "error_classes": error_classes,
    });
    sha256_hex(
        serde_json::to_string(&stable)
            .unwrap_or_default()
            .as_bytes(),
    )
}

/// Deterministic local sanitization. It never calls a model and never touches
/// the network. It redacts:
///
/// * common credential shapes (`ghp_…`, `sk-…`, `xox…`, AWS/GCP keys, JWTs),
/// * `token=…` / `password=…` style assignments and bearer headers,
/// * URL userinfo,
/// * personal absolute paths, and
/// * email addresses.
pub fn sanitize_text(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut word = String::new();
    let mut after_bearer = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            flush_word(&mut output, &mut word, &mut after_bearer);
            if ch == '\r' {
                output.push('\n');
            } else if ch == '\n' || ch == '\t' || ch == ' ' {
                output.push(ch);
            }
        } else if ch.is_control() {
            // Drop other control characters so a report stays plain text.
        } else {
            word.push(ch);
        }
    }
    flush_word(&mut output, &mut word, &mut after_bearer);
    output
}

fn flush_word(output: &mut String, word: &mut String, after_bearer: &mut bool) {
    if word.is_empty() {
        return;
    }
    let cleaned = sanitize_word(word, *after_bearer);
    let lower = word.to_ascii_lowercase();
    let trimmed = lower.trim_end_matches([':', ';', ',']);
    *after_bearer = trimmed == "bearer" || trimmed == "authorization";
    output.push_str(&cleaned);
    word.clear();
}

const MAX_SANITIZE_DEPTH: usize = 8;

fn is_redaction_placeholder(token: &str) -> bool {
    matches!(token, "[REDACTED]" | "<path>" | "<email>")
}

fn contains_redaction_placeholder(token: &str) -> bool {
    token.contains("[REDACTED]") || token.contains("<path>") || token.contains("<email>")
}

fn split_leading_punctuation(word: &str) -> (&str, &str) {
    let mut start = 0;
    while start < word.len() {
        let rest = &word[start..];
        if rest.starts_with("[REDACTED]")
            || rest.starts_with("<path>")
            || rest.starts_with("<email>")
        {
            break;
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        if matches!(ch, '(' | '[' | '{' | '\'' | '"' | '<') {
            start += ch.len_utf8();
        } else {
            break;
        }
    }
    word.split_at(start)
}

fn split_trailing_punctuation(word: &str) -> (&str, &str) {
    let mut split = word.len();
    while split > 0 {
        let head = &word[..split];
        if head.ends_with("[REDACTED]") || head.ends_with("<path>") || head.ends_with("<email>") {
            break;
        }
        let ch = head.chars().next_back().unwrap_or(' ');
        if matches!(
            ch,
            '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '\'' | '"' | '>'
        ) {
            split -= ch.len_utf8();
        } else {
            break;
        }
    }
    word.split_at(split)
}

fn sanitize_word(word: &str, after_bearer: bool) -> String {
    sanitize_word_depth(word, after_bearer, 0)
}

fn sanitize_word_depth(word: &str, after_bearer: bool, depth: usize) -> String {
    let (prefix, rest) = split_leading_punctuation(word);
    let (core, suffix) = split_trailing_punctuation(rest);
    if core.is_empty() {
        return word.to_string();
    }

    if is_redaction_placeholder(core) {
        return format!("{prefix}{core}{suffix}");
    }

    if after_bearer && core.len() >= 8 && !contains_redaction_placeholder(core) {
        return format!("{prefix}[REDACTED]{suffix}");
    }
    if is_secret_token(core) {
        return format!("{prefix}[REDACTED]{suffix}");
    }

    // URLs: handle before `key=value` when the scheme `://` precedes any `=`,
    // so `https://user:pass@host/p?token=abc` redacts BOTH userinfo and query
    // parameters rather than returning early on `split_once('=')`.
    let is_url = match (core.find("://"), core.find('=')) {
        (Some(scheme_pos), Some(eq_pos)) => scheme_pos < eq_pos,
        (Some(_), None) => true,
        _ => false,
    };
    if is_url {
        let mut sanitized = redact_url_userinfo(core);
        sanitized = redact_sensitive_query(&sanitized, depth);
        return format!("{prefix}{sanitized}{suffix}");
    }

    // Absolute filesystem paths before `key=value` so paths containing `=`
    // (for example `/home/alice/dir=1/secrets.rs`) are still redacted.
    if is_absolute_path(core) {
        return format!("{prefix}<path>{suffix}");
    }

    // `key=value` assignments: redact outright for sensitive keys, and
    // recursively sanitize non-sensitive RHS values for secrets, URLs, paths,
    // and emails.
    if let Some((key, value)) = core.split_once('=') {
        if !value.is_empty() {
            if is_sensitive_key(key) {
                let (v_prefix, v_rest) = split_leading_punctuation(value);
                if !v_rest.is_empty() {
                    return format!("{prefix}{key}={v_prefix}[REDACTED]{suffix}");
                }
            } else if depth < MAX_SANITIZE_DEPTH {
                let sanitized_value = sanitize_word_depth(value, false, depth + 1);
                return format!("{prefix}{key}={sanitized_value}{suffix}");
            }
        }
    }

    if looks_like_email(core) {
        return format!("{prefix}<email>{suffix}");
    }
    format!("{prefix}{core}{suffix}")
}

fn is_secret_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    const PREFIXES: &[&str] = &[
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxr-",
        "sk-",
        "sk_live_",
        "sk_test_",
        "pk_live_",
        "npm_",
        "aiza",
        "akia",
        "asia",
        "ya29.",
    ];
    if PREFIXES.iter().any(|prefix| lower.starts_with(prefix)) {
        return true;
    }
    // JWT: three dot-separated base64url segments, always starting `eyJ`.
    if lower.starts_with("eyj") && lower.matches('.').count() == 2 && token.len() >= 40 {
        return true;
    }
    // A very long opaque token with no structure is more likely a credential
    // than prose. Requiring mixed case or a digit avoids redacting hashes and
    // ordinary long words.
    token.len() >= 48
        && token
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "-_./+=".contains(ch))
        && (token.chars().any(|ch| ch.is_ascii_digit())
            || (token.chars().any(|ch| ch.is_ascii_uppercase())
                && token.chars().any(|ch| ch.is_ascii_lowercase())))
}

fn is_sensitive_key(key: &str) -> bool {
    let key = key.trim_matches(['"', '\'', '-', '_']).to_ascii_lowercase();
    if key.is_empty() || key.len() > 48 {
        return false;
    }
    [
        "token",
        "secret",
        "password",
        "passwd",
        "api_key",
        "apikey",
        "api-key",
        "access_key",
        "private_key",
        "authorization",
        "auth",
        "credential",
        "session_key",
    ]
    .iter()
    .any(|needle| key.contains(needle))
}

fn redact_url_userinfo(value: &str) -> String {
    let Some(scheme_end) = value.find("://") else {
        return value.to_string();
    };
    let authority_start = scheme_end + 3;
    let authority_end = value[authority_start..]
        .find(['/', '?', '#'])
        .map(|offset| authority_start + offset)
        .unwrap_or(value.len());
    let authority = &value[authority_start..authority_end];
    match authority.rsplit_once('@') {
        Some((_userinfo, host)) => {
            format!(
                "{}://[REDACTED]@{host}{}",
                &value[..scheme_end],
                &value[authority_end..]
            )
        }
        None => value.to_string(),
    }
}

fn redact_sensitive_query(value: &str, depth: usize) -> String {
    let (before_frag, frag) = match value.split_once('#') {
        Some((b, f)) => (b, Some(f)),
        None => (value, None),
    };
    let sanitized_before = match before_frag.find('?') {
        Some(query_start) => {
            let (base, query) = before_frag.split_at(query_start + 1);
            format!("{base}{}", sanitize_query_params(query, depth))
        }
        None => before_frag.to_string(),
    };
    match frag {
        Some(f) => format!("{sanitized_before}#{}", sanitize_query_params(f, depth)),
        None => sanitized_before,
    }
}

fn sanitize_query_params(params: &str, depth: usize) -> String {
    params
        .split('&')
        .map(|part| match part.split_once('=') {
            Some((key, val)) if !val.is_empty() && is_sensitive_key(key) => {
                format!("{key}=[REDACTED]")
            }
            Some((key, val)) if !val.is_empty() && depth < MAX_SANITIZE_DEPTH => {
                format!("{key}={}", sanitize_word_depth(val, false, depth + 1))
            }
            _ => part.to_string(),
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn is_absolute_path(token: &str) -> bool {
    if token.starts_with("~/") {
        return true;
    }
    if token.starts_with('/') {
        let trimmed = token.trim_end_matches(['/', '.']);
        let segments = trimmed.split('/').filter(|part| !part.is_empty()).count();
        let known_personal = [
            "/home/",
            "/Users/",
            "/root/",
            "/tmp/",
            "/private/",
            "/var/folders/",
        ]
        .iter()
        .any(|prefix| token.starts_with(prefix));
        return known_personal || segments >= 2;
    }
    // Windows drive path.
    let bytes = token.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn looks_like_email(token: &str) -> bool {
    let Some((local, domain)) = token.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains('/')
}

pub(crate) fn clamp_chars(input: &str, max: usize) -> String {
    if input.chars().count() <= max {
        return input.to_string();
    }
    let mut out: String = input.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_is_bounded_and_counts_drops() {
        let buffer = DiagnosticBuffer::new(8);
        for index in 0..10_000 {
            buffer.record(
                DiagnosticEventKind::ToolCall,
                Some("running"),
                format!("tool-{index} x"),
            );
        }
        let snapshot = buffer.snapshot();
        assert_eq!(snapshot.events.len(), 8);
        assert_eq!(snapshot.total, 10_000);
        assert_eq!(snapshot.dropped, 9_992);
        assert_eq!(snapshot.events.last().unwrap().seq, 10_000);
        assert!(buffer.len() <= 8);
    }

    #[test]
    fn event_detail_is_clamped() {
        let buffer = DiagnosticBuffer::new(4);
        buffer.record(
            DiagnosticEventKind::Error,
            None,
            "x".repeat(MAX_EVENT_DETAIL_CHARS * 4),
        );
        let event = buffer.snapshot().events.pop().unwrap();
        assert_eq!(event.detail.chars().count(), MAX_EVENT_DETAIL_CHARS);
    }

    #[test]
    fn sanitizer_redacts_credentials_paths_and_email() {
        let text = "token=ghp_abcdefghijklmnopqrstuvwxyz0123456789 \
                    Authorization: Bearer abcdefghijklmnop \
                    key sk-proj-abcdefghijklmnopqrstuvwxyz \
                    /home/alice/private/project/src/main.rs \
                    C:\\Users\\alice\\secret.txt alice@example.com";
        let clean = sanitize_text(text);
        assert!(!clean.contains("ghp_abcdefghijklmnop"));
        assert!(!clean.contains("abcdefghijklmnop"));
        assert!(!clean.contains("sk-proj"));
        assert!(!clean.contains("/home/alice"));
        assert!(!clean.contains("C:\\Users"));
        assert!(!clean.contains("alice@example.com"));
        assert!(clean.contains("[REDACTED]"));
        assert!(clean.contains("<path>"));
        assert!(clean.contains("<email>"));
        assert_eq!(clean, sanitize_text(text), "sanitization is deterministic");
    }

    #[test]
    fn fingerprint_is_stable_and_ignores_timing() {
        let context = DiagnosticContext {
            role: Some("free".into()),
            harness: Some("morpheus".into()),
            model: Some("model-x".into()),
            provider: Some("ollama".into()),
            phase: Some("idle".into()),
            worker_state: Some("idle".into()),
            uptime_ms: 100,
            ..Default::default()
        };
        let local = DiagnosticBuffer::new(8);
        local.record_error("provider", Some("turn"), "connection reset");
        let snapshot = local.snapshot();
        let first = build_report_with_snapshot(
            IssueKind::Bug,
            "it crashes",
            context.clone(),
            snapshot.clone(),
        );
        let mut later = context;
        later.uptime_ms = 999_999;
        later.phase = Some("streaming".into());
        let second = build_report_with_snapshot(IssueKind::Bug, "it crashes too", later, snapshot);
        assert_eq!(first.fingerprint, second.fingerprint);
        assert_eq!(first.fingerprint.len(), 64);
    }

    #[test]
    fn issue_body_is_bounded_and_machine_readable() {
        let local = DiagnosticBuffer::new(MAX_DIAGNOSTIC_EVENTS);
        for index in 0..5_000 {
            local.record_error(
                "tool",
                Some("running"),
                format!("event {index} /home/alice/x ghp_abcdefghijklmnop"),
            );
        }
        let report = build_report_with_snapshot(
            IssueKind::GitIssue,
            "line one\nline two",
            DiagnosticContext {
                harness: Some("morpheus".into()),
                ..Default::default()
            },
            local.snapshot(),
        );
        let draft = report.issue_draft("ARelaxedScholar/morpheus", "public");
        assert!(draft.body.len() <= MAX_ISSUE_BODY_BYTES);
        assert!(draft
            .body
            .starts_with("<!-- morpheus-diagnostic/v1 fingerprint="));
        assert!(draft
            .body
            .contains("\"schema\": \"morpheus-diagnostic/v1\""));
        assert!(!draft.body.contains("/home/alice"));
        assert!(!draft.body.contains("ghp_abcdefghijklmnop"));
        assert_eq!(draft.title, "[issue] line one");
        assert_eq!(report.events.len(), MAX_DIAGNOSTIC_EVENTS);
    }

    #[test]
    fn payload_digest_covers_title_and_body() {
        let a = payload_digest("title", "body");
        assert_eq!(a, payload_digest("title", "body"));
        assert_ne!(a, payload_digest("title", "body "));
        assert_ne!(a, payload_digest("Title", "body"));
    }

    #[test]
    fn sanitize_text_redacts_unsloth_tokens() {
        let text = "Unsloth auth failed with sk-unsloth-abc1234567890xyz and UNSLOTH_STUDIO_AUTH_TOKEN=secretvalue123";
        let clean = sanitize_text(text);
        assert!(!clean.contains("sk-unsloth-abc1234567890xyz"));
        assert!(!clean.contains("secretvalue123"));
        assert!(clean.contains("[REDACTED]"));
    }

    #[test]
    fn sanitize_text_redacts_url_userinfo_and_query_secrets_together() {
        let url = "https://user:pass123@example.com/p?token=abc123456";
        let clean = sanitize_text(url);
        assert_eq!(clean, "https://[REDACTED]@example.com/p?token=[REDACTED]");
        assert!(!clean.contains("user:pass123"));
        assert!(!clean.contains("abc123456"));

        let multi = "endpoint=https://admin:s3cr3t@api.example.com/v1?gh=ghp_1234567890abcdefghijklmnopQRSTUV&email=alice@example.com#access_token=xyz999";
        let clean_multi = sanitize_text(multi);
        assert!(!clean_multi.contains("admin:s3cr3t"));
        assert!(!clean_multi.contains("ghp_1234567890"));
        assert!(!clean_multi.contains("alice@example.com"));
        assert!(!clean_multi.contains("xyz999"));
        assert_eq!(
            clean_multi,
            "endpoint=https://[REDACTED]@api.example.com/v1?gh=[REDACTED]&email=<email>#access_token=[REDACTED]"
        );
    }

    #[test]
    fn sanitize_text_recursively_sanitizes_key_value_rhs_secrets_paths_and_emails() {
        let input = "gh=ghp_1234567890abcdefghijklmnopQRSTUV \
                     oai=sk-proj-OpenAiSecretKey1234567890ABCDEF \
                     aws=AKIAIOSFODNN7EXAMPLE \
                     path1=/home/alice/private-repo/secrets.rs \
                     contact=alice@example.com \
                     quoted=\"/Users/bob/project/key.pem\"";
        let clean = sanitize_text(input);
        assert!(!clean.contains("ghp_1234567890"));
        assert!(!clean.contains("sk-proj-OpenAiSecretKey"));
        assert!(!clean.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!clean.contains("/home/alice"));
        assert!(!clean.contains("alice@example.com"));
        assert!(!clean.contains("/Users/bob"));
        assert_eq!(
            clean,
            "gh=[REDACTED] oai=[REDACTED] aws=[REDACTED] path1=<path> contact=<email> quoted=\"<path>\""
        );

        // Paths containing '=' must still be redacted as paths.
        assert_eq!(sanitize_text("/home/alice/dir=1/secrets.rs"), "<path>");
    }

    #[test]
    fn sanitize_text_is_strictly_idempotent() {
        let cases = [
            "Authorization: Bearer tok_supersecret999999",
            "Authorization: Bearer tok_supersecret999999.",
            "Authorization: Bearer \"tok_supersecret999999\"",
            "Authorization: Bearer auth=1",
            "Authorization: Bearer a=ghp_1",
            "Authorization: Bearer a=/a/b",
            "Authorization: Bearer a=b@c.d",
            "Authorization: Bearer a://b@c",
            "token=secretvalue123",
            "token=\"secretvalue123\"",
            "token=[REDACTED]",
            "https://user:pass123@example.com/p?token=abc123456",
            "https://user:pass123@example.com/p?token=abc123456.",
            "gh=ghp_1234567890abcdefghijklmnopQRSTUV oai=sk-proj-OpenAiSecretKey1234567890ABCDEF aws=AKIAIOSFODNN7EXAMPLE path1=/home/alice/private-repo/secrets.rs",
            "contact=alice@example.com (alice@example.com) </home/alice/x>",
            "([REDACTED]) [REDACTED] <path> <email>",
        ];

        for input in cases {
            let once = sanitize_text(input);
            let twice = sanitize_text(&once);
            let thrice = sanitize_text(&twice);
            assert_eq!(
                once, twice,
                "sanitize_text is not idempotent on {input:?}: once={once:?}, twice={twice:?}"
            );
            assert_eq!(twice, thrice);
        }

        assert_eq!(
            sanitize_text(&sanitize_text(
                "Authorization: Bearer tok_supersecret999999"
            )),
            "Authorization: Bearer [REDACTED]"
        );
    }
}
