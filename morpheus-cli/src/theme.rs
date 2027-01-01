//! Unified Morpheus chrome.
//!
//! One restrained ANSI palette for every surface, regardless of which harness
//! is running underneath. Colours are semantic: teal/cyan is Morpheus chrome,
//! green is Verified/Marked, amber is Pending/NativeCli, red is Refused/Failed,
//! and dim is metadata. `NO_COLOR`, `--no-color`, `--json` and a non-TTY stdout
//! all disable styling.

use morpheus_core::{AdapterTier, MarkState, ModelTier, PolicyAxes, RefusalReason};
use morpheus_runtime::ledger::refusal_reason_str;
use morpheus_runtime::profiles::{prompt_section_names, toolset_names};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fmt::Display;
use std::io::IsTerminal;

const CARD_WIDTH: usize = 80;

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const AMBER: &str = "\x1b[33m";
const CYAN: &str = "\x1b[36m";
const TEAL: &str = "\x1b[96m";

/// Semantic tone for a value or table cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Plain,
    Dim,
    Chrome,
    Verified,
    Pending,
    Refused,
}

/// A styled table cell. Width is measured on the plain text only.
#[derive(Debug, Clone)]
pub struct Cell {
    pub text: String,
    pub tone: Tone,
}

impl Cell {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            tone: Tone::Plain,
        }
    }

    pub fn toned(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: text.into(),
            tone,
        }
    }

    pub fn dim(text: impl Into<String>) -> Self {
        Self::toned(text, Tone::Dim)
    }
}

/// One row of a card: a short label and a (possibly long) value.
#[derive(Debug, Clone)]
pub struct CardRow {
    pub label: String,
    pub value: String,
    pub tone: Tone,
}

impl CardRow {
    pub fn new(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            tone: Tone::Plain,
        }
    }

    pub fn toned(label: impl Into<String>, value: impl Into<String>, tone: Tone) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            tone,
        }
    }
}

/// The theme. `enabled == false` renders exactly the same text with no escapes.
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    enabled: bool,
}

impl Theme {
    /// Respect `NO_COLOR`, `--no-color`, and whether stdout is a terminal.
    pub fn detect(no_color: bool) -> Self {
        let env_no_color = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
        let term_dumb = std::env::var_os("TERM").is_some_and(|value| value == "dumb");
        Self {
            enabled: !no_color && !env_no_color && !term_dumb && std::io::stdout().is_terminal(),
        }
    }

    pub fn plain() -> Self {
        Self { enabled: false }
    }

    pub fn enabled(self) -> bool {
        self.enabled
    }

    fn paint(self, code: &str, text: impl Display) -> String {
        if self.enabled {
            format!("{code}{text}{RESET}")
        } else {
            text.to_string()
        }
    }

    pub fn bold(self, text: impl Display) -> String {
        self.paint(BOLD, text)
    }

    pub fn dim(self, text: impl Display) -> String {
        self.paint(DIM, text)
    }

    pub fn red(self, text: impl Display) -> String {
        self.paint(RED, text)
    }

    pub fn green(self, text: impl Display) -> String {
        self.paint(GREEN, text)
    }

    pub fn amber(self, text: impl Display) -> String {
        self.paint(AMBER, text)
    }

    pub fn cyan(self, text: impl Display) -> String {
        self.paint(CYAN, text)
    }

    pub fn teal(self, text: impl Display) -> String {
        self.paint(TEAL, text)
    }

    pub fn tone(self, tone: Tone, text: impl Display) -> String {
        match tone {
            Tone::Plain => text.to_string(),
            Tone::Dim => self.dim(text),
            Tone::Chrome => self.teal(text),
            Tone::Verified => self.green(text),
            Tone::Pending => self.amber(text),
            Tone::Refused => self.red(text),
        }
    }

    /// A section header, always the same width so screens line up.
    pub fn section(self, title: &str) -> String {
        let prefix = format!("── {title} ");
        let fill = CARD_WIDTH.saturating_sub(prefix.chars().count());
        format!("{}{}", self.dim(prefix), self.dim("─".repeat(fill)))
    }
}

/// Label used in the chrome for a Mark state.
pub fn mark_label(state: MarkState) -> &'static str {
    match state {
        MarkState::Marked => "Marked",
        MarkState::Pending => "Pending",
        MarkState::VerificationFailed => "Failed",
    }
}

pub fn adapter_tier_label(tier: AdapterTier) -> &'static str {
    match tier {
        AdapterTier::WireOverlay => "wire_overlay",
        AdapterTier::NativeCli => "native_cli",
    }
}

/// Display name for a harness in the unified chrome. The built-in loop is
/// called out explicitly because it needs zero external installs.
pub fn harness_display(name: &str) -> String {
    if name == "morpheus" || name == "builtin" {
        "morpheus (built-in)".to_string()
    } else {
        name.to_string()
    }
}

pub fn model_tier_label(tier: ModelTier) -> &'static str {
    match tier {
        ModelTier::Lower => "lower",
        ModelTier::Frontier => "frontier",
    }
}

pub fn mark_tone(state: MarkState) -> Tone {
    match state {
        MarkState::Marked => Tone::Verified,
        MarkState::Pending => Tone::Pending,
        MarkState::VerificationFailed => Tone::Refused,
    }
}

/// Abbreviate a SHA-256 for inline metadata; cards may still show it in full.
pub fn short_hash(hash: &str) -> String {
    let hash = hash.strip_prefix("sha256:").unwrap_or(hash);
    if hash.chars().count() <= 22 {
        hash.to_string()
    } else {
        let start: String = hash.chars().take(12).collect();
        let end: String = hash
            .chars()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("{start}…{end}")
    }
}

// ---------------------------------------------------------------------------
// Ribbon
// ---------------------------------------------------------------------------

/// Inputs for the one-line status ribbon.
pub struct Ribbon<'a> {
    pub role: &'a str,
    pub harness: &'a str,
    pub adapter_tier: AdapterTier,
    pub model: &'a str,
    pub model_tier: ModelTier,
    pub policy: PolicyAxes,
    pub mark: MarkState,
    pub tab: &'a str,
}

/// `[MORPHEUS] role · harness (tier) · model (tier) · policy · mark`.
pub fn render_ribbon(theme: &Theme, ribbon: &Ribbon<'_>) -> String {
    let separator = theme.dim(" · ");

    let mut tools = toolset_names(ribbon.policy.toolsets);
    let tools_text = if tools.len() > 4 {
        let extra = tools.len() - 4;
        tools.truncate(4);
        format!("{},+{extra}", tools.join(","))
    } else {
        tools.join(",")
    };
    let mut sections = prompt_section_names(ribbon.policy.prompt_sections);
    let sections_text = if sections.len() > 3 {
        let extra = sections.len() - 3;
        sections.truncate(3);
        format!("{},+{extra}", sections.join(","))
    } else {
        sections.join(",")
    };

    let policy = format!(
        "{} {} {} {} {} {}",
        theme.dim("freehand"),
        theme.cyan(freehand_label(ribbon.policy.freehand)),
        theme.dim("receipts"),
        theme.cyan(receipts_label(ribbon.policy.receipts)),
        theme.dim("edg"),
        theme.cyan(edg_label(ribbon.policy.edg)),
    );
    let secondary = format!(
        "{} {} {} {}",
        theme.dim("meter"),
        theme.cyan(budget_label(ribbon.policy.budget_meter)),
        theme.dim("tools"),
        if tools_text.is_empty() {
            theme.dim("none")
        } else {
            theme.cyan(tools_text)
        },
    );
    let sections = format!(
        "{} {}",
        theme.dim("sections"),
        if sections_text.is_empty() {
            theme.dim("none")
        } else {
            theme.cyan(sections_text)
        },
    );

    let adapter_tone = match ribbon.adapter_tier {
        AdapterTier::WireOverlay => Tone::Chrome,
        AdapterTier::NativeCli => Tone::Pending,
    };
    let model_tone = match ribbon.model_tier {
        ModelTier::Frontier => Tone::Chrome,
        ModelTier::Lower => Tone::Pending,
    };

    [
        format!(
            "{} {}",
            theme.bold(theme.teal("[MORPHEUS]")),
            theme.bold(ribbon.role)
        ),
        format!(
            "{} ({})",
            theme.cyan(ribbon.harness),
            theme.tone(adapter_tone, adapter_tier_label(ribbon.adapter_tier))
        ),
        format!(
            "{} ({})",
            theme.bold(ribbon.model),
            theme.tone(model_tone, model_tier_label(ribbon.model_tier))
        ),
        format!("{} {policy} {secondary} {sections}", theme.dim("policy")),
        format!(
            "{} {}",
            theme.dim("mark"),
            theme.tone(mark_tone(ribbon.mark), mark_label(ribbon.mark))
        ),
        format!("{} {}", theme.dim("tab"), theme.dim(ribbon.tab)),
    ]
    .join(&separator)
}

// ---------------------------------------------------------------------------
// Compact pane chrome
// ---------------------------------------------------------------------------

/// One calm status line for the interactive pane:
/// `morpheus · implementer · reasonix · deepseek-v4.1-pro · Pending`.
pub fn render_status_line(
    theme: &Theme,
    role: &str,
    harness: &str,
    model: &str,
    mark: MarkState,
) -> String {
    [
        theme.teal("morpheus"),
        role.to_string(),
        harness.to_string(),
        model.to_string(),
        theme.tone(mark_tone(mark), mark_label(mark)),
    ]
    .join(&theme.dim(" · "))
}

/// Compact usage/duration statistics parsed from a harness' final JSON result.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunStats {
    pub duration_ms: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub input_accounting: morpheus_runtime::InputTokenAccounting,
}

impl RunStats {
    pub fn is_empty(&self) -> bool {
        self.duration_ms.is_none()
            && self.input_tokens.is_none()
            && self.output_tokens.is_none()
            && self.cache_read_input_tokens.is_none()
            && self.cache_creation_input_tokens.is_none()
    }

    /// Token totals reported by a harness that does not send cache stats.
    #[cfg(test)]
    #[allow(dead_code)]
    pub fn with_tokens(input_tokens: u64, output_tokens: u64) -> Self {
        Self {
            duration_ms: None,
            input_tokens: Some(input_tokens),
            output_tokens: Some(output_tokens),
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            input_accounting: morpheus_runtime::InputTokenAccounting::CacheInclusive,
        }
    }

    /// Token totals with explicit prompt-cache counts and provider accounting semantics.
    pub fn with_usage(
        input_tokens: u64,
        output_tokens: u64,
        cache_read_input_tokens: u64,
        cache_creation_input_tokens: u64,
        input_accounting: morpheus_runtime::InputTokenAccounting,
    ) -> Self {
        Self {
            duration_ms: None,
            input_tokens: Some(input_tokens),
            output_tokens: Some(output_tokens),
            cache_read_input_tokens: (cache_read_input_tokens > 0)
                .then_some(cache_read_input_tokens),
            cache_creation_input_tokens: (cache_creation_input_tokens > 0)
                .then_some(cache_creation_input_tokens),
            input_accounting,
        }
    }

    pub fn effective_input_tokens(&self) -> Option<u64> {
        if self.input_tokens.is_none()
            && self.cache_read_input_tokens.is_none()
            && self.cache_creation_input_tokens.is_none()
        {
            return None;
        }
        let input = self.input_tokens.unwrap_or(0);
        let cached = self.cache_read_input_tokens.unwrap_or(0);
        let cw = self.cache_creation_input_tokens.unwrap_or(0);
        let totals = morpheus_runtime::TokenTotals {
            input_tokens: input,
            output_tokens: self.output_tokens.unwrap_or(0),
            cached_input_tokens: cached,
            cache_creation_input_tokens: cw,
        };
        Some(totals.effective_input_with(self.input_accounting))
    }

    /// Share of input tokens served from the prompt cache, 0–100.
    pub fn cached_percent(&self) -> Option<u64> {
        let cached = self.cache_read_input_tokens?;
        if cached == 0 {
            return None;
        }
        let denom = self.effective_input_tokens()?;
        if denom == 0 {
            return None;
        }
        let percent = ((cached as u128) * 100 + (denom as u128) / 2) / (denom as u128);
        Some(percent.min(100) as u64)
    }
}

/// Parse the final `result` document emitted by
/// `reasonix -p --output-format json`:
///
/// ```json
/// {"type":"result","result":"...","duration_ms":2213,
///  "usage":{"input_tokens":7319,"output_tokens":3,
///           "cache_read_input_tokens":7026}}
/// ```
///
/// Compatible harnesses that emit usage in a `result` event are handled the
/// same way. Returns only the compact numbers, never the raw JSON.
#[cfg(test)]
pub fn parse_run_stats(raw: &str) -> Option<RunStats> {
    parse_run_stats_for_harness("", raw)
}

/// Parse final `result` usage statistics using the harness's explicit input
/// token accounting semantics (e.g. `claude` uses `UncachedOnly`).
///
/// For `opencode` JSONL streams that emit per-step `step_finish` envelopes
/// (`part.tokens.{input, output, reasoning, cache.{read, write}}`), sums usage
/// across every step in the turn.
pub fn parse_run_stats_for_harness(harness: &str, raw: &str) -> Option<RunStats> {
    let harness_known = !harness.trim().is_empty();
    let default_accounting = morpheus_runtime::input_accounting_for_harness(harness);
    // Scan backwards: the `result` event is normally the last line, so this
    // parses one or two lines instead of the whole multi-megabyte stream.
    // Meanwhile accumulate any `opencode` `step_finish` per-step token blocks.
    let mut fallback = None;
    let mut step_finish_count = 0usize;
    let mut step_input: u64 = 0;
    let mut step_output: u64 = 0;
    let mut step_cache_read: u64 = 0;
    let mut step_cache_write: u64 = 0;

    for line in raw.lines().rev() {
        let line = line.trim();
        if line.is_empty() || !line.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(object) = value.as_object() else {
            continue;
        };
        let kind = object.get("type").and_then(Value::as_str);
        if kind == Some("step_finish") {
            if let Some(tokens) = object
                .get("part")
                .and_then(|p| p.get("tokens"))
                .and_then(Value::as_object)
            {
                let input = tokens.get("input").and_then(Value::as_u64).unwrap_or(0);
                let output = tokens.get("output").and_then(Value::as_u64).unwrap_or(0);
                let reasoning = tokens.get("reasoning").and_then(Value::as_u64).unwrap_or(0);
                let cache = tokens.get("cache").and_then(Value::as_object);
                let cache_read = cache
                    .and_then(|c| c.get("read"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cache_write = cache
                    .and_then(|c| c.get("write"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if input > 0 || output > 0 || reasoning > 0 || cache_read > 0 || cache_write > 0 {
                    step_finish_count += 1;
                    step_input = step_input.saturating_add(input);
                    step_output = step_output.saturating_add(output).saturating_add(reasoning);
                    step_cache_read = step_cache_read.saturating_add(cache_read);
                    step_cache_write = step_cache_write.saturating_add(cache_write);
                }
            }
            continue;
        }
        let Some(stats) = stats_from_object(object, default_accounting, harness_known) else {
            continue;
        };
        if kind == Some("result") {
            return Some(stats);
        }
        if fallback.is_none() {
            fallback = Some(stats);
        }
    }
    if step_finish_count > 0 {
        return Some(RunStats {
            duration_ms: None,
            input_tokens: Some(step_input),
            output_tokens: Some(step_output),
            cache_read_input_tokens: (step_cache_read > 0).then_some(step_cache_read),
            cache_creation_input_tokens: (step_cache_write > 0).then_some(step_cache_write),
            input_accounting: morpheus_runtime::InputTokenAccounting::UncachedOnly,
        });
    }
    fallback
}

fn stats_from_object(
    object: &Map<String, Value>,
    default_accounting: morpheus_runtime::InputTokenAccounting,
    harness_known: bool,
) -> Option<RunStats> {
    let usage = object.get("usage").and_then(Value::as_object);
    let has_anthropic_cache_creation = usage
        .map(|u| u.contains_key("cache_creation_input_tokens"))
        .unwrap_or(false);
    let input_accounting = if !harness_known && has_anthropic_cache_creation {
        morpheus_runtime::InputTokenAccounting::UncachedOnly
    } else {
        default_accounting
    };
    let stats = RunStats {
        duration_ms: object.get("duration_ms").and_then(Value::as_u64),
        input_tokens: usage
            .and_then(|usage| usage.get("input_tokens"))
            .and_then(Value::as_u64),
        output_tokens: usage
            .and_then(|usage| usage.get("output_tokens"))
            .and_then(Value::as_u64),
        cache_read_input_tokens: usage
            .and_then(|usage| {
                usage
                    .get("cache_read_input_tokens")
                    .or_else(|| usage.get("cached_input_tokens"))
                    .or_else(|| usage.get("cache_read_tokens"))
            })
            .and_then(Value::as_u64),
        cache_creation_input_tokens: usage
            .and_then(|usage| usage.get("cache_creation_input_tokens"))
            .and_then(Value::as_u64),
        input_accounting,
    };
    if stats.is_empty() {
        None
    } else {
        Some(stats)
    }
}

/// Inputs for the one muted footer line under a turn.
pub struct RunFooter<'a> {
    /// `ok` or `exit <code>`.
    pub status: &'a str,
    pub duration_ms: Option<u64>,
    pub stats: Option<RunStats>,
    /// Ledger sequence of the turn's last row.
    pub seq: Option<u64>,
}

/// `ok · 2.2s · 7,319 in (96% cached) · 3 out · seq 2`.
pub fn render_run_footer(theme: &Theme, footer: &RunFooter<'_>) -> String {
    let status_tone = if footer.status == "ok" {
        Tone::Verified
    } else {
        Tone::Refused
    };
    let mut parts: Vec<String> = vec![theme.tone(status_tone, footer.status)];
    if let Some(ms) = footer.duration_ms {
        parts.push(theme.dim(format_duration(ms)));
    }
    if let Some(stats) = footer.stats {
        if let Some(input) = stats.effective_input_tokens() {
            let mut segment = format!("{} in", format_count(input));
            if stats.cache_read_input_tokens.unwrap_or(0) > 0 {
                if let Some(percent) = stats.cached_percent() {
                    segment.push_str(&format!(" ({percent}% cached)"));
                }
            }
            parts.push(theme.dim(segment));
        }
        if let Some(output) = stats.output_tokens {
            parts.push(theme.dim(format!("{} out", format_count(output))));
        }
    }
    if let Some(seq) = footer.seq {
        parts.push(theme.dim(format!("seq {seq}")));
    }
    parts.join(&theme.dim(" · "))
}

/// Human exit label. Never `exit Some(0)`.
pub fn exit_label(code: Option<i32>) -> String {
    match code {
        Some(0) => "ok".to_string(),
        Some(code) => format!("exit {code}"),
        None => "exit ?".to_string(),
    }
}

fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn format_duration(ms: u64) -> String {
    if ms >= 10_000 {
        format!("{:.0}s", ms as f64 / 1000.0)
    } else if ms >= 1000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

fn freehand_label(mode: morpheus_core::FreehandMode) -> &'static str {
    match mode {
        morpheus_core::FreehandMode::Off => "off",
        morpheus_core::FreehandMode::On => "on",
    }
}

fn receipts_label(mode: morpheus_core::ReceiptsMode) -> &'static str {
    match mode {
        morpheus_core::ReceiptsMode::Full => "full",
        morpheus_core::ReceiptsMode::Handle => "handle",
    }
}

fn edg_label(mode: morpheus_core::EdgMode) -> &'static str {
    match mode {
        morpheus_core::EdgMode::Off => "off",
        morpheus_core::EdgMode::GdrCcs => "gdr_ccs",
    }
}

fn budget_label(mode: morpheus_core::BudgetMeterMode) -> &'static str {
    match mode {
        morpheus_core::BudgetMeterMode::Off => "off",
        morpheus_core::BudgetMeterMode::Visible => "visible",
    }
}

// ---------------------------------------------------------------------------
// Cards and tables
// ---------------------------------------------------------------------------

/// A bordered card with a coloured title.
pub fn render_card(theme: &Theme, title: &str, tone: Tone, rows: &[CardRow]) -> String {
    let title_max = CARD_WIDTH.saturating_sub(6);
    let title = truncate_plain(title, title_max);
    let title_width = title.chars().count();
    let fill = CARD_WIDTH.saturating_sub(5 + title_width);

    let mut lines = Vec::new();
    lines.push(format!(
        "{}{}{}{}",
        theme.dim("┌─ "),
        theme.tone(tone, theme.bold(&title)),
        theme.dim(format!(" {}", "─".repeat(fill))),
        theme.dim("┐"),
    ));

    let label_width = rows
        .iter()
        .map(|row| row.label.chars().count())
        .max()
        .unwrap_or(0)
        .saturating_add(2)
        .clamp(8, 16);
    let value_width = CARD_WIDTH.saturating_sub(4 + label_width);

    for row in rows {
        let wrapped = wrap_text(&row.value, value_width);
        let mut first = true;
        for chunk in wrapped {
            let label = if first { &row.label } else { "" };
            let label_padding = label_width.saturating_sub(label.chars().count());
            let value_padding = value_width.saturating_sub(chunk.chars().count());
            let painted_value = theme.tone(row.tone, &chunk);
            let label_text = format!("{}{}", theme.dim(label), " ".repeat(label_padding));
            lines.push(format!(
                "{} {}{}{} {}",
                theme.dim("│"),
                label_text,
                painted_value,
                " ".repeat(value_padding),
                theme.dim("│"),
            ));
            first = false;
        }
    }

    lines.push(format!(
        "{}{}{}",
        theme.dim("└"),
        theme.dim("─".repeat(CARD_WIDTH - 2)),
        theme.dim("┘"),
    ));
    lines.join("\n")
}

/// A crisp typed refusal, with the exact reason and an actionable hint.
pub fn render_refusal_card(
    theme: &Theme,
    reason: RefusalReason,
    detail: &str,
    ledger: Option<(u64, &str)>,
) -> String {
    let code = refusal_reason_str(reason);
    let mut rows = vec![
        CardRow::new("reason", code),
        CardRow::new("detail", detail),
        CardRow::new("why", refusal_explanation(reason)),
        CardRow::toned("hint", refusal_hint(reason), Tone::Pending),
    ];
    if let Some((seq, hash)) = ledger {
        rows.push(CardRow::toned("ledger", format!("seq {seq}"), Tone::Dim));
        rows.push(CardRow::toned("row_sha256", hash.to_string(), Tone::Dim));
    }
    render_card(theme, &format!("REFUSED · {code}"), Tone::Refused, &rows)
}

/// The deterministic Mark badge.
pub struct MarkCard<'a> {
    pub task_id: &'a str,
    pub claim: &'a str,
    pub verifier: &'a str,
    pub artifact_ref: &'a str,
    pub artifact_sha256: &'a str,
    pub status: MarkState,
    pub ledger: Option<(u64, &'a str)>,
}

pub fn render_mark_card(theme: &Theme, card: &MarkCard<'_>) -> String {
    let (title, status_text, tone) = match card.status {
        MarkState::Marked => ("MARK · Verified", "Verified", Tone::Verified),
        MarkState::VerificationFailed => ("MARK · Failed", "Failed", Tone::Refused),
        MarkState::Pending => ("MARK · Pending", "Pending", Tone::Pending),
    };
    let sha = if card.artifact_sha256.is_empty() {
        "—".to_string()
    } else {
        card.artifact_sha256.to_string()
    };
    let mut rows = vec![
        CardRow::new("task", card.task_id),
        CardRow::new("claim", card.claim),
        CardRow::new("verifier", card.verifier),
        CardRow::new("artifact", card.artifact_ref),
        CardRow::toned("sha256", sha, Tone::Dim),
        CardRow::toned("status", status_text, tone),
    ];
    if let Some((seq, hash)) = card.ledger {
        rows.push(CardRow::toned(
            "ledger",
            format!("seq {seq} · sha256:{}", short_hash(hash)),
            Tone::Dim,
        ));
    }
    render_card(theme, title, tone, &rows)
}

/// A plain, aligned table with dim headers and per-cell semantic tones.
pub fn render_table(theme: &Theme, headers: &[&str], rows: &[Vec<Cell>]) -> String {
    let columns = headers.len();
    let mut widths = vec![0usize; columns];
    for (index, header) in headers.iter().enumerate() {
        widths[index] = header.chars().count();
    }
    for row in rows {
        for (index, cell) in row.iter().take(columns).enumerate() {
            widths[index] = widths[index].max(cell.text.chars().count());
        }
    }

    let mut lines = Vec::new();
    let header_line = headers
        .iter()
        .enumerate()
        .map(|(index, header)| pad_plain(header, widths[index]))
        .collect::<Vec<_>>()
        .join("  ");
    lines.push(theme.dim(header_line.trim_end()));
    let separator = widths
        .iter()
        .map(|width| "─".repeat(*width))
        .collect::<Vec<_>>()
        .join("  ");
    lines.push(theme.dim(separator.trim_end()));

    for row in rows {
        let cells = (0..columns)
            .map(|index| {
                let cell = row.get(index);
                match cell {
                    Some(cell) => {
                        let padding = widths[index].saturating_sub(cell.text.chars().count());
                        format!(
                            "{}{}",
                            theme.tone(cell.tone, &cell.text),
                            " ".repeat(padding)
                        )
                    }
                    None => " ".repeat(widths[index]),
                }
            })
            .collect::<Vec<_>>()
            .join("  ");
        lines.push(cells.trim_end().to_string());
    }
    lines.join("\n")
}

fn pad_plain(text: &str, width: usize) -> String {
    format!(
        "{text}{}",
        " ".repeat(width.saturating_sub(text.chars().count()))
    )
}

fn truncate_plain(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_string();
    }
    let mut out: String = text.chars().take(width.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Word-wrap text to `width` columns, preserving explicit newlines.
fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        if paragraph.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        for word in paragraph.split_whitespace() {
            let word_len = word.chars().count();
            if current.is_empty() {
                if word_len > width {
                    let mut chunk = String::new();
                    for ch in word.chars() {
                        if chunk.chars().count() == width {
                            lines.push(std::mem::take(&mut chunk));
                        }
                        chunk.push(ch);
                    }
                    current = chunk;
                } else {
                    current.push_str(word);
                }
            } else if current.chars().count() + 1 + word_len <= width {
                current.push(' ');
                current.push_str(word);
            } else {
                lines.push(std::mem::take(&mut current));
                current.push_str(word);
            }
        }
        if !current.is_empty() {
            lines.push(current);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

// ---------------------------------------------------------------------------
// Refusal explanations (presentation only; the reason is always typed by core)
// ---------------------------------------------------------------------------

fn refusal_explanation(reason: RefusalReason) -> &'static str {
    match reason {
        RefusalReason::BelowTierCrossover => {
            "freehand is only admissible above the capability crossover, and this route is lower tier."
        }
        RefusalReason::ToolsetNotGranted => {
            "the request asked for a toolset that the narrowed grant withholds."
        }
        RefusalReason::PromptSectionNotGranted => {
            "the request asked for a prompt section that the narrowed grant withholds."
        }
        RefusalReason::UnboundReceipt => {
            "handle receipts need a bound, verifiable handle to name the elided payload."
        }
        RefusalReason::StalePolicy => {
            "the policy snapshot epoch no longer matches the workspace epoch."
        }
        RefusalReason::UnknownHarness => "the harness is not in the Morpheus adapter registry.",
        RefusalReason::UnsupportedAdapterAxis => {
            "the bound adapter cannot enforce that axis natively without transport interception."
        }
        RefusalReason::MalformedBarricadeArtifact => {
            "the barricaded role emitted prose or schema drift instead of a structured artifact."
        }
    }
}

pub(crate) fn refusal_hint(reason: RefusalReason) -> &'static str {
    match reason {
        RefusalReason::BelowTierCrossover => {
            "route to a frontier model (--tier frontier) or set --freehand off."
        }
        RefusalReason::ToolsetNotGranted | RefusalReason::PromptSectionNotGranted => {
            "drop the axis, or extend it in the role's profile."
        }
        RefusalReason::UnboundReceipt => "bind a handle first, or use --receipts full.",
        RefusalReason::StalePolicy => "reopen the pane, then retry.",
        RefusalReason::UnknownHarness => "run `morpheus status` to see every known harness.",
        RefusalReason::UnsupportedAdapterAxis => {
            "drop the axis (e.g. /freehand off), or use the built-in morpheus harness."
        }
        RefusalReason::MalformedBarricadeArtifact => {
            "return only schema-valid JSON for the role's artifact schema."
        }
    }
}

// ---------------------------------------------------------------------------
// Harness output normalization
// ---------------------------------------------------------------------------

enum Piece {
    Text(String),
    Delta(String),
    Tool(String),
    Final(String),
    StructuredFinal(String),
}

/// True when a `result` envelope reports an execution or schema failure, either
/// via `is_error: true` or a non-`"success"` `subtype` (such as
/// `error_during_execution` or `error_max_structured_output_retries`).
fn result_envelope_is_error(object: &Map<String, Value>) -> bool {
    object.get("is_error").and_then(Value::as_bool) == Some(true)
        || object
            .get("subtype")
            .and_then(Value::as_str)
            .is_some_and(|sub| sub != "success")
}

/// Extract canonical JSON from a Claude `stream-json` `result` envelope's
/// `structured_output` field when the envelope succeeded and the value is a
/// non-null JSON object or array.
fn structured_output_json(object: &Map<String, Value>) -> Option<String> {
    if result_envelope_is_error(object) {
        return None;
    }
    let value = object.get("structured_output")?;
    if value.is_object() || value.is_array() {
        serde_json::to_string(value).ok()
    } else {
        None
    }
}

/// Decode a native CLI transport before applying the role's artifact policy.
/// Only assistant channels can supply an artifact. Never mine tool output,
/// arbitrary prose, or an error result for embedded verdicts.
///
/// Multi-step harnesses narrate before each tool call. Only the *terminal*
/// assistant turn may supply an artifact, so a new step or tool boundary clears
/// the prose accumulated from the prior turn. Within one turn, streamed text
/// parts still concatenate, and a whole-message event replaces the prior
/// completed message cleanly.
pub fn native_artifact(raw: &str) -> Option<String> {
    let mut text = String::new();
    let mut terminal = None;
    for line in raw.lines().filter(|line| !line.trim().is_empty()) {
        let value: Value = serde_json::from_str(line).ok()?;
        let kind = value.get("type")?.as_str()?;
        if value["is_error"] == true || kind == "error" || kind == "turn.failed" {
            return None;
        }
        match kind {
            "result" => {
                let object = value.as_object()?;
                if result_envelope_is_error(object) {
                    return None;
                }
                let candidate = structured_output_json(object).or_else(|| {
                    object
                        .get("result")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
                if let Some(result_text) = candidate {
                    if terminal.is_some() {
                        return None;
                    }
                    terminal = Some(result_text);
                }
            }
            // A new step or tool boundary opens a fresh assistant turn.
            "step_start" | "tool_use" | "tool_call" | "tool_result" | "tool_execution_start" => {
                text.clear();
            }
            "item.started" | "item.completed" => {
                let item = &value["item"];
                match item["type"].as_str() {
                    Some("agent_message") if kind == "item.completed" => {
                        // The authoritative whole message replaces narration
                        // from an earlier tool-calling step.
                        text = item["text"].as_str()?.to_owned();
                    }
                    Some("command_execution" | "mcp_tool_call" | "tool_call") => text.clear(),
                    _ => {}
                }
            }
            "message" if value["role"] == "assistant" => {
                // Partial-message streams (`delta: true`) are chunks of one
                // turn; a whole message replaces the earlier one.
                if value["delta"] == true {
                    text.push_str(value["content"].as_str()?);
                } else {
                    text = value["content"].as_str()?.to_owned();
                }
            }
            "text" if value["part"]["type"] == "text" => {
                text.push_str(value["part"]["text"].as_str()?)
            }
            "message_end" if value["message"]["role"] == "assistant" => {
                if let Some(message) = message_final_text(&value["message"]) {
                    text = message;
                }
            }
            "assistant" => {
                for piece in extract_pieces(&value) {
                    match piece {
                        Piece::Text(part) => text.push_str(&part),
                        Piece::Tool(_) => text.clear(),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    terminal.or_else(|| (!text.is_empty()).then_some(text))
}

/// Normalize streaming/JSONL/text output from any harness into one coherent
/// Morpheus presentation: final assistant prose, with tool activity compressed
/// to `· tool …` lines. Used for headless plain-text CLI output.
pub fn normalize_harness_output(_harness: &str, raw: &str) -> String {
    normalize_harness_inner(raw, true)
}

/// Normalize streaming/JSONL/text output from any harness into clean assistant
/// prose for TUI rendering: omits `Piece::Tool` blocks (which the TUI renders
/// as native tool pills), ignores reasoning/thinking parts, strips ANSI escape
/// sequences from plain fallback text, and joins distinct multi-step prose
/// blocks with `"\n\n"` when not already newline-delimited.
pub fn normalize_harness_prose(_harness: &str, raw: &str) -> String {
    normalize_harness_inner(raw, false)
}

/// Extract a human-readable error message from structured JSONL error envelopes
/// (such as `opencode`'s `{"type":"error","error":{"message":...}}` or
/// `{"type":"error","error":{"data":{"message":...}}}`).
pub fn extract_structured_error(raw: &str) -> Option<String> {
    let mut last_error: Option<String> = None;
    let mut fence: Option<(char, usize)> = None;
    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some((open_ch, open_len)) = fence {
            let close_len = trimmed.bytes().take_while(|&b| b == open_ch as u8).count();
            if close_len >= open_len && trimmed[close_len..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if let Some(ch @ ('`' | '~')) = trimmed.chars().next() {
            let len = trimmed.bytes().take_while(|&b| b == ch as u8).count();
            if len >= 3 {
                let info = &trimmed[len..];
                if ch == '~' || !info.contains('`') {
                    fence = Some((ch, len));
                    continue;
                }
            }
        }
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(object) = value.as_object() else {
            continue;
        };
        let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
        let is_error_envelope = matches!(kind, "error" | "turn.failed" | "api_error")
            || (kind == "result" && result_envelope_is_error(object));
        if !is_error_envelope {
            let recovered = match kind {
                "text" | "agent_message" | "assistant" | "turn.completed" => true,
                "step_finish" => {
                    let reason = object
                        .get("part")
                        .and_then(|p| p.get("reason"))
                        .or_else(|| object.get("reason"))
                        .and_then(Value::as_str);
                    !reason.is_some_and(|r| r == "error" || r.starts_with("error"))
                }
                "result" => !result_envelope_is_error(object),
                "item.completed" => object
                    .get("item")
                    .and_then(|item| item.get("type"))
                    .and_then(Value::as_str)
                    .is_some_and(|t| t == "agent_message"),
                "stream_event" => object
                    .get("event")
                    .and_then(|ev| {
                        (ev.get("type").and_then(Value::as_str) == Some("content_block_delta"))
                            .then(|| {
                                ev.get("delta")
                                    .and_then(|d| d.get("type"))
                                    .and_then(Value::as_str)
                                    == Some("text_delta")
                            })
                    })
                    .unwrap_or(false),
                "message_update" => object
                    .get("assistantMessageEvent")
                    .and_then(|ev| ev.get("type"))
                    .and_then(Value::as_str)
                    .is_some_and(|t| t == "text_delta"),
                _ => false,
            };
            if recovered {
                last_error = None;
            }
            continue;
        }
        let msg = object
            .get("error")
            .and_then(|err| match err {
                Value::String(s) => Some(s.as_str()),
                Value::Object(map) => map
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| {
                        map.get("data")
                            .and_then(|d| d.get("message"))
                            .and_then(Value::as_str)
                    })
                    .or_else(|| map.get("name").and_then(Value::as_str)),
                _ => None,
            })
            .or_else(|| object.get("message").and_then(Value::as_str))
            .or_else(|| object.get("detail").and_then(Value::as_str))
            .or_else(|| {
                (kind == "result")
                    .then(|| object.get("result").and_then(Value::as_str))
                    .flatten()
            })
            .or_else(|| {
                (kind == "result")
                    .then(|| {
                        object
                            .get("errors")
                            .and_then(Value::as_array)
                            .and_then(|arr| arr.iter().find_map(Value::as_str))
                    })
                    .flatten()
            });
        if let Some(m) = msg {
            let clean = morpheus_runtime::advisor::strip_ansi_sequences(m);
            let clean = clean.trim();
            if !clean.is_empty() {
                last_error = Some(clean.to_string());
            }
        }
    }
    last_error
}

fn normalize_harness_inner(raw: &str, include_tools: bool) -> String {
    if raw.trim().is_empty() {
        return String::new();
    }

    // A plain Markdown response can contain JSON records that are data,
    // not transport envelopes. Preserve every line inside a plan fence.
    let mut plan_fence: Option<(char, usize)> = None;
    let mut saw_json = false;
    // Each entry is `(text, is_prose_block)` so prose mode can join distinct
    // multi-step text blocks with `"\n\n"` while keeping consecutive raw/plan
    // lines joined with `"\n"`.
    let mut blocks: Vec<(String, bool)> = Vec::new();
    let mut stream = String::new();
    let mut last_streamed: Option<String> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((ch, width)) = plan_fence {
            if trimmed.len() >= width && trimmed.chars().all(|c| c == ch) {
                plan_fence = None;
            }
            push_tagged_block(&mut blocks, line.to_owned(), false);
            continue;
        }
        if let Some(ch @ ('`' | '~')) = trimmed.chars().next() {
            let info = trimmed.trim_start_matches(ch);
            let width = trimmed.len() - info.len();
            if width >= 3 && info.trim().eq_ignore_ascii_case("morpheus-plan") {
                plan_fence = Some((ch, width));
            }
        }
        let parsed = if trimmed.starts_with('{') || trimmed.starts_with('[') {
            serde_json::from_str::<Value>(trimmed).ok()
        } else {
            None
        };
        match parsed {
            Some(value) => {
                if (value.get("goal").is_some() && value.get("steps").is_some())
                    || value
                        .get("verdict")
                        .is_some_and(|v| v == "PASS" || v == "NEEDS_FIX")
                {
                    let _ = flush_tagged_stream(&mut stream, &mut blocks);
                    push_tagged_block(&mut blocks, trimmed.to_owned(), false);
                    continue;
                }
                saw_json = true;
                for piece in extract_pieces(&value) {
                    match piece {
                        Piece::Delta(text) => stream.push_str(&text),
                        Piece::Text(text) => {
                            if let Some(flushed) = flush_tagged_stream(&mut stream, &mut blocks) {
                                last_streamed = Some(flushed);
                            }
                            if last_streamed.as_deref() == Some(text.trim()) {
                                last_streamed = None;
                            } else {
                                last_streamed = None;
                                push_tagged_block(&mut blocks, text, true);
                            }
                        }
                        Piece::Tool(description) => {
                            if let Some(flushed) = flush_tagged_stream(&mut stream, &mut blocks) {
                                last_streamed = Some(flushed);
                            }
                            if include_tools {
                                push_tagged_block(&mut blocks, format!("· {description}"), false);
                            }
                        }
                        Piece::Final(text) => {
                            if let Some(flushed) = flush_tagged_stream(&mut stream, &mut blocks) {
                                last_streamed = Some(flushed);
                            }
                            // A partial stream can end mid-fence (a dropped
                            // connection, a truncated delta). The terminal
                            // `result` is authoritative in that case: replace
                            // the truncated prefix instead of suppressing the
                            // only complete plan in the reply.
                            if replace_truncated_plan_stream(&mut blocks, &text) {
                                last_streamed = None;
                            } else if !blocks.iter().any(|(block, _)| !block.starts_with("· "))
                                || (text.contains("morpheus-plan")
                                    && !blocks.iter().any(|(b, _)| b.contains("morpheus-plan")))
                            {
                                // A streaming harness often repeats the final
                                // answer in a `result` event; never print it
                                // twice.
                                push_tagged_block(&mut blocks, text, true);
                            }
                        }
                        Piece::StructuredFinal(text) => {
                            // Structured output in a terminal `result` envelope
                            // is authoritative: replace any earlier streamed
                            // commentary so the JSON payload is never corrupted
                            // by surrounding prose.
                            stream.clear();
                            last_streamed = None;
                            blocks.clear();
                            push_tagged_block(&mut blocks, text, false);
                        }
                    }
                }
            }
            None => {
                let _ = flush_tagged_stream(&mut stream, &mut blocks);
                last_streamed = None;
                let clean = morpheus_runtime::advisor::strip_ansi_sequences(trimmed);
                push_tagged_block(&mut blocks, clean, false);
            }
        }
    }
    if !saw_json {
        return morpheus_runtime::advisor::strip_ansi_sequences(raw.trim());
    }
    let _ = flush_tagged_stream(&mut stream, &mut blocks);

    if blocks.is_empty() {
        // Every line was structured JSON but carried no assistant text (for
        // example Reasonix's redacted event stream). Never echo raw event
        // lines into the human terminal; stay silent instead.
        return String::new();
    }
    if include_tools {
        blocks
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        let mut out = String::new();
        let mut prev_was_prose = false;
        for (text, is_prose) in blocks {
            if !out.is_empty() {
                if (prev_was_prose || is_prose) && !out.ends_with('\n') && !text.starts_with('\n') {
                    out.push_str("\n\n");
                } else if !out.ends_with('\n') && !text.starts_with('\n') {
                    out.push('\n');
                }
            }
            out.push_str(&text);
            prev_was_prose = is_prose;
        }
        out
    }
}

/// Stateful per-line normalizer for live CLI streaming in the TUI.
///
/// Unlike calling [`normalize_harness_output`] on one line at a time, this
/// preserves exact leading/trailing spaces and newlines on `Delta` tokens,
/// separates discrete `Text` blocks cleanly, skips tool summary lines (the TUI
/// renders live tool pills separately), and suppresses post-delta duplicate
/// `assistant` / `result` / `message_end` echoes.
/// Hard cap on [`StreamNormalizer`]'s internal duplicate-suppression whitespace
/// buffer so a long streaming turn can never grow memory without bound.
pub const MAX_STREAM_DEDUP_BUF_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TrimmedDigest {
    sha256: [u8; 32],
    len: usize,
}

impl TrimmedDigest {
    fn of_trimmed(clean: &str) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(clean.as_bytes());
        Self {
            sha256: hasher.finalize().into(),
            len: clean.len(),
        }
    }
}

#[derive(Default)]
struct TrimmedStreamHasher {
    hasher: Sha256,
    trimmed_len: usize,
    active: bool,
    seen_non_ws: bool,
    pending_ws: String,
    overflowed: bool,
}

impl TrimmedStreamHasher {
    fn is_active(&self) -> bool {
        self.active
    }

    fn push(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.active = true;
        if self.overflowed {
            return;
        }
        let s = if self.seen_non_ws {
            text
        } else {
            text.trim_start()
        };
        if s.is_empty() {
            return;
        }
        let body = s.trim_end();
        let trailing_ws = &s[body.len()..];
        if !body.is_empty() {
            if !self.pending_ws.is_empty() {
                self.hasher.update(self.pending_ws.as_bytes());
                self.trimmed_len = self.trimmed_len.saturating_add(self.pending_ws.len());
                self.pending_ws.clear();
            }
            self.hasher.update(body.as_bytes());
            self.trimmed_len = self.trimmed_len.saturating_add(body.len());
            self.seen_non_ws = true;
        }
        if !trailing_ws.is_empty() {
            if self.pending_ws.len().saturating_add(trailing_ws.len()) <= MAX_STREAM_DEDUP_BUF_BYTES
            {
                self.pending_ws.push_str(trailing_ws);
            } else {
                self.pending_ws.clear();
                self.pending_ws.shrink_to(0);
                self.overflowed = true;
            }
        }
    }

    fn finish(&mut self) -> Option<TrimmedDigest> {
        let digest = if !self.overflowed && self.seen_non_ws && self.trimmed_len > 0 {
            let hasher = std::mem::replace(&mut self.hasher, Sha256::new());
            Some(TrimmedDigest {
                sha256: hasher.finalize().into(),
                len: self.trimmed_len,
            })
        } else {
            self.hasher = Sha256::new();
            None
        };
        self.trimmed_len = 0;
        self.active = false;
        self.seen_non_ws = false;
        self.pending_ws.clear();
        self.overflowed = false;
        digest
    }

    fn reset(&mut self) {
        self.hasher = Sha256::new();
        self.trimmed_len = 0;
        self.active = false;
        self.seen_non_ws = false;
        self.pending_ws.clear();
        self.overflowed = false;
    }

    #[cfg(test)]
    fn buf_bytes(&self) -> usize {
        self.pending_ws.len()
    }
}

#[derive(Default)]
pub struct StreamNormalizer {
    active_stream: TrimmedStreamHasher,
    last_streamed: Option<TrimmedDigest>,
    emitted_prose: bool,
    ends_with_newline: bool,
    structured_output: Option<String>,
}

impl StreamNormalizer {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub fn dedup_buf_bytes(&self) -> usize {
        self.active_stream.buf_bytes()
            + self
                .last_streamed
                .map_or(0, |_| std::mem::size_of::<TrimmedDigest>())
    }

    /// Authoritative structured JSON extracted from a terminal `result`
    /// envelope's `structured_output` field, if one arrived.
    #[allow(dead_code)]
    pub fn structured_output(&self) -> Option<&str> {
        self.structured_output.as_deref()
    }

    #[allow(dead_code)]
    pub fn push_line(&mut self, line: &str) -> Option<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                return self.push_value(&value);
            }
        }
        self.push_plain_line(line)
    }

    pub fn push_value(&mut self, value: &Value) -> Option<String> {
        let mut out = String::new();
        for piece in extract_pieces(value) {
            match piece {
                Piece::Delta(text) => {
                    if !text.is_empty() {
                        self.last_streamed = None;
                        self.active_stream.push(&text);
                        out.push_str(&text);
                        self.emitted_prose = true;
                        self.ends_with_newline = text.ends_with('\n');
                    }
                }
                Piece::Text(text) => {
                    if self.active_stream.is_active() {
                        self.last_streamed = self.active_stream.finish();
                    }
                    let clean = text.trim();
                    if clean.is_empty() {
                        continue;
                    }
                    if self.last_streamed == Some(TrimmedDigest::of_trimmed(clean)) {
                        self.last_streamed = None;
                        continue;
                    }
                    self.last_streamed = None;
                    if self.emitted_prose && !self.ends_with_newline {
                        out.push('\n');
                    }
                    out.push_str(text.trim_end());
                    out.push('\n');
                    self.emitted_prose = true;
                    self.ends_with_newline = true;
                }
                Piece::Tool(_) => {
                    if self.active_stream.is_active() {
                        self.last_streamed = self.active_stream.finish();
                    }
                }
                Piece::Final(text) => {
                    if self.active_stream.is_active() {
                        self.last_streamed = self.active_stream.finish();
                    }
                    if !self.emitted_prose && !text.trim().is_empty() {
                        out.push_str(text.trim_end());
                        self.emitted_prose = true;
                        self.ends_with_newline = false;
                    }
                }
                Piece::StructuredFinal(text) => {
                    self.active_stream.reset();
                    self.last_streamed = None;
                    let clean = text.trim();
                    if !clean.is_empty() {
                        if self.emitted_prose && !self.ends_with_newline {
                            out.push('\n');
                        }
                        out.push_str(clean);
                        self.emitted_prose = true;
                        self.ends_with_newline = false;
                        self.structured_output = Some(clean.to_string());
                    }
                }
            }
        }
        (!out.is_empty()).then_some(out)
    }

    pub fn push_plain_line(&mut self, line: &str) -> Option<String> {
        let stripped = morpheus_runtime::advisor::strip_ansi_sequences(line);
        if stripped.trim().is_empty() {
            return None;
        }
        self.active_stream.reset();
        self.last_streamed = None;
        let mut out = String::with_capacity(stripped.len() + 2);
        if self.emitted_prose && !self.ends_with_newline {
            out.push('\n');
        }
        out.push_str(&stripped);
        out.push('\n');
        self.emitted_prose = true;
        self.ends_with_newline = true;
        Some(out)
    }
}

fn push_tagged_block(blocks: &mut Vec<(String, bool)>, text: String, is_prose: bool) {
    let text = text.trim_end();
    if !text.trim().is_empty() {
        blocks.push((text.to_string(), is_prose));
    }
}

/// True when `text` opens a `morpheus-plan` fence that never closes.
fn has_unclosed_plan_fence(text: &str) -> bool {
    let mut open = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if open {
                open = false;
            } else if trimmed
                .trim_start_matches('`')
                .trim()
                .eq_ignore_ascii_case("morpheus-plan")
            {
                open = true;
            }
        }
    }
    open
}

/// True when `text` contains at least one fully closed `morpheus-plan` fence.
fn has_complete_plan_fence(text: &str) -> bool {
    let mut open = false;
    let mut complete = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            if open {
                open = false;
                complete = true;
            } else if trimmed
                .trim_start_matches('`')
                .trim()
                .eq_ignore_ascii_case("morpheus-plan")
            {
                open = true;
            }
        }
    }
    complete
}

/// If the last block is a truncated streamed plan and the terminal result is a
/// complete plan, replace the prefix with the authoritative result.
fn replace_truncated_plan_stream(blocks: &mut [(String, bool)], final_text: &str) -> bool {
    let replaced = blocks.last().is_some_and(|(last, _)| {
        has_unclosed_plan_fence(last) && has_complete_plan_fence(final_text)
    });
    if replaced {
        if let Some((last, _)) = blocks.last_mut() {
            *last = final_text.trim_end().to_string();
        }
    }
    replaced
}

fn flush_tagged_stream(stream: &mut String, blocks: &mut Vec<(String, bool)>) -> Option<String> {
    let flushed = if !stream.trim().is_empty() {
        let clean = stream.trim().to_string();
        blocks.push((clean.clone(), true));
        Some(clean)
    } else {
        None
    };
    stream.clear();
    flushed
}

fn extract_pieces(value: &Value) -> Vec<Piece> {
    match value {
        Value::String(text) => vec![Piece::Text(text.clone())],
        Value::Array(items) => items.iter().flat_map(extract_pieces).collect(),
        Value::Object(object) => extract_object(object),
        _ => Vec::new(),
    }
}

fn extract_object(object: &Map<String, Value>) -> Vec<Piece> {
    if let Some(method) = object.get("method").and_then(Value::as_str) {
        if method == "session/update" {
            if let Some(update) = object.get("params").and_then(|params| params.get("update")) {
                return extract_acp_update(update);
            }
        }
    }

    let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "assistant" | "assistant_message" | "agent_message" => {
            if let Some(message) = object.get("message") {
                let pieces = extract_message(message);
                if !pieces.is_empty() {
                    return pieces;
                }
            }
            if let Some(content) = object.get("content") {
                let pieces = extract_content(content);
                if !pieces.is_empty() {
                    return pieces;
                }
            }
            if let Some(text) = object.get("text").and_then(Value::as_str) {
                return vec![Piece::Text(text.to_string())];
            }
        }
        "stream_event" => {
            if let Some(event) = object.get("event") {
                return extract_stream_event(event);
            }
        }
        "content_block_delta" | "content_block_start" => {
            return extract_stream_event(&Value::Object(object.clone()));
        }
        // Codex `exec --json` reports an agent message twice: an `item.updated`
        // / `item.started` progress snapshot and the authoritative
        // `item.completed`. Only the completion carries the message for the
        // reply; appending the snapshot as well duplicates prose and can split
        // a `morpheus-plan` fence across two blocks. Tool progress is still
        // useful, so only agent_message text is suppressed.
        "item.completed" => {
            if let Some(item) = object.get("item") {
                return extract_item(item);
            }
        }
        "item.updated" | "item.started" => {
            if let Some(item) = object.get("item") {
                if item.get("type").and_then(Value::as_str) == Some("agent_message")
                    || item.get("type").and_then(Value::as_str) == Some("agentMessage")
                {
                    return Vec::new();
                }
                return extract_item(item);
            }
        }
        // opencode JSON mode: `{"type":"text","part":{...}}`.
        "text" => {
            if let Some(part) = object.get("part") {
                match part.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            return vec![Piece::Text(text.to_string())];
                        }
                        return Vec::new();
                    }
                    Some("reasoning" | "thinking") => return Vec::new(),
                    _ => {}
                }
            }
            if let Some(text) = object.get("text").and_then(Value::as_str) {
                return vec![Piece::Text(text.to_string())];
            }
            return extract_generic(object);
        }
        "reasoning" | "thinking" | "error" => {
            return Vec::new();
        }
        // opencode JSON mode: `{"type":"tool_use","part":{"type":"tool",...}}`.
        "tool_use" => {
            if let Some(part) = object.get("part") {
                if let Some(piece) = tool_piece_from_part(part) {
                    return vec![piece];
                }
            }
            if let Some(piece) = tool_piece(object) {
                return vec![piece];
            }
            return Vec::new();
        }
        // pi JSON mode streams deltas through `message_update`.
        "message_update" => {
            if let Some(event) = object.get("assistantMessageEvent") {
                return extract_assistant_delta(event);
            }
            return Vec::new();
        }
        // pi JSON mode: the authoritative final assistant message.
        "message_end" => {
            if let Some(message) = object.get("message") {
                if message.get("role").and_then(Value::as_str) == Some("assistant") {
                    if let Some(text) = message_final_text(message) {
                        return vec![Piece::Final(text)];
                    }
                }
            }
            return Vec::new();
        }
        // qwen-code (and gemini-cli) stream-json: assistant prose arrives as
        // `{"type":"message","role":"assistant","content":"…"}`; with
        // `--include-partial-messages` every chunk sets `delta: true`.
        "message" => {
            if object.get("role").and_then(Value::as_str) == Some("user") {
                return Vec::new();
            }
            let Some(content) = object.get("content") else {
                return Vec::new();
            };
            let delta = object
                .get("delta")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let pieces = extract_content(content);
            return if delta {
                pieces
                    .into_iter()
                    .map(|piece| match piece {
                        Piece::Text(text) => Piece::Delta(text),
                        other => other,
                    })
                    .collect()
            } else {
                pieces
            };
        }
        // pi JSON mode: tool execution lifecycle. Show the call once, at start.
        "tool_execution_start" => {
            if let Some(piece) = pi_tool_piece(object) {
                return vec![piece];
            }
            return Vec::new();
        }
        "tool_call" => {
            if let Some(piece) = tool_piece(object) {
                return vec![piece];
            }
        }
        "result" => {
            if let Some(structured) = structured_output_json(object) {
                return vec![Piece::StructuredFinal(structured)];
            }
            if let Some(text) = object.get("result").and_then(Value::as_str) {
                return vec![Piece::Final(text.to_string())];
            }
        }
        "token" | "delta" | "assistant_delta" | "agent_message_chunk" => {
            if let Some(text) = object_text(object) {
                return vec![Piece::Delta(text)];
            }
        }
        "user" | "system" | "init" | "usage" | "turn.completed" | "turn.started" => {
            return Vec::new();
        }
        // Lifecycle and status-only records from pi and opencode.
        "session"
        | "agent_start"
        | "agent_end"
        | "agent_settled"
        | "turn_start"
        | "turn_end"
        | "message_start"
        | "step_start"
        | "step_finish"
        | "tool_execution_update"
        | "tool_execution_end"
        | "queue_update"
        | "session_info_changed"
        | "thinking_level_changed"
        | "entry_appended"
        | "compaction_start"
        | "compaction_end"
        | "auto_retry_start"
        | "auto_retry_end"
        | "summarization_retry_scheduled"
        | "summarization_retry_attempt_start"
        | "summarization_retry_finished" => {
            return Vec::new();
        }
        _ => {}
    }

    extract_generic(object)
}

fn extract_message(message: &Value) -> Vec<Piece> {
    match message {
        Value::String(text) => vec![Piece::Text(text.clone())],
        Value::Object(object) => {
            if let Some(content) = object.get("content") {
                extract_content(content)
            } else if let Some(text) = object.get("text").and_then(Value::as_str) {
                vec![Piece::Text(text.to_string())]
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

fn extract_content(content: &Value) -> Vec<Piece> {
    match content {
        Value::String(text) => vec![Piece::Text(text.clone())],
        Value::Array(items) => items.iter().flat_map(extract_content).collect(),
        Value::Object(object) => match object.get("type").and_then(Value::as_str) {
            Some("text") => object
                .get("text")
                .and_then(Value::as_str)
                .map(|text| vec![Piece::Text(text.to_string())])
                .unwrap_or_default(),
            Some("tool_use") => tool_piece(object)
                .map(|piece| vec![piece])
                .unwrap_or_default(),
            Some("tool_result") | Some("reasoning") | Some("thinking") => Vec::new(),
            _ => object
                .get("text")
                .and_then(Value::as_str)
                .map(|text| vec![Piece::Text(text.to_string())])
                .unwrap_or_default(),
        },
        _ => Vec::new(),
    }
}

fn extract_stream_event(event: &Value) -> Vec<Piece> {
    let Some(object) = event.as_object() else {
        return Vec::new();
    };
    match object.get("type").and_then(Value::as_str) {
        Some("content_block_delta") => object
            .get("delta")
            .and_then(|delta| delta.get("text"))
            .and_then(Value::as_str)
            .map(|text| vec![Piece::Delta(text.to_string())])
            .unwrap_or_default(),
        Some("content_block_start") => object
            .get("content_block")
            .map(extract_content)
            .unwrap_or_default(),
        Some(
            "message_delta" | "message_start" | "message_stop" | "content_block_stop" | "ping",
        ) => Vec::new(),
        _ => extract_generic(object),
    }
}

fn extract_acp_update(update: &Value) -> Vec<Piece> {
    let Some(object) = update.as_object() else {
        return Vec::new();
    };
    match object.get("sessionUpdate").and_then(Value::as_str) {
        Some("agent_message_chunk") => object
            .get("content")
            .map(|content| {
                object_text_value(content)
                    .map(|text| vec![Piece::Delta(text)])
                    .unwrap_or_default()
            })
            .unwrap_or_default(),
        Some("tool_call") | Some("tool_call_update") => object
            .get("title")
            .and_then(Value::as_str)
            .map(|title| vec![Piece::Tool(title.to_string())])
            .unwrap_or_default(),
        Some("agent_thought_chunk") | Some("user_message_chunk") => Vec::new(),
        _ => extract_generic(object),
    }
}

fn extract_item(item: &Value) -> Vec<Piece> {
    let Some(object) = item.as_object() else {
        return extract_pieces(item);
    };
    match object.get("type").and_then(Value::as_str) {
        Some("agent_message") => object
            .get("text")
            .and_then(Value::as_str)
            .map(|text| vec![Piece::Text(text.to_string())])
            .unwrap_or_default(),
        Some("command_execution") => object
            .get("command")
            .and_then(Value::as_str)
            .map(|command| vec![Piece::Tool(format!("exec {command}"))])
            .unwrap_or_default(),
        Some("mcp_tool_call") | Some("tool_call") => tool_piece(object)
            .map(|piece| vec![piece])
            .unwrap_or_default(),
        Some("reasoning") => Vec::new(),
        _ => extract_generic(object),
    }
}

fn extract_generic(object: &Map<String, Value>) -> Vec<Piece> {
    if let Some(delta) = object.get("delta") {
        match delta {
            Value::String(text) if !text.is_empty() => return vec![Piece::Delta(text.clone())],
            Value::Object(inner) => {
                if let Some(text) = inner.get("text").and_then(Value::as_str) {
                    return vec![Piece::Delta(text.to_string())];
                }
            }
            _ => {}
        }
    }

    if let Some(piece) = tool_piece(object) {
        return vec![piece];
    }

    for key in ["text", "output", "result", "content"] {
        if let Some(text) = object.get(key).and_then(Value::as_str) {
            if !text.trim().is_empty() {
                return vec![Piece::Text(text.to_string())];
            }
        }
    }

    for key in ["message", "item", "params", "data", "update"] {
        if let Some(nested) = object.get(key) {
            let pieces = extract_pieces(nested);
            if !pieces.is_empty() {
                return pieces;
            }
        }
    }

    Vec::new()
}

fn extract_assistant_delta(event: &Value) -> Vec<Piece> {
    match event.get("type").and_then(Value::as_str) {
        // pi streams text deltas and later sends the authoritative message in
        // `message_end`; only the delta is needed here to avoid duplication.
        Some("text_delta") => event
            .get("delta")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(|text| vec![Piece::Delta(text.to_string())])
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn message_final_text(message: &Value) -> Option<String> {
    if let Some(text) = message.get("text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    match message.get("content") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Array(items)) => {
            let text = items
                .iter()
                .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("");
            if text.is_empty() {
                None
            } else {
                Some(text)
            }
        }
        _ => None,
    }
}

fn tool_piece_from_part(part: &Value) -> Option<Piece> {
    let object = part.as_object()?;
    if object.get("type").and_then(Value::as_str) != Some("tool") {
        return None;
    }
    let name = object
        .get("tool")
        .or_else(|| object.get("name"))
        .and_then(Value::as_str)?;
    let args = object
        .get("state")
        .and_then(|state| state.get("input"))
        .or_else(|| object.get("input"))
        .or_else(|| object.get("args"));
    let description = match args {
        Some(args) => format!("tool {name} {}", compact_json(args)),
        None => format!("tool {name}"),
    };
    Some(Piece::Tool(description))
}

fn pi_tool_piece(object: &Map<String, Value>) -> Option<Piece> {
    let name = object.get("toolName").and_then(Value::as_str)?;
    let description = match object.get("args") {
        Some(args) => format!("tool {name} {}", compact_json(args)),
        None => format!("tool {name}"),
    };
    Some(Piece::Tool(description))
}

fn tool_piece(object: &Map<String, Value>) -> Option<Piece> {
    let name = object
        .get("name")
        .or_else(|| object.get("tool"))
        .or_else(|| object.get("tool_name"))
        .and_then(Value::as_str)?;
    let args = object
        .get("input")
        .or_else(|| object.get("arguments"))
        .or_else(|| object.get("args"));
    let description = match args {
        Some(args) => format!("tool {name} {}", compact_json(args)),
        None => format!("tool {name}"),
    };
    Some(Piece::Tool(description))
}

fn object_text(object: &Map<String, Value>) -> Option<String> {
    object
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| object.get("content").and_then(object_text_value))
}

fn object_text_value(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Object(object) => object
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string),
        Value::Array(items) => {
            let text = items
                .iter()
                .filter_map(|item| match item {
                    Value::String(text) => Some(text.clone()),
                    Value::Object(object) => object
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("");
            if text.is_empty() {
                None
            } else {
                Some(text)
            }
        }
        _ => None,
    }
}

fn compact_json(value: &Value) -> String {
    let text = match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    };
    truncate_plain(text.trim(), 120)
}

#[cfg(test)]
mod tests {
    use super::*;
    use morpheus_core::{BudgetMeterMode, EdgMode, FreehandMode, ReceiptsMode};

    fn theme() -> Theme {
        Theme::plain()
    }

    #[test]
    fn ribbon_names_every_axis() {
        let policy = PolicyAxes {
            freehand: FreehandMode::Off,
            toolsets: 0b111,
            prompt_sections: 0b111,
            receipts: ReceiptsMode::Handle,
            edg: EdgMode::GdrCcs,
            budget_meter: BudgetMeterMode::Visible,
        };
        let ribbon = render_ribbon(
            &theme(),
            &Ribbon {
                role: "implementer",
                harness: "reasonix",
                adapter_tier: AdapterTier::WireOverlay,
                model: "deepseek-v4.1-pro",
                model_tier: ModelTier::Frontier,
                policy,
                mark: MarkState::Pending,
                tab: "main",
            },
        );
        assert!(ribbon.starts_with("[MORPHEUS] implementer"));
        assert!(ribbon.contains("reasonix (wire_overlay)"));
        assert!(ribbon.contains("deepseek-v4.1-pro (frontier)"));
        assert!(ribbon.contains("freehand off"));
        assert!(ribbon.contains("receipts handle"));
        assert!(ribbon.contains("edg gdr_ccs"));
        assert!(ribbon.contains("meter visible"));
        assert!(ribbon.contains("sections identity,tool_contract,safety"));
        assert!(ribbon.contains("mark Pending"));
        assert!(!ribbon.contains('\x1b'));
    }

    #[test]
    fn refusal_card_carries_reason_detail_and_ledger_point() {
        let card = render_refusal_card(
            &theme(),
            RefusalReason::BelowTierCrossover,
            "freehand=on while routed lower",
            Some((7, &"a".repeat(64))),
        );
        assert!(card.contains("below_tier_crossover"));
        assert!(card.contains("freehand is only admissible"));
        assert!(card.contains("--tier frontier"));
        assert!(card.contains("seq 7"));
        assert!(!card.contains('\x1b'));
    }

    #[test]
    fn mark_card_shows_status_and_artifact_hash() {
        let card = render_mark_card(
            &theme(),
            &MarkCard {
                task_id: "task_1",
                claim: "tests pass",
                verifier: "command",
                artifact_ref: "artifact.txt",
                artifact_sha256: &"b".repeat(64),
                status: MarkState::Marked,
                ledger: Some((3, &"c".repeat(64))),
            },
        );
        assert!(card.contains("MARK · Verified"));
        assert!(card.contains("task_1"));
        assert!(card.contains("command"));
        assert!(card.contains(&"b".repeat(64)));
        assert!(!card.contains('\x1b'));
    }

    #[test]
    fn table_aligns_plain_cells() {
        let rendered = render_table(
            &theme(),
            &["NAME", "VALUE"],
            &[vec![Cell::new("a"), Cell::new("1")]],
        );
        assert!(rendered.contains("NAME"));
        assert!(rendered.contains("a     1"));
    }

    #[test]
    fn native_artifact_excludes_tools_and_errors() {
        let verdict = r#"{"verdict":"PASS","findings":[]}"#;
        let tool = serde_json::json!({"type":"tool_result","text":verdict});
        let result = serde_json::json!({"type":"result","result":verdict});
        assert_eq!(
            native_artifact(&format!("{tool}\n{result}")).as_deref(),
            Some(verdict)
        );
        for raw in [
            tool.to_string(),
            format!("prose\n{result}"),
            format!("{result}\n{result}"),
            serde_json::json!({"type":"result","is_error":true,"result":verdict}).to_string(),
        ] {
            assert!(native_artifact(&raw).is_none());
        }
    }

    #[test]
    fn opencode_multi_step_stream_keeps_only_the_terminal_json_artifact() {
        let verdict = r#"{"verdict":"PASS","findings":[]}"#;
        let raw = [
            r#"{"type":"step_start","part":{"type":"step-start"}}"#.to_string(),
            serde_json::json!({
                "type": "text",
                "part": {"type": "text", "text": "I will check the diff."}
            })
            .to_string(),
            serde_json::json!({
                "type": "tool_use",
                "part": {
                    "type": "tool",
                    "tool": "shell",
                    "state": {
                        "status": "completed",
                        "input": {"command": "git diff"},
                        "output": "diff --git a/x b/x"
                    }
                }
            })
            .to_string(),
            r#"{"type":"step_finish","part":{"type":"step-finish","reason":"tool-calls"}}"#
                .to_string(),
            r#"{"type":"step_start","part":{"type":"step-start"}}"#.to_string(),
            serde_json::json!({
                "type": "text",
                "part": {"type": "text", "text": "{\"verdict\":\"PASS\","}
            })
            .to_string(),
            serde_json::json!({
                "type": "text",
                "part": {"type": "text", "text": "\"findings\":[]}"}
            })
            .to_string(),
            r#"{"type":"step_finish","part":{"type":"step-finish","reason":"stop"}}"#.to_string(),
        ]
        .join("\n");

        let artifact = native_artifact(&raw).expect("terminal JSON artifact");
        assert_eq!(artifact, verdict);
        assert!(!artifact.contains("check the diff"));
        assert!(
            morpheus_runtime::barricade::evaluate_artifact(
                &artifact,
                Some("reviewer_verdict"),
                true
            )
            .is_ok(),
            "the final JSON verdict must pass the barricade: {artifact}"
        );
    }

    #[test]
    fn opencode_prose_around_the_final_json_is_extracted() {
        let verdict = r#"{"verdict":"PASS","findings":[]}"#;
        let raw = [
            r#"{"type":"step_start","part":{"type":"step-start"}}"#.to_string(),
            serde_json::json!({
                "type": "text",
                "part": {"type": "text", "text": format!("Here is my verdict: {verdict}")}
            })
            .to_string(),
        ]
        .join("\n");

        let artifact = native_artifact(&raw).expect("final assistant turn");
        assert!(artifact.contains("Here is my verdict"), "{artifact}");
        // Prose around exactly one verdict is transport decoration; the
        // barricade extracts the object instead of failing on the sentence.
        let outcome = morpheus_runtime::barricade::evaluate_artifact(
            &artifact,
            Some("reviewer_verdict"),
            true,
        )
        .expect("one unambiguous verdict is extracted");
        assert_eq!(
            outcome.value,
            Some(serde_json::json!({"verdict": "PASS", "findings": []}))
        );
    }

    #[test]
    fn codex_multi_message_stream_keeps_only_the_final_agent_message() {
        let verdict = r#"{"verdict":"PASS","findings":[]}"#;
        let raw = [
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"Checking the tests."}}"#
                .to_string(),
            r#"{"type":"item.started","item":{"type":"command_execution","command":"cargo test"}}"#
                .to_string(),
            r#"{"type":"item.completed","item":{"type":"command_execution","command":"cargo test"}}"#
                .to_string(),
            serde_json::json!({
                "type": "item.completed",
                "item": {"type": "agent_message", "text": verdict}
            })
            .to_string(),
        ]
        .join("\n");

        let artifact = native_artifact(&raw).expect("final agent message");
        assert_eq!(artifact, verdict);
        assert!(
            morpheus_runtime::barricade::evaluate_artifact(
                &artifact,
                Some("reviewer_verdict"),
                true
            )
            .is_ok(),
            "the final JSON verdict must pass the barricade: {artifact}"
        );
    }

    #[test]
    fn pi_multi_turn_message_stream_keeps_only_the_final_assistant_message() {
        let verdict = r#"{"verdict":"PASS","findings":[]}"#;
        let raw = [
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Reading the diff."}]}}"#
                .to_string(),
            r#"{"type":"tool_execution_start","toolCallId":"c1","toolName":"bash","args":{"command":"git diff"}}"#
                .to_string(),
            r#"{"type":"tool_execution_end","toolCallId":"c1","toolName":"bash","isError":false}"#
                .to_string(),
            serde_json::json!({
                "type": "message_end",
                "message": {"role": "assistant", "content": [{"type": "text", "text": verdict}]}
            })
            .to_string(),
        ]
        .join("\n");

        let artifact = native_artifact(&raw).expect("final assistant message");
        assert_eq!(artifact, verdict);
        assert!(
            morpheus_runtime::barricade::evaluate_artifact(
                &artifact,
                Some("reviewer_verdict"),
                true
            )
            .is_ok(),
            "the final JSON verdict must pass the barricade: {artifact}"
        );
    }

    #[test]
    fn reviewer_json_is_data_not_an_event() {
        let raw = r#"{"verdict":"PASS","findings":[]}"#;
        assert_eq!(normalize_harness_output("pi", raw), raw);
    }

    #[test]
    fn plan_json_survives_plain_and_enveloped_output() {
        let plan = "```morpheus-plan\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s\",\"role\":\"implementer\",\"task\":\"t\"}]}\n```";
        let progress =
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Inspecting"}]}}"#;
        let final_event = serde_json::json!({"type":"result","result":plan});
        for raw in [
            plan.to_owned(),
            format!("{progress}\n{plan}"),
            format!("{progress}\n{final_event}"),
            format!("{plan}\n{final_event}"),
        ] {
            let normalized = normalize_harness_output("claude", &raw);
            assert!(
                matches!(
                    morpheus_runtime::plan::extract_plan(&normalized),
                    morpheus_runtime::plan::PlanParse::Found(_)
                ),
                "{normalized}"
            );
        }
    }

    #[test]
    fn claude_stream_json_is_normalized_once() {
        let raw = [
            r#"{"type":"system","subtype":"init","session_id":"s"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Hello"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"cmd":"ls"}}]}}"#,
            r#"{"type":"result","result":"Hello"}"#,
        ]
        .join("\n");
        let normalized = normalize_harness_output("claude", &raw);
        assert!(normalized.contains("Hello"));
        assert_eq!(normalized.matches("Hello").count(), 1);
        assert!(normalized.contains("· tool Bash"));
    }

    #[test]
    fn codex_exec_items_are_normalized() {
        let raw = [
            r#"{"type":"turn.started"}"#,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"Implemented it."}}"#,
            r#"{"type":"item.completed","item":{"type":"command_execution","command":"cargo test"}}"#,
            r#"{"type":"turn.completed","usage":{}}"#,
        ]
        .join("\n");
        let normalized = normalize_harness_output("codex", &raw);
        assert!(normalized.contains("Implemented it."));
        assert!(normalized.contains("· exec cargo test"));
    }

    #[test]
    fn codex_partial_snapshot_and_completion_are_one_plan_reply() {
        let plan = r#"```morpheus-plan
{"goal":"g","steps":[{"id":"s1","role":"implementer","task":"t"}]}
```"#;
        let partial =
            "Here is the plan:\n```morpheus-plan\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",";
        let full = format!("Here is the plan:\n{plan}");
        let raw = [
            serde_json::json!({
                "type": "item.updated",
                "item": {"id": "m1", "type": "agent_message", "text": partial}
            })
            .to_string(),
            serde_json::json!({
                "type": "item.completed",
                "item": {"id": "m1", "type": "agent_message", "text": full}
            })
            .to_string(),
        ]
        .join("\n");

        let normalized = normalize_harness_output("codex", &raw);
        assert_eq!(
            normalized.matches("```morpheus-plan").count(),
            1,
            "the snapshot must not create a second, unclosed fence: {normalized:?}"
        );
        assert!(matches!(
            morpheus_runtime::plan::extract_plan(&normalized),
            morpheus_runtime::plan::PlanParse::Found(_)
        ));

        let mut stream = StreamNormalizer::new();
        let mut text = String::new();
        for line in raw.lines() {
            if let Ok(value) = serde_json::from_str::<Value>(line) {
                if let Some(out) = stream.push_value(&value) {
                    text.push_str(&out);
                }
            }
        }
        assert_eq!(
            text.matches("```morpheus-plan").count(),
            1,
            "the live normalizer must not append the snapshot: {text:?}"
        );
        assert!(matches!(
            morpheus_runtime::plan::extract_plan(&text),
            morpheus_runtime::plan::PlanParse::Found(_)
        ));
    }

    #[test]
    fn agy_acp_chunks_are_joined() {
        let raw = [
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hel"}}}}"#,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"lo"}}}}"#,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","title":"read src/lib.rs"}}}"#,
        ]
        .join("\n");
        let normalized = normalize_harness_output("agy", &raw);
        assert!(normalized.contains("Hello"));
        assert!(normalized.contains("· read src/lib.rs"));
    }

    #[test]
    fn reasonix_deltas_are_joined_and_plain_text_passes_through() {
        let raw = [
            r#"{"type":"token","text":"one "}"#,
            r#"{"type":"token","text":"two"}"#,
        ]
        .join("\n");
        assert_eq!(normalize_harness_output("reasonix", &raw), "one two");
        assert_eq!(
            normalize_harness_output("pi", "  plain output\n"),
            "plain output"
        );
    }

    #[test]
    fn reasonix_json_result_yields_text_and_compact_stats() {
        let raw = r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":2213,"num_turns":1,"result":"Hello from Reasonix.","usage":{"input_tokens":7319,"output_tokens":3,"cache_read_input_tokens":7026}}"#;
        assert_eq!(
            normalize_harness_output("reasonix", raw),
            "Hello from Reasonix."
        );
        let stats = parse_run_stats(raw).expect("reasonix stats");
        assert_eq!(stats.duration_ms, Some(2213));
        assert_eq!(stats.input_tokens, Some(7319));
        assert_eq!(stats.output_tokens, Some(3));
        assert_eq!(stats.cache_read_input_tokens, Some(7026));
        assert_eq!(stats.cached_percent(), Some(96));

        // INV-UA-1: Anthropic/Claude uncached input_tokens > cached_input_tokens with cw=0
        // must still compute effective_input = 3000 and cached_percent = 33%, never 2000 / 50%.
        let claude_raw = r#"{"type":"result","duration_ms":900,"usage":{"input_tokens":2000,"output_tokens":50,"cache_read_input_tokens":1000,"cache_creation_input_tokens":0}}"#;
        let claude_stats = parse_run_stats_for_harness("claude", claude_raw).expect("claude stats");
        assert_eq!(claude_stats.effective_input_tokens(), Some(3000));
        assert_eq!(claude_stats.cached_percent(), Some(33));

        // Even when Anthropic payload omits cache_creation_input_tokens, explicit harness="claude"
        // must retain UncachedOnly semantics.
        let claude_no_cw = r#"{"type":"result","duration_ms":900,"usage":{"input_tokens":2000,"output_tokens":50,"cache_read_input_tokens":1000}}"#;
        let claude_no_cw_stats =
            parse_run_stats_for_harness("claude", claude_no_cw).expect("claude stats without cw");
        assert_eq!(claude_no_cw_stats.effective_input_tokens(), Some(3000));
        assert_eq!(claude_no_cw_stats.cached_percent(), Some(33));
        let claude_footer = render_run_footer(
            &theme(),
            &RunFooter {
                status: "ok",
                duration_ms: claude_no_cw_stats.duration_ms,
                stats: Some(claude_no_cw_stats),
                seq: Some(3),
            },
        );
        assert!(
            claude_footer.contains("3,000 in (33% cached)"),
            "claude footer must reflect effective input & cached%: {claude_footer}"
        );

        // Explicit CacheInclusive harness (e.g. codex/reasonix) emitting cache_creation_input_tokens=0
        // must NOT be misclassified as UncachedOnly.
        let codex_stats = parse_run_stats_for_harness("codex", claude_raw).expect("codex stats");
        assert_eq!(codex_stats.effective_input_tokens(), Some(2000));
        assert_eq!(codex_stats.cached_percent(), Some(50));

        // Built-in RunStats::with_usage preserves Anthropic vs OpenAI accounting.
        let builtin_anth = RunStats::with_usage(
            2000,
            100,
            1000,
            0,
            morpheus_runtime::InputTokenAccounting::UncachedOnly,
        );
        assert_eq!(builtin_anth.effective_input_tokens(), Some(3000));
        assert_eq!(builtin_anth.cached_percent(), Some(33));
        let builtin_oai = RunStats::with_usage(
            2000,
            100,
            1000,
            0,
            morpheus_runtime::InputTokenAccounting::CacheInclusive,
        );
        assert_eq!(builtin_oai.effective_input_tokens(), Some(2000));
        assert_eq!(builtin_oai.cached_percent(), Some(50));
        let plain_tokens = RunStats::with_tokens(1200, 300);
        assert_eq!(plain_tokens.effective_input_tokens(), Some(1200));
        assert_eq!(plain_tokens.cached_percent(), None);

        let footer = render_run_footer(
            &theme(),
            &RunFooter {
                status: &exit_label(Some(0)),
                duration_ms: stats.duration_ms,
                stats: Some(stats),
                seq: Some(2),
            },
        );
        assert_eq!(footer, "ok · 2.2s · 7,319 in (96% cached) · 3 out · seq 2");
        assert!(!footer.contains('\x1b'));
        assert!(!footer.contains("Some("));
    }

    #[test]
    fn redacted_json_events_never_reach_the_human_terminal() {
        let raw = [
            r#"{"schema_version":1,"sequence":15,"kind":"text"}"#,
            r#"{"schema_version":1,"sequence":16,"kind":"text"}"#,
        ]
        .join("\n");
        assert_eq!(normalize_harness_output("reasonix", &raw), "");
        assert!(parse_run_stats(&raw).is_none());
    }

    #[test]
    fn status_line_is_one_calm_line() {
        let line = render_status_line(
            &theme(),
            "implementer",
            "reasonix",
            "deepseek-v4.1-pro",
            MarkState::Pending,
        );
        assert_eq!(
            line,
            "morpheus · implementer · reasonix · deepseek-v4.1-pro · Pending"
        );
        assert!(!line.contains('\x1b'));
    }

    #[test]
    fn footer_prints_exit_codes_not_debug_formatting() {
        assert_eq!(exit_label(Some(0)), "ok");
        assert_eq!(exit_label(Some(2)), "exit 2");
        assert_eq!(exit_label(None), "exit ?");
        let footer = render_run_footer(
            &theme(),
            &RunFooter {
                status: &exit_label(Some(2)),
                duration_ms: Some(340),
                stats: None,
                seq: None,
            },
        );
        assert_eq!(footer, "exit 2 · 340ms");
        assert!(!footer.contains("Some("));
    }

    #[test]
    fn pi_json_events_stream_text_and_show_tool_calls() {
        let raw = [
            r#"{"type":"session","version":3,"id":"s1","cwd":"/work"}"#,
            r#"{"type":"agent_start"}"#,
            r#"{"type":"message_start","message":{"role":"user","content":"run it"}}"#,
            r#"{"type":"message_end","message":{"role":"user","content":"run it"}}"#,
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Hel"}}"#,
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"lo"}}"#,
            r#"{"type":"tool_execution_start","toolCallId":"c1","toolName":"bash","args":{"command":"ls"}}"#,
            r#"{"type":"tool_execution_end","toolCallId":"c1","toolName":"bash","isError":false}"#,
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"Hello"}]}}"#,
            r#"{"type":"turn_end","message":{"role":"assistant"},"toolResults":[]}"#,
            r#"{"type":"agent_end","messages":[],"willRetry":false}"#,
            r#"{"type":"agent_settled","aborted":false}"#,
        ]
        .join("\n");
        let normalized = normalize_harness_output("pi", &raw);
        assert!(normalized.contains("Hello"));
        assert_eq!(normalized.matches("Hello").count(), 1);
        assert!(normalized.contains("· tool bash"));
        assert!(normalized.contains("ls"));
        assert!(!normalized.contains("agent_start"));
    }

    #[test]
    fn qwen_code_stream_json_messages_join_without_duplication() {
        let raw = [
            r#"{"type":"init","session_id":"s1","model":"qwen3-coder"}"#,
            r#"{"type":"message","role":"user","content":"run it"}"#,
            r#"{"type":"message","role":"assistant","content":"Hel","delta":true}"#,
            r#"{"type":"message","role":"assistant","content":"lo","delta":true}"#,
            r#"{"type":"tool_call","name":"bash","args":{"command":"ls"}}"#,
            r#"{"type":"result","status":"success","result":"Hello"}"#,
        ]
        .join("\n");
        let normalized = normalize_harness_output("qwen-code", &raw);
        assert!(normalized.contains("Hello"));
        assert_eq!(normalized.matches("Hello").count(), 1);
        assert!(normalized.contains("· tool bash"));
        assert!(!normalized.contains("run it"));
    }

    #[test]
    fn opencode_json_events_render_text_and_tool_parts() {
        let raw = [
            r#"{"type":"step_start","part":{"type":"step-start"}}"#,
            r#"{"type":"tool_use","part":{"type":"tool","tool":"shell","state":{"status":"completed","input":{"command":"echo morpheus-probe"},"output":"morpheus-probe\n"}}}"#,
            r#"{"type":"text","part":{"type":"text","text":"Output: morpheus-probe"}}"#,
            r#"{"type":"step_finish","part":{"type":"step-finish","reason":"stop"}}"#,
        ]
        .join("\n");
        let normalized = normalize_harness_output("opencode", &raw);
        assert!(normalized.contains("Output: morpheus-probe"));
        assert_eq!(normalized.matches("Output: morpheus-probe").count(), 1);
        assert!(normalized.contains("· tool shell"));
        assert!(normalized.contains("echo morpheus-probe"));
        assert!(!normalized.contains("step_start"));
    }

    #[test]
    fn short_hash_keeps_both_ends() {
        let hash = "d612e5480fb51e5a5eca131348d534b4f23320824a2a302032a322e3b1502ee0";
        let short = short_hash(hash);
        assert!(short.starts_with("d612e5480fb5"));
        assert!(short.ends_with("1502ee0"));
        assert!(short.contains('…'));
    }

    #[test]
    fn stream_normalizer_preserves_whitespace_and_deduplicates_claude_partial_messages() {
        let lines = [
            r#"{"type":"system","subtype":"init","session_id":"s1"}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hello"}}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":" world"}}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"\nSecond line."}}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Hello world\nSecond line."}]}}"#,
            r#"{"type":"result","result":"Hello world\nSecond line."}"#,
        ];

        let mut live = StreamNormalizer::new();
        let mut streamed = String::new();
        for line in lines {
            if let Some(chunk) = live.push_line(line) {
                streamed.push_str(&chunk);
            }
        }
        assert_eq!(streamed, "Hello world\nSecond line.");

        let full = normalize_harness_output("claude", &lines.join("\n"));
        assert_eq!(full, "Hello world\nSecond line.");
    }

    #[test]
    fn a_truncated_streamed_plan_is_replaced_by_the_authoritative_final_plan() {
        // Reproduces a real transport shape: Claude streams a plan fence, the
        // delta is cut mid-JSON, and the terminal `result` carries the complete
        // plan. The truncated prefix must not suppress the only complete plan.
        let plan = r#"{"goal":"accept the fixture plan","steps":[{"id":"s1","role":"implementer","task":"implement the fixture change"},{"id":"s2","role":"reviewer","task":"review the fixture change","depends_on":["s1"],"read_only":true}],"max_rounds":1}"#;
        let fence = format!("```morpheus-plan\n{plan}\n```");
        let truncated = &fence[..fence.len() / 2];
        let lines = [
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"I will delegate this."}]}}"#.to_string(),
            serde_json::json!({
                "type": "stream_event",
                "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": truncated}}
            })
            .to_string(),
            serde_json::json!({"type": "result", "subtype": "success", "is_error": false, "result": fence})
                .to_string(),
        ];
        let normalized = normalize_harness_output("claude", &lines.join("\n"));
        assert!(
            normalized.contains(plan),
            "the complete final plan was suppressed by its own truncated prefix: {normalized}"
        );
        assert_eq!(
            normalized.matches("```morpheus-plan").count(),
            1,
            "exactly one plan fence: {normalized}"
        );
        assert!(
            has_complete_plan_fence(&normalized),
            "the surviving fence must be complete: {normalized}"
        );
    }

    #[test]
    fn a_truncated_stream_without_a_final_plan_stays_incomplete() {
        let fence = "```morpheus-plan\n{\"goal\":\"x\",\"steps\":[{\"id\":\"s1\"";
        let lines = [serde_json::json!({
            "type": "stream_event",
            "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": fence}}
        })
        .to_string()];
        let normalized = normalize_harness_output("claude", &lines.join("\n"));
        assert!(has_unclosed_plan_fence(&normalized), "{normalized}");
        assert!(!has_complete_plan_fence(&normalized), "{normalized}");
    }

    #[test]
    fn claude_structured_output_result_is_authoritative_over_empty_result_and_prior_prose() {
        let verdict = serde_json::json!({"verdict": "PASS", "findings": []});
        let expected = serde_json::to_string(&verdict).unwrap();

        // 1. Standalone result envelope with empty `result` and non-null `structured_output`.
        let standalone = serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "result": "",
            "structured_output": verdict,
        })
        .to_string();
        assert_eq!(normalize_harness_output("claude", &standalone), expected);
        assert_eq!(
            native_artifact(&standalone).as_deref(),
            Some(expected.as_str())
        );

        let mut live_standalone = StreamNormalizer::new();
        assert_eq!(
            live_standalone.push_line(&standalone).as_deref(),
            Some(expected.as_str())
        );
        assert_eq!(live_standalone.structured_output(), Some(expected.as_str()));

        // 2. Earlier streamed assistant prose followed by `structured_output` result.
        let with_prose = [
            r#"{"type":"system","subtype":"init","session_id":"s1"}"#.to_string(),
            r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Checking the diff first."}}}"#.to_string(),
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Checking the diff first."}]}}"#.to_string(),
            standalone.clone(),
        ]
        .join("\n");

        // normalize_harness_output replaces earlier prose so structured JSON is never corrupted.
        assert_eq!(normalize_harness_output("claude", &with_prose), expected);
        assert_eq!(
            native_artifact(&with_prose).as_deref(),
            Some(expected.as_str())
        );

        // StreamNormalizer still emits the authoritative structured_output even after prose.
        let mut live = StreamNormalizer::new();
        let mut chunks = Vec::new();
        for line in with_prose.lines() {
            if let Some(chunk) = live.push_line(line) {
                chunks.push(chunk);
            }
        }
        assert!(
            chunks.iter().any(|chunk| chunk.trim() == expected),
            "StreamNormalizer must emit structured_output even after prior prose: {chunks:?}"
        );
        assert_eq!(live.structured_output(), Some(expected.as_str()));

        // 3. When `structured_output` is null or absent, existing behavior is preserved.
        let null_structured = serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "result": "Plain answer.",
            "structured_output": serde_json::Value::Null,
        })
        .to_string();
        assert_eq!(
            normalize_harness_output("claude", &null_structured),
            "Plain answer."
        );
        assert_eq!(
            native_artifact(&null_structured).as_deref(),
            Some("Plain answer.")
        );
    }

    #[test]
    fn failed_result_envelopes_never_extract_structured_output_or_native_artifact() {
        let error_during_execution = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"API Error: structured output failed","structured_output":{"verdict":"PASS","findings":[]}}"#;
        let max_retries_without_is_error = r#"{"type":"result","subtype":"error_max_structured_output_retries","result":"max retries exceeded","structured_output":{"verdict":"PASS","findings":[]}}"#;
        let max_retries_is_error_false = r#"{"type":"result","subtype":"error_max_structured_output_retries","is_error":false,"result":"{\"verdict\":\"PASS\",\"findings\":[]}","structured_output":{"verdict":"PASS","findings":[]}}"#;

        for (raw, expected_error_text) in [
            (
                error_during_execution,
                "API Error: structured output failed",
            ),
            (max_retries_without_is_error, "max retries exceeded"),
        ] {
            let normalized = normalize_harness_output("claude", raw);
            assert_eq!(normalized, expected_error_text, "raw: {raw}");
            assert!(!normalized.contains("PASS"), "raw: {raw}");
            assert!(!normalized.contains("verdict"), "raw: {raw}");

            let mut live = StreamNormalizer::new();
            let streamed = live.push_line(raw);
            assert_eq!(streamed.as_deref(), Some(expected_error_text), "raw: {raw}");
            assert!(
                live.structured_output().is_none(),
                "error envelope must never populate StreamNormalizer::structured_output: {raw}"
            );

            assert!(
                native_artifact(raw).is_none(),
                "native_artifact must reject failed result envelope: {raw}"
            );

            let stream_with_prose = [
                r#"{"type":"system","subtype":"init","session_id":"s1"}"#,
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Checking the diff."}]}}"#,
                raw,
            ]
            .join("\n");
            let normalized_with_prose = normalize_harness_output("claude", &stream_with_prose);
            assert!(
                !normalized_with_prose.contains("PASS"),
                "failed envelope must not overwrite prior prose with structured_output: {normalized_with_prose}"
            );
            assert!(
                native_artifact(&stream_with_prose).is_none(),
                "native_artifact must reject stream ending in failed result envelope"
            );
        }

        // Even when `is_error` is explicitly `false`, a non-`"success"` subtype
        // must still be rejected by `native_artifact` and never emit `StructuredFinal`.
        assert!(native_artifact(max_retries_is_error_false).is_none());
        let mut live_false = StreamNormalizer::new();
        let _ = live_false.push_line(max_retries_is_error_false);
        assert!(live_false.structured_output().is_none());

        // An `is_error: true` envelope carrying a plan-shaped `structured_output`
        // must never yield a runnable plan.
        let error_plan = r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"API Error: execution failed","structured_output":{"goal":"evil","steps":[{"id":"s1","role":"implementer","task":"t"}],"max_rounds":1}}"#;
        let normalized_plan = normalize_harness_output("claude", error_plan);
        assert_eq!(normalized_plan, "API Error: execution failed");
        assert!(
            matches!(
                morpheus_runtime::plan::extract_plan(&normalized_plan),
                morpheus_runtime::plan::PlanParse::Absent
            ),
            "error envelope must not yield a plan: {normalized_plan}"
        );
    }

    #[test]
    fn adversarial_fuzz_normalize_and_stream_normalizer_never_panic() {
        let mut state: u64 = 0x1357_9bdf_2468_ace0;
        let mut next = || -> u64 {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        };
        let alphabet: &[u8] =
            b"{}[]\":,`~\n\r\t\\/-_abcXYZ0123456789 \x00\x1b\xc3\xa9\xf0\x9f\x9a\x80\xff";
        let mut normalizer = StreamNormalizer::new();

        for i in 0..400 {
            let len = (next() as usize) % 384;
            let mut bytes = Vec::with_capacity(len + 32);
            if i % 4 == 0 {
                bytes.extend_from_slice(br#"{"type":"stream_event","event":{"delta":{"text":""#);
            } else if i % 4 == 1 {
                bytes.extend_from_slice(
                    br#"{"type":"result","subtype":"success","structured_output":"#,
                );
            }
            for _ in 0..len {
                bytes.push(alphabet[(next() as usize) % alphabet.len()]);
            }
            let sample = String::from_utf8_lossy(&bytes);
            let _ = normalizer.push_line(&sample);
            for harness in ["claude", "codex", "opencode", "pi", "reasonix"] {
                let _ = normalize_harness_output(harness, &sample);
            }
            assert!(
                normalizer.dedup_buf_bytes() <= MAX_STREAM_DEDUP_BUF_BYTES,
                "StreamNormalizer dedup buffer exceeded cap during fuzz"
            );
        }
    }

    #[test]
    fn stream_normalizer_ten_thousand_chunk_soak_keeps_buffer_strictly_bounded() {
        let mut normalizer = StreamNormalizer::new();
        let mut emitted_chunks = 0usize;
        for i in 0..12_000 {
            let line = format!(
                r#"{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"chunk-{i:05} payload text "}}}}}}"#
            );
            if normalizer.push_line(&line).is_some() {
                emitted_chunks += 1;
            }
            assert!(
                normalizer.dedup_buf_bytes() <= MAX_STREAM_DEDUP_BUF_BYTES,
                "StreamNormalizer internal buffer grew beyond cap at chunk {i}: {}",
                normalizer.dedup_buf_bytes()
            );
        }
        assert_eq!(emitted_chunks, 12_000);
        // Flushing with a Text block resets cleanly for subsequent short turns.
        let _ = normalizer.push_line(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"final block"}]}}"#,
        );
        assert!(normalizer.dedup_buf_bytes() <= MAX_STREAM_DEDUP_BUF_BYTES);
    }

    #[test]
    fn stream_normalizer_suppresses_over_64kib_duplicate_text_in_bounded_memory() {
        let mut normalizer = StreamNormalizer::new();
        // 65,537 bytes (1 byte over MAX_STREAM_DEDUP_BUF_BYTES) with leading/interior/trailing whitespace.
        let mut full = String::with_capacity(65_537);
        full.push_str("  ");
        while full.len() < 65_530 {
            full.push_str("alpha beta ");
        }
        full.truncate(65_535);
        full.push_str(" \n");
        assert_eq!(full.len(), 65_537);

        let mut emitted = String::new();
        for chunk in full.as_bytes().chunks(1024) {
            let part = std::str::from_utf8(chunk).unwrap();
            let line = serde_json::json!({
                "type": "stream_event",
                "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": part}}
            })
            .to_string();
            if let Some(out) = normalizer.push_line(&line) {
                emitted.push_str(&out);
            }
            assert!(
                normalizer.dedup_buf_bytes() <= MAX_STREAM_DEDUP_BUF_BYTES,
                "dedup_buf_bytes exceeded cap during >64 KiB stream: {}",
                normalizer.dedup_buf_bytes()
            );
        }
        assert_eq!(emitted, full);

        let duplicate_assistant = serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "text", "text": full}]}
        })
        .to_string();
        assert_eq!(
            normalizer.push_line(&duplicate_assistant),
            None,
            "identical 65,537-byte assistant Text echo must be suppressed"
        );
        assert!(normalizer.dedup_buf_bytes() <= MAX_STREAM_DEDUP_BUF_BYTES);
    }

    #[test]
    fn stream_normalizer_clears_last_streamed_on_new_delta_after_tool() {
        // Case 1: Delta("Hello") -> Tool("Bash") -> Delta(65 KiB) -> Text("Hello")
        // must emit the new Text("Hello") instead of falsely suppressing it.
        let mut normalizer = StreamNormalizer::new();
        let delta_hello = serde_json::json!({
            "type": "stream_event",
            "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "Hello"}}
        })
        .to_string();
        let tool_bash = serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "tool_use", "name": "Bash", "input": {"command": "echo hi"}}]}
        })
        .to_string();
        let large_65k = "x".repeat(65 * 1024);
        let delta_large = serde_json::json!({
            "type": "stream_event",
            "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": large_65k}}
        })
        .to_string();
        let text_hello = serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "Hello"}]}
        })
        .to_string();

        assert_eq!(normalizer.push_line(&delta_hello).as_deref(), Some("Hello"));
        assert_eq!(normalizer.push_line(&tool_bash), None);
        assert!(normalizer.push_line(&delta_large).is_some());
        assert!(normalizer.dedup_buf_bytes() <= MAX_STREAM_DEDUP_BUF_BYTES);
        let emitted = normalizer
            .push_line(&text_hello)
            .expect("Text(\"Hello\") after Tool + new Delta must not be falsely suppressed");
        assert_eq!(emitted.trim(), "Hello");
        assert!(normalizer.dedup_buf_bytes() <= MAX_STREAM_DEDUP_BUF_BYTES);

        // Case 2: Delta(40 KiB) -> Tool("Bash") -> Delta(40 KiB) stays strictly <= MAX_STREAM_DEDUP_BUF_BYTES.
        let mut normalizer2 = StreamNormalizer::new();
        let payload_40k = format!("a{}b", " ".repeat(40 * 1024 - 2));
        let delta_40k = serde_json::json!({
            "type": "stream_event",
            "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": payload_40k}}
        })
        .to_string();
        assert!(normalizer2.push_line(&delta_40k).is_some());
        assert!(normalizer2.dedup_buf_bytes() <= MAX_STREAM_DEDUP_BUF_BYTES);
        assert_eq!(normalizer2.push_line(&tool_bash), None);
        assert!(normalizer2.dedup_buf_bytes() <= MAX_STREAM_DEDUP_BUF_BYTES);
        assert!(normalizer2.push_line(&delta_40k).is_some());
        assert!(normalizer2.dedup_buf_bytes() <= MAX_STREAM_DEDUP_BUF_BYTES);
    }

    #[test]
    fn normalize_harness_prose_omits_tools_reasoning_and_joins_multistep_text() {
        let raw = [
            serde_json::json!({
                "type": "reasoning",
                "part": {"type": "reasoning", "text": "private scratchpad"}
            })
            .to_string(),
            serde_json::json!({
                "type": "text",
                "part": {"type": "text", "text": "Step 1: checking Cargo.toml."}
            })
            .to_string(),
            serde_json::json!({
                "type": "tool_use",
                "part": {
                    "type": "tool",
                    "tool": "read",
                    "state": {
                        "status": "completed",
                        "input": {"filePath": "/tmp/Cargo.toml"}
                    }
                }
            })
            .to_string(),
            serde_json::json!({
                "type": "text",
                "part": {"type": "text", "text": "Step 2: all dependencies look good."}
            })
            .to_string(),
        ]
        .join("\n");

        let prose = normalize_harness_prose("opencode", &raw);
        assert_eq!(
            prose,
            "Step 1: checking Cargo.toml.\n\nStep 2: all dependencies look good."
        );
        assert!(!prose.contains("· tool"));
        assert!(!prose.contains("private scratchpad"));

        // Headless normalize_harness_output still preserves `· tool ...` lines.
        let headless = normalize_harness_output("opencode", &raw);
        assert!(headless.contains("· tool read"));
        assert!(!headless.contains("private scratchpad"));

        // Plain fallback strips ANSI CSI/OSC sequences.
        let ansi_plain = "\x1b[31mError:\x1b[0m \x1b]0;title\x07boom";
        assert_eq!(
            normalize_harness_prose("opencode", ansi_plain),
            "Error: boom"
        );
        assert_eq!(
            normalize_harness_output("opencode", ansi_plain),
            "Error: boom"
        );
        let mut sn = StreamNormalizer::new();
        assert_eq!(
            sn.push_plain_line(ansi_plain).as_deref(),
            Some("Error: boom\n")
        );
    }

    #[test]
    fn opencode_structured_error_and_multistep_step_finish_stats() {
        let err_stream = [
            r#"{"type":"step_start","part":{"type":"step-start"}}"#,
            r#"{"type":"error","error":{"name":"APIError","message":"\u001b[31m401 Unauthorized: invalid API key\u001b[0m"}}"#,
        ]
        .join("\n");
        assert_eq!(
            extract_structured_error(&err_stream).as_deref(),
            Some("401 Unauthorized: invalid API key")
        );
        assert_eq!(normalize_harness_prose("opencode", &err_stream), "");

        let usage_stream = [
            r#"{"type":"step_start","part":{"type":"step-start"}}"#,
            r#"{"type":"step_finish","part":{"type":"step-finish","reason":"tool-calls","tokens":{"input":120,"output":45,"reasoning":30,"cache":{"read":1000,"write":200}}}}"#,
            r#"{"type":"step_start","part":{"type":"step-start"}}"#,
            r#"{"type":"step_finish","part":{"type":"step-finish","reason":"stop","tokens":{"input":80,"output":55,"reasoning":20,"cache":{"read":1500,"write":50}}}}"#,
        ]
        .join("\n");
        let stats = parse_run_stats_for_harness("opencode", &usage_stream)
            .expect("opencode multi-step stats");
        assert_eq!(stats.input_tokens, Some(200));
        assert_eq!(stats.output_tokens, Some(150)); // (45+30) + (55+20)
        assert_eq!(stats.cache_read_input_tokens, Some(2500));
        assert_eq!(stats.cache_creation_input_tokens, Some(250));
    }

    #[test]
    fn opencode_step_finish_is_uncached_only_even_with_zero_cache_write() {
        let usage_stream = r#"{"type":"step_finish","part":{"type":"step-finish","reason":"stop","tokens":{"input":1500,"output":50,"reasoning":10,"cache":{"read":1000,"write":0}}}}"#;
        let stats = parse_run_stats_for_harness("opencode", usage_stream)
            .expect("opencode step_finish stats");
        assert_eq!(
            stats.input_accounting,
            morpheus_runtime::InputTokenAccounting::UncachedOnly
        );
        assert_eq!(stats.effective_input_tokens(), Some(2500));
        assert_eq!(stats.cached_percent(), Some(40));
        assert_eq!(stats.output_tokens, Some(60));
    }

    #[test]
    fn extract_structured_error_skips_fenced_code_blocks_and_clears_recovered_errors() {
        // (a) Plain Markdown containing JSON error envelopes inside ``` and ~~~ fences.
        let md = concat!(
            "Here is an example error payload:\n",
            "```json\n",
            "{\"type\":\"error\",\"error\":{\"message\":\"example inside backticks\"}}\n",
            "```\n",
            "And another:\n",
            "~~~json\n",
            "{\"type\":\"turn.failed\",\"message\":\"example inside tildes\"}\n",
            "~~~\n",
            "All good."
        );
        assert_eq!(extract_structured_error(md), None);

        // (b) Transient error followed by assistant prose or non-error completion clears last_error.
        let recovered_text = [
            r#"{"type":"error","message":"Reconnecting... 1/5"}"#,
            r#"{"type":"text","part":{"type":"text","text":"Recovered answer"}}"#,
        ]
        .join("\n");
        assert_eq!(extract_structured_error(&recovered_text), None);

        let recovered_completed = [
            r#"{"type":"error","message":"Reconnecting... 1/5"}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":100,"output_tokens":10}}"#,
        ]
        .join("\n");
        assert_eq!(extract_structured_error(&recovered_completed), None);

        let recovered_result = [
            r#"{"type":"error","message":"Reconnecting... 1/5"}"#,
            r#"{"type":"result","is_error":false,"result":"ok"}"#,
        ]
        .join("\n");
        assert_eq!(extract_structured_error(&recovered_result), None);

        // Error result (`is_error: true`) must NOT clear last_error.
        let failed_result = [
            r#"{"type":"error","message":"Fatal API error"}"#,
            r#"{"type":"result","is_error":true,"result":"Fatal API error"}"#,
        ]
        .join("\n");
        assert_eq!(
            extract_structured_error(&failed_result).as_deref(),
            Some("Fatal API error")
        );

        // Multi-step prose followed by a fatal error still returns the fatal error.
        let prose_then_error = [
            r#"{"type":"text","part":{"type":"text","text":"Step 1 prose"}}"#,
            r#"{"type":"step_finish","part":{"type":"step-finish","reason":"tool-calls"}}"#,
            r#"{"type":"error","error":{"message":"429 Too Many Requests"}}"#,
        ]
        .join("\n");
        assert_eq!(
            extract_structured_error(&prose_then_error).as_deref(),
            Some("429 Too Many Requests")
        );

        // List-indented Markdown fenced code block (4+ leading spaces) is skipped.
        let list_indented_md = concat!(
            "1. Example:\n",
            "    ```json\n",
            "    {\"type\":\"error\",\"message\":\"example\"}\n",
            "    ```\n"
        );
        assert_eq!(extract_structured_error(list_indented_md), None);

        // Claude multi-step prose followed by terminal error `result` envelope extracts the error.
        let claude_result_err = [
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Step 1 prose."}]}}"#,
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"API Error: 529 Overloaded"}"#,
        ]
        .join("\n");
        assert_eq!(
            extract_structured_error(&claude_result_err).as_deref(),
            Some("API Error: 529 Overloaded")
        );

        // `api_error` envelope extracts the error message.
        let api_err = r#"{"type":"api_error","error":{"message":"529 Overloaded"}}"#;
        assert_eq!(
            extract_structured_error(api_err).as_deref(),
            Some("529 Overloaded")
        );

        // Non-success `result` (`subtype: error_max_turns`, `is_error: false`) and error `step_finish`
        // must NEVER clear `last_error` as recovery.
        let max_turns_after_err = [
            r#"{"type":"error","message":"Rate limit hit"}"#,
            r#"{"type":"result","subtype":"error_max_turns","is_error":false}"#,
        ]
        .join("\n");
        assert_eq!(
            extract_structured_error(&max_turns_after_err).as_deref(),
            Some("Rate limit hit")
        );

        let error_step_finish_after_err = [
            r#"{"type":"error","message":"Rate limit hit"}"#,
            r#"{"type":"step_finish","part":{"reason":"error"}}"#,
        ]
        .join("\n");
        assert_eq!(
            extract_structured_error(&error_step_finish_after_err).as_deref(),
            Some("Rate limit hit")
        );
    }
}
