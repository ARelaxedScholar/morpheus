//! Cumulative, per-harness/per-model token accounting across turns and switches.
//!
//! Billed/reported tokens from providers are kept strictly separate from
//! character-estimated handoff payload overhead (`~tok`), and turns whose
//! harness reports no token metadata are counted as `unreported_turns` instead
//! of inventing numbers.

use crate::acp::ContextUsage;
use crate::handoff::HandoffAudit;
use serde::{Deserialize, Serialize};

/// Whether a harness/provider's reported `input_tokens` already includes
/// cached input tokens (`CacheInclusive`, e.g. OpenAI/Codex/Reasonix) or
/// excludes cache-read and cache-creation tokens (`UncachedOnly`, e.g.
/// Anthropic/Claude).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputTokenAccounting {
    /// `input_tokens` already includes `cached_input_tokens` (OpenAI / Codex / Reasonix).
    #[default]
    CacheInclusive,
    /// `input_tokens` is uncached-only; effective input is
    /// `input_tokens + cached_input_tokens + cache_creation_input_tokens` (Anthropic / Claude).
    UncachedOnly,
}

/// Canonical input-token accounting semantics for a known harness name.
pub fn input_accounting_for_harness(harness: &str) -> InputTokenAccounting {
    match harness.trim().to_ascii_lowercase().as_str() {
        "claude" | "anthropic" | "opencode" => InputTokenAccounting::UncachedOnly,
        _ => InputTokenAccounting::CacheInclusive,
    }
}

/// Exact token counts reported by a provider or harness.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cached_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
}

impl TokenTotals {
    pub fn is_zero(&self) -> bool {
        self.input_tokens == 0
            && self.output_tokens == 0
            && self.cached_input_tokens == 0
            && self.cache_creation_input_tokens == 0
    }

    /// Effective input tokens under explicit provider semantics.
    ///
    /// Strictly monotonically non-decreasing in every field.
    pub fn effective_input_with(&self, mode: InputTokenAccounting) -> u64 {
        match mode {
            InputTokenAccounting::UncachedOnly => self
                .input_tokens
                .saturating_add(self.cached_input_tokens)
                .saturating_add(self.cache_creation_input_tokens),
            InputTokenAccounting::CacheInclusive => self
                .input_tokens
                .max(self.cached_input_tokens)
                .saturating_add(self.cache_creation_input_tokens),
        }
    }

    /// Effective input tokens under the default `CacheInclusive` semantics.
    pub fn effective_input_tokens(&self) -> u64 {
        self.effective_input_with(InputTokenAccounting::CacheInclusive)
    }

    pub fn total_tokens_with(&self, mode: InputTokenAccounting) -> u64 {
        self.effective_input_with(mode)
            .saturating_add(self.output_tokens)
    }

    pub fn total_tokens(&self) -> u64 {
        self.total_tokens_with(InputTokenAccounting::CacheInclusive)
    }

    pub fn cached_percent_with(&self, mode: InputTokenAccounting) -> Option<u64> {
        if self.cached_input_tokens == 0 {
            return None;
        }
        let denom = self.effective_input_with(mode);
        if denom == 0 {
            return None;
        }
        let pct =
            ((self.cached_input_tokens as u128) * 100 + (denom as u128) / 2) / (denom as u128);
        Some(pct.min(100) as u64)
    }

    pub fn cached_percent(&self) -> Option<u64> {
        self.cached_percent_with(InputTokenAccounting::CacheInclusive)
    }

    pub fn saturating_add(&self, other: Self) -> Self {
        Self {
            input_tokens: self.input_tokens.saturating_add(other.input_tokens),
            output_tokens: self.output_tokens.saturating_add(other.output_tokens),
            cached_input_tokens: self
                .cached_input_tokens
                .saturating_add(other.cached_input_tokens),
            cache_creation_input_tokens: self
                .cache_creation_input_tokens
                .saturating_add(other.cache_creation_input_tokens),
        }
    }

    pub fn saturating_sub(&self, earlier: Self) -> Self {
        Self {
            input_tokens: self.input_tokens.saturating_sub(earlier.input_tokens),
            output_tokens: self.output_tokens.saturating_sub(earlier.output_tokens),
            cached_input_tokens: self
                .cached_input_tokens
                .saturating_sub(earlier.cached_input_tokens),
            cache_creation_input_tokens: self
                .cache_creation_input_tokens
                .saturating_sub(earlier.cache_creation_input_tokens),
        }
    }
}

/// Compute the exact per-turn delta from two cumulative thread totals (e.g.
/// Codex `thread/tokenUsage/updated` `total`).
///
/// - If `current == previous`: returns zero (no double-counting on duplicate
///   notifications or zero-token turns).
/// - If either monotonic primary total (`input_tokens` or `output_tokens`)
///   decreased (`current < previous`): the backend started a new/reset thread,
///   so `current` is the new turn's full delta.
/// - Otherwise: returns the exact component-wise saturating `current - previous`
///   so a transient dip in `cached_input_tokens` or `cache_creation_input_tokens`
///   never triggers a bogus full reset or double-counts prior tokens.
pub fn thread_total_delta(previous: TokenTotals, current: TokenTotals) -> TokenTotals {
    if current == previous {
        return TokenTotals::default();
    }
    let primary_reset = current.input_tokens < previous.input_tokens
        || current.output_tokens < previous.output_tokens;
    if primary_reset {
        current
    } else {
        current.saturating_sub(previous)
    }
}

/// Accumulates streaming [`ContextUsage`] updates within a single assistant turn.
///
/// - When the harness supplies cumulative `thread_total` snapshots (Codex),
///   keeps the latest `thread_total` and computes the exact delta against the
///   previous thread baseline at turn end.
/// - When `thread_total` is absent (multi-step ACP turns), accumulates per-step
///   token counts with `saturating_add` while keeping the latest context-window
///   occupancy and window size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TurnUsageAccumulator {
    saw_event: bool,
    step_tokens: TokenTotals,
    latest_thread_total: Option<TokenTotals>,
    latest_context_used: Option<u64>,
    latest_window_tokens: Option<u64>,
    latest_raw: Option<ContextUsage>,
    provably_uncached_only: bool,
}

impl TurnUsageAccumulator {
    pub fn push(&mut self, mut usage: ContextUsage) {
        self.saw_event = true;
        if usage.window_tokens.is_some() {
            self.latest_window_tokens = usage.window_tokens;
        } else {
            usage.window_tokens = self.latest_window_tokens;
        }
        self.latest_raw = Some(usage);
        self.latest_context_used = Some(usage.used_tokens());
        if let Some(total) = usage.thread_total {
            self.latest_thread_total = Some(total);
        } else {
            if usage.cached_input_tokens > 0 && usage.total_tokens > 0 {
                let uncached_sum = (usage.input_tokens as u128)
                    + (usage.output_tokens as u128)
                    + (usage.cached_input_tokens as u128);
                if (usage.total_tokens as u128) >= uncached_sum {
                    self.provably_uncached_only = true;
                }
            }
            self.step_tokens = self.step_tokens.saturating_add(TokenTotals {
                input_tokens: usage.input_tokens,
                output_tokens: usage.output_tokens,
                cached_input_tokens: usage.cached_input_tokens,
                cache_creation_input_tokens: usage.cache_creation_input_tokens,
            });
        }
    }

    pub fn latest(&self) -> Option<ContextUsage> {
        self.latest_raw
    }

    pub fn finish(
        self,
        prev_thread_total: Option<&mut TokenTotals>,
        accounting: InputTokenAccounting,
    ) -> Option<TurnUsage> {
        if !self.saw_event {
            return None;
        }
        let tokens = match (self.latest_thread_total, prev_thread_total) {
            (Some(total), Some(prev)) => {
                let delta = thread_total_delta(*prev, total);
                let primary_reset = total.input_tokens < prev.input_tokens
                    || total.output_tokens < prev.output_tokens;
                if primary_reset {
                    *prev = total;
                } else {
                    *prev = TokenTotals {
                        input_tokens: total.input_tokens,
                        output_tokens: total.output_tokens,
                        cached_input_tokens: prev
                            .cached_input_tokens
                            .max(total.cached_input_tokens),
                        cache_creation_input_tokens: prev
                            .cache_creation_input_tokens
                            .max(total.cache_creation_input_tokens),
                    };
                }
                delta
            }
            (Some(total), None) => total,
            (None, _) => self.step_tokens,
        };
        let effective_accounting = if self.provably_uncached_only {
            InputTokenAccounting::UncachedOnly
        } else {
            accounting
        };
        let context_used = self
            .latest_raw
            .map(|u| u.used_tokens_with(effective_accounting))
            .or(self.latest_context_used);
        Some(TurnUsage {
            tokens,
            context_used,
            window_tokens: self.latest_window_tokens,
            accounting: Some(effective_accounting),
        })
    }
}

/// Token usage captured for one completed assistant turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnUsage {
    pub tokens: TokenTotals,
    /// Latest context-window occupancy reported for the turn, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_used: Option<u64>,
    /// Model context window reported by the harness, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_tokens: Option<u64>,
    /// Explicit input-token accounting mode for this turn. When `None`,
    /// `SessionUsageLedger::record_turn` derives it from the harness name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accounting: Option<InputTokenAccounting>,
}

/// Cumulative usage for one `(harness, model)` pair inside a session.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessUsageBucket {
    pub harness: String,
    pub model: String,
    pub turns: u64,
    pub unreported_turns: u64,
    pub tokens: TokenTotals,
    /// Strictly additive, monotonically non-decreasing effective input tokens
    /// accumulated per turn using each turn's explicit accounting semantics.
    #[serde(default)]
    pub effective_input_tokens: u64,
    /// Estimated tokens injected into this harness via delivered handoff packets.
    pub handoff_in_tokens_est: u64,
    pub handoff_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_context_used: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_tokens: Option<u64>,
}

impl HarnessUsageBucket {
    pub fn cached_percent(&self) -> Option<u64> {
        let cached = self.tokens.cached_input_tokens;
        let denom = self.effective_input_tokens;
        if cached == 0 || denom == 0 {
            return None;
        }
        let pct = ((cached as u128) * 100 + (denom as u128) / 2) / (denom as u128);
        Some(pct.min(100) as u64)
    }
}

/// Accounting record for one delivered handoff across harnesses/models.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffAccountingRecord {
    pub from_harness: String,
    pub to_harness: String,
    pub packet_sha256: String,
    pub wire_tokens_est: u64,
    pub folded_tokens_est: u64,
    pub verbatim_messages: usize,
    pub folded_messages: usize,
    pub truncated_messages: usize,
}

/// Session-wide token accounting across turns and harness/model switches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUsageLedger {
    buckets: Vec<HarnessUsageBucket>,
    handoffs: Vec<HandoffAccountingRecord>,
}

impl SessionUsageLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.buckets.is_empty() && self.handoffs.is_empty()
    }

    pub fn buckets(&self) -> &[HarnessUsageBucket] {
        &self.buckets
    }

    pub fn handoffs(&self) -> &[HandoffAccountingRecord] {
        &self.handoffs
    }

    pub fn switch_count(&self) -> usize {
        self.handoffs.len()
    }

    pub fn record_turn(&mut self, harness: &str, model: &str, usage: Option<TurnUsage>) {
        let default_mode = input_accounting_for_harness(harness);
        let bucket = self.bucket_mut(harness, model);
        bucket.turns = bucket.turns.saturating_add(1);
        match usage {
            Some(u) if !u.tokens.is_zero() => {
                let mode = u.accounting.unwrap_or(default_mode);
                let turn_eff_in = u.tokens.effective_input_with(mode);
                bucket.tokens = bucket.tokens.saturating_add(u.tokens);
                bucket.effective_input_tokens =
                    bucket.effective_input_tokens.saturating_add(turn_eff_in);
                if u.context_used.is_some() {
                    bucket.last_context_used = u.context_used;
                }
                if u.window_tokens.is_some() {
                    bucket.window_tokens = u.window_tokens;
                }
            }
            Some(u) => {
                bucket.unreported_turns = bucket.unreported_turns.saturating_add(1);
                if u.context_used.is_some() {
                    bucket.last_context_used = u.context_used;
                }
                if u.window_tokens.is_some() {
                    bucket.window_tokens = u.window_tokens;
                }
            }
            None => {
                bucket.unreported_turns = bucket.unreported_turns.saturating_add(1);
            }
        }
    }

    pub fn record_handoff(&mut self, audit: &HandoffAudit, target_model: &str) {
        self.handoffs.push(HandoffAccountingRecord {
            from_harness: audit.source_harness.clone(),
            to_harness: audit.target_harness.clone(),
            packet_sha256: audit.packet_sha256.clone(),
            wire_tokens_est: audit.wire_tokens_est,
            folded_tokens_est: audit.folded_tokens_est,
            verbatim_messages: audit.verbatim_messages,
            folded_messages: audit.folded_messages,
            truncated_messages: audit.truncated_messages,
        });
        let bucket = self.bucket_mut(&audit.target_harness, target_model);
        bucket.handoff_count = bucket.handoff_count.saturating_add(1);
        bucket.handoff_in_tokens_est = bucket
            .handoff_in_tokens_est
            .saturating_add(audit.wire_tokens_est);
    }

    pub fn totals(&self) -> TokenTotals {
        self.buckets.iter().fold(TokenTotals::default(), |acc, b| {
            acc.saturating_add(b.tokens)
        })
    }

    /// Sum of per-bucket effective input tokens (strictly monotonic and additive
    /// across mixed Anthropic/OpenAI/Codex/custom harnesses).
    pub fn total_effective_input_tokens(&self) -> u64 {
        self.buckets
            .iter()
            .fold(0u64, |acc, b| acc.saturating_add(b.effective_input_tokens))
    }

    pub fn total_tokens(&self) -> u64 {
        self.total_effective_input_tokens()
            .saturating_add(self.totals().output_tokens)
    }

    pub fn total_cached_percent(&self) -> Option<u64> {
        let cached = self.totals().cached_input_tokens;
        let denom = self.total_effective_input_tokens();
        if cached == 0 || denom == 0 {
            return None;
        }
        let pct = ((cached as u128) * 100 + (denom as u128) / 2) / (denom as u128);
        Some(pct.min(100) as u64)
    }

    pub fn total_turns(&self) -> u64 {
        self.buckets
            .iter()
            .fold(0u64, |acc, b| acc.saturating_add(b.turns))
    }

    pub fn total_unreported_turns(&self) -> u64 {
        self.buckets
            .iter()
            .fold(0u64, |acc, b| acc.saturating_add(b.unreported_turns))
    }

    pub fn total_handoff_wire_tokens_est(&self) -> u64 {
        self.handoffs
            .iter()
            .fold(0u64, |acc, h| acc.saturating_add(h.wire_tokens_est))
    }

    pub fn bucket_for(&self, harness: &str, model: &str) -> Option<&HarnessUsageBucket> {
        let model_key = normalize_model_key(model);
        self.buckets
            .iter()
            .find(|b| b.harness == harness && b.model == model_key)
    }

    /// Compact one-line summary for `/status` or top bar.
    pub fn format_compact_summary(&self) -> Option<String> {
        let totals = self.totals();
        let turns = self.total_turns();
        if turns == 0 && self.handoffs.is_empty() {
            return None;
        }
        let mut parts = Vec::new();
        if !totals.is_zero() {
            let eff_in = self.total_effective_input_tokens();
            let mut in_part = format!("{} in", format_compact_tokens(eff_in));
            if let Some(pct) = self.total_cached_percent() {
                in_part.push_str(&format!(" ({pct}% cached)"));
            }
            parts.push(in_part);
            parts.push(format!(
                "{} out",
                format_compact_tokens(totals.output_tokens)
            ));
            let unreported = self.total_unreported_turns();
            if unreported > 0 {
                parts.push(format!("{unreported} unreported"));
            }
        } else if turns > 0 {
            parts.push(format!("{turns} turns (usage unreported)"));
        }
        if !self.handoffs.is_empty() {
            parts.push(format!(
                "{} {} (~{} handoff)",
                self.handoffs.len(),
                if self.handoffs.len() == 1 {
                    "switch"
                } else {
                    "switches"
                },
                format_compact_tokens(self.total_handoff_wire_tokens_est()),
            ));
        }
        Some(parts.join(" · "))
    }

    /// Multi-line breakdown for `/usage`.
    pub fn format_report(&self) -> String {
        if self.is_empty() {
            return "No turns or handoffs recorded in this session yet.".to_string();
        }
        let totals = self.totals();
        let mut lines = Vec::new();

        let eff_in = self.total_effective_input_tokens();
        let mut total_line = format!("total     {} in", format_grouped(eff_in));
        if totals.cached_input_tokens > 0 {
            if let Some(pct) = self.total_cached_percent() {
                total_line.push_str(&format!(
                    " ({} cached, {pct}%)",
                    format_grouped(totals.cached_input_tokens)
                ));
            } else {
                total_line.push_str(&format!(
                    " ({} cached)",
                    format_grouped(totals.cached_input_tokens)
                ));
            }
        }
        if totals.cache_creation_input_tokens > 0 {
            total_line.push_str(&format!(
                " · {} cache-write",
                format_grouped(totals.cache_creation_input_tokens)
            ));
        }
        total_line.push_str(&format!(
            " · {} out · {} total",
            format_grouped(totals.output_tokens),
            format_grouped(self.total_tokens())
        ));
        lines.push(total_line);
        lines.push(format!(
            "turns     {} ({} reported, {} unreported)",
            self.total_turns(),
            self.total_turns()
                .saturating_sub(self.total_unreported_turns()),
            self.total_unreported_turns(),
        ));
        if !self.handoffs.is_empty() {
            lines.push(format!(
                "switches  {} · ~{} tok wire handoff overhead",
                self.handoffs.len(),
                format_grouped(self.total_handoff_wire_tokens_est()),
            ));
        }

        if !self.buckets.is_empty() {
            lines.push(String::new());
            lines.push("by harness / model:".to_string());
            for b in &self.buckets {
                let label = if b.model == "(default)" {
                    b.harness.clone()
                } else {
                    format!("{}/{}", b.harness, b.model)
                };
                let mut detail = if !b.tokens.is_zero() {
                    let b_in = b.effective_input_tokens;
                    let mut s = format!("{} turns · {} in", b.turns, format_grouped(b_in));
                    if let Some(pct) = b.cached_percent() {
                        s.push_str(&format!(" ({pct}% cached)"));
                    }
                    if b.tokens.cache_creation_input_tokens > 0 {
                        s.push_str(&format!(
                            " · {} cw",
                            format_grouped(b.tokens.cache_creation_input_tokens)
                        ));
                    }
                    s.push_str(&format!(
                        " · {} out",
                        format_grouped(b.tokens.output_tokens)
                    ));
                    s
                } else {
                    format!("{} turns · usage not reported by harness", b.turns)
                };
                if b.unreported_turns > 0 && !b.tokens.is_zero() {
                    detail.push_str(&format!(" ({} unreported)", b.unreported_turns));
                }
                if b.handoff_count > 0 {
                    detail.push_str(&format!(
                        " · +~{} handoff",
                        format_compact_tokens(b.handoff_in_tokens_est)
                    ));
                }
                if let Some(ctx) = b.last_context_used {
                    if let Some(win) = b.window_tokens.filter(|w| *w > 0) {
                        detail.push_str(&format!(
                            " · ctx {}/{}",
                            format_compact_tokens(ctx),
                            format_compact_tokens(win)
                        ));
                    } else {
                        detail.push_str(&format!(" · ctx {}", format_compact_tokens(ctx)));
                    }
                }
                lines.push(format!("  {label:<28} {detail}"));
            }
        }

        if !self.handoffs.is_empty() {
            lines.push(String::new());
            lines.push("handoffs:".to_string());
            for h in &self.handoffs {
                let short_sha: String = h.packet_sha256.chars().take(8).collect();
                let mut row = format!(
                    "  {} -> {}  ~{} tok wire ({} msgs)",
                    h.from_harness,
                    h.to_harness,
                    format_grouped(h.wire_tokens_est),
                    h.verbatim_messages,
                );
                if h.folded_messages > 0 {
                    row.push_str(&format!(
                        " · {} folded (~{} tok by handle)",
                        h.folded_messages,
                        format_grouped(h.folded_tokens_est)
                    ));
                }
                if h.truncated_messages > 0 {
                    row.push_str(&format!(" · {} clamped", h.truncated_messages));
                }
                row.push_str(&format!(" · sha256:{short_sha}"));
                lines.push(row);
            }
        }

        if self.total_unreported_turns() > 0 {
            lines.push(String::new());
            lines.push(
                "note: unreported turns come from harnesses that did not emit token metadata; Morpheus never fabricates billed counts."
                    .to_string(),
            );
        }

        lines.join("\n")
    }

    fn bucket_mut(&mut self, harness: &str, model: &str) -> &mut HarnessUsageBucket {
        let model_key = normalize_model_key(model);
        if let Some(idx) = self
            .buckets
            .iter()
            .position(|b| b.harness == harness && b.model == model_key)
        {
            return &mut self.buckets[idx];
        }
        let idx = self.buckets.len();
        self.buckets.push(HarnessUsageBucket {
            harness: harness.to_string(),
            model: model_key,
            ..Default::default()
        });
        &mut self.buckets[idx]
    }
}

fn normalize_model_key(model: &str) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        "(default)".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.2}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

pub fn format_grouped(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        let rem = bytes.len() - i;
        if i > 0 && rem.is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handoff::{HandoffMessage, HandoffPacket};
    use morpheus_core::MarkState;

    #[test]
    fn accumulates_across_harnesses_and_switches_without_inventing_unreported() {
        let mut ledger = SessionUsageLedger::new();
        ledger.record_turn(
            "claude",
            "claude-sonnet-4-5",
            Some(TurnUsage {
                tokens: TokenTotals {
                    input_tokens: 120,
                    output_tokens: 400,
                    cached_input_tokens: 4_000,
                    cache_creation_input_tokens: 880,
                },
                context_used: Some(5_000),
                window_tokens: Some(200_000),
                accounting: None,
            }),
        );
        let packet = HandoffPacket::new(
            "fix auth",
            vec!["sha256:aaa".into()],
            MarkState::Pending,
            "claude",
            "codex",
        )
        .with_conversation([
            HandoffMessage::new("user", "fix auth"),
            HandoffMessage::new("assistant", "inspecting"),
        ]);
        let audit = packet.audit(None);
        ledger.record_handoff(&audit, "gpt-5-codex");
        ledger.record_turn(
            "codex",
            "gpt-5-codex",
            Some(TurnUsage {
                tokens: TokenTotals {
                    input_tokens: 3_000,
                    output_tokens: 600,
                    cached_input_tokens: 1_500,
                    cache_creation_input_tokens: 0,
                },
                context_used: Some(3_600),
                window_tokens: Some(128_000),
                accounting: None,
            }),
        );
        ledger.record_turn("custom-cli", "", None);

        assert_eq!(ledger.total_turns(), 3);
        assert_eq!(ledger.total_unreported_turns(), 1);
        assert_eq!(ledger.switch_count(), 1);
        assert_eq!(ledger.totals().output_tokens, 1_000);
        // Mixed Anthropic (5000 eff in) + Codex (3000 eff in) must equal 8000, never 9500.
        assert_eq!(ledger.total_effective_input_tokens(), 8_000);
        assert_eq!(ledger.total_tokens(), 9_000);
        assert_eq!(ledger.total_cached_percent(), Some(69));
        let claude = ledger.bucket_for("claude", "claude-sonnet-4-5").unwrap();
        assert_eq!(claude.effective_input_tokens, 5_000);
        assert_eq!(claude.cached_percent(), Some(80));
        let codex = ledger.bucket_for("codex", "gpt-5-codex").unwrap();
        assert_eq!(codex.effective_input_tokens, 3_000);
        assert_eq!(codex.cached_percent(), Some(50));
        assert_eq!(codex.handoff_count, 1);
        assert_eq!(codex.handoff_in_tokens_est, audit.wire_tokens_est);

        // INV-UA-2: mixed session compact summary must disclose unreported turns.
        let compact = ledger.format_compact_summary().unwrap();
        assert!(
            compact.contains("1 unreported"),
            "compact summary must disclose unreported turns in mixed session: {compact}"
        );

        let report = ledger.format_report();
        assert!(report.contains("claude/claude-sonnet-4-5"));
        assert!(report.contains("codex/gpt-5-codex"));
        assert!(report.contains("usage not reported by harness"));
        assert!(report.contains("claude -> codex"));
    }

    #[test]
    fn inv_ua_1_anthropic_uncached_greater_than_cached_and_strict_monotonicity() {
        let mut ledger = SessionUsageLedger::new();
        // Failure 1: Anthropic turn with input=2000 (uncached), cached=1000, cw=0 -> 3000 eff in, 33% cached.
        ledger.record_turn(
            "claude",
            "claude-sonnet-4-5",
            Some(TurnUsage {
                tokens: TokenTotals {
                    input_tokens: 2_000,
                    output_tokens: 100,
                    cached_input_tokens: 1_000,
                    cache_creation_input_tokens: 0,
                },
                context_used: None,
                window_tokens: None,
                accounting: None,
            }),
        );
        let b = ledger.bucket_for("claude", "claude-sonnet-4-5").unwrap();
        assert_eq!(b.effective_input_tokens, 3_000);
        assert_eq!(b.cached_percent(), Some(33));

        // Failure 2: Non-monotonic sequence on any harness must NEVER decrease totals.
        let mut mono = SessionUsageLedger::new();
        mono.record_turn(
            "claude",
            "claude-sonnet-4-5",
            Some(TurnUsage {
                tokens: TokenTotals {
                    input_tokens: 100,
                    output_tokens: 10,
                    cached_input_tokens: 500,
                    cache_creation_input_tokens: 0,
                },
                context_used: None,
                window_tokens: None,
                accounting: None,
            }),
        );
        let before_in = mono.total_effective_input_tokens();
        let before_tot = mono.total_tokens();
        assert_eq!(before_in, 600);

        mono.record_turn(
            "claude",
            "claude-sonnet-4-5",
            Some(TurnUsage {
                tokens: TokenTotals {
                    input_tokens: 450,
                    output_tokens: 20,
                    cached_input_tokens: 0,
                    cache_creation_input_tokens: 0,
                },
                context_used: None,
                window_tokens: None,
                accounting: None,
            }),
        );
        assert_eq!(mono.total_effective_input_tokens(), 1_050);
        assert!(mono.total_effective_input_tokens() >= before_in);
        assert!(mono.total_tokens() >= before_tot);
    }

    #[test]
    fn inv_ua_3_and_hr_4_overflow_safety_and_utf8_hash_truncation() {
        let mut ledger = SessionUsageLedger::new();
        let max_audit = HandoffAudit {
            packet_sha256: "éééééééééé".into(), // multi-byte UTF-8 crossing byte 8
            source_harness: "claude".into(),
            target_harness: "codex".into(),
            wire_chars: 10,
            wire_tokens_est: u64::MAX,
            reference_chars: 10,
            reference_tokens_est: 3,
            verbatim_messages: 1,
            folded_messages: 0,
            folded_chars: 0,
            folded_tokens_est: 0,
            truncated_messages: 0,
            truncated_chars: 0,
            handle_count: 0,
            has_packet_receipt: false,
            packet_receipt: None,
            latest_mark_state: "Pending".into(),
            not_transferred: Vec::new(),
        };
        ledger.record_handoff(&max_audit, "gpt-5");
        ledger.record_handoff(&max_audit, "gpt-5");
        assert_eq!(ledger.total_handoff_wire_tokens_est(), u64::MAX);

        // Overflow-safe turn counts across buckets.
        ledger.buckets[0].turns = u64::MAX;
        ledger.buckets[0].unreported_turns = u64::MAX;
        ledger.record_turn("other", "m", None);
        assert_eq!(ledger.total_turns(), u64::MAX);
        assert_eq!(ledger.total_unreported_turns(), u64::MAX);

        // Must not panic on multi-byte UTF-8 hash truncation.
        let report = ledger.format_report();
        assert!(report.contains("sha256:éééééééé"));
    }

    #[test]
    fn inv_ua_4_codex_delta_zero_delta_and_thread_reset() {
        let t1 = TokenTotals {
            input_tokens: 1_000,
            output_tokens: 200,
            cached_input_tokens: 400,
            cache_creation_input_tokens: 0,
        };
        let t2 = TokenTotals {
            input_tokens: 2_500,
            output_tokens: 550,
            cached_input_tokens: 1_400,
            cache_creation_input_tokens: 0,
        };
        // Normal monotonic advance.
        let delta = thread_total_delta(t1, t2);
        assert_eq!(delta.input_tokens, 1_500);
        assert_eq!(delta.output_tokens, 350);
        assert_eq!(delta.cached_input_tokens, 1_000);

        // Duplicate / zero-delta update must return zero (never fall back to prior `last`).
        let mut prev = t2;
        let mut acc = TurnUsageAccumulator::default();
        acc.push(ContextUsage {
            input_tokens: 999,
            output_tokens: 111,
            cached_input_tokens: 500,
            cache_creation_input_tokens: 0,
            total_tokens: 1_110,
            window_tokens: Some(128_000),
            thread_total: Some(t2),
        });
        let dup = acc
            .finish(Some(&mut prev), InputTokenAccounting::CacheInclusive)
            .unwrap();
        assert!(
            dup.tokens.is_zero(),
            "zero-delta must not double-count last"
        );
        assert_eq!(prev, t2);

        // Thread reset (total < prev) must treat new total as the turn's delta and reset baseline.
        let reset_total = TokenTotals {
            input_tokens: 400,
            output_tokens: 80,
            cached_input_tokens: 0,
            cache_creation_input_tokens: 0,
        };
        let mut acc2 = TurnUsageAccumulator::default();
        acc2.push(ContextUsage {
            input_tokens: 400,
            output_tokens: 80,
            cached_input_tokens: 0,
            cache_creation_input_tokens: 0,
            total_tokens: 480,
            window_tokens: Some(128_000),
            thread_total: Some(reset_total),
        });
        let after_reset = acc2
            .finish(Some(&mut prev), InputTokenAccounting::CacheInclusive)
            .unwrap();
        assert_eq!(after_reset.tokens, reset_total);
        assert_eq!(prev, reset_total);
    }

    #[test]
    fn inv_ua_5_acp_multi_step_turn_accumulates_all_steps() {
        let mut acc = TurnUsageAccumulator::default();
        acc.push(ContextUsage {
            input_tokens: 1_000,
            output_tokens: 150,
            cached_input_tokens: 200,
            cache_creation_input_tokens: 0,
            total_tokens: 1_150,
            window_tokens: Some(200_000),
            thread_total: None,
        });
        acc.push(ContextUsage {
            input_tokens: 1_400,
            output_tokens: 250,
            cached_input_tokens: 900,
            cache_creation_input_tokens: 0,
            total_tokens: 1_650,
            window_tokens: Some(200_000),
            thread_total: None,
        });
        let finished = acc
            .finish(None, InputTokenAccounting::CacheInclusive)
            .unwrap();
        assert_eq!(finished.tokens.input_tokens, 2_400);
        assert_eq!(finished.tokens.output_tokens, 400);
        assert_eq!(finished.tokens.cached_input_tokens, 1_100);
        assert_eq!(finished.context_used, Some(1_650));
        assert_eq!(finished.window_tokens, Some(200_000));
    }

    #[test]
    fn inv_ua_2_compact_summary_modes() {
        // Empty ledger returns None.
        let mut ledger = SessionUsageLedger::new();
        assert!(ledger.format_compact_summary().is_none());

        // All reported: must NOT mention unreported.
        ledger.record_turn(
            "claude",
            "claude-sonnet-4-5",
            Some(TurnUsage {
                tokens: TokenTotals {
                    input_tokens: 2_000,
                    output_tokens: 250,
                    cached_input_tokens: 1_000,
                    cache_creation_input_tokens: 0,
                },
                context_used: None,
                window_tokens: None,
                accounting: None,
            }),
        );
        let all_rep = ledger.format_compact_summary().unwrap();
        assert!(all_rep.contains("3.0k in (33% cached)"), "{all_rep}");
        assert!(!all_rep.contains("unreported"), "{all_rep}");

        // Mixed session: must disclose unreported count.
        ledger.record_turn("custom", "", None);
        ledger.record_turn("custom", "", None);
        let mixed = ledger.format_compact_summary().unwrap();
        assert!(
            mixed.contains("· 2 unreported"),
            "mixed summary must disclose unreported count: {mixed}"
        );

        // All unreported session.
        let mut unrep = SessionUsageLedger::new();
        unrep.record_turn("custom", "", None);
        let all_unrep = unrep.format_compact_summary().unwrap();
        assert!(all_unrep.contains("usage unreported"), "{all_unrep}");
    }

    #[test]
    fn inv_ua_4_thread_reset_on_every_field_and_multi_step_codex_delta() {
        let base = TokenTotals {
            input_tokens: 1_000,
            output_tokens: 200,
            cached_input_tokens: 500,
            cache_creation_input_tokens: 100,
        };
        // Reset triggered by decrease in primary monotonic counters (input/output).
        let reset_cases = [
            TokenTotals {
                input_tokens: 999,
                ..base
            },
            TokenTotals {
                output_tokens: 199,
                ..base
            },
        ];
        for case in reset_cases {
            assert_eq!(
                thread_total_delta(base, case),
                case,
                "decrease in primary total must treat current total as fresh delta: {case:?}"
            );
        }
        // Transient dip in cache sub-counters alone must NOT reset or double-count.
        let cache_dip_cases = [
            TokenTotals {
                cached_input_tokens: 499,
                ..base
            },
            TokenTotals {
                cache_creation_input_tokens: 99,
                ..base
            },
        ];
        for case in cache_dip_cases {
            assert_eq!(
                thread_total_delta(base, case),
                TokenTotals::default(),
                "transient cache counter dip must not trigger a full thread reset: {case:?}"
            );
        }

        // Multi-step Codex turn: step 1 total -> step 2 total computes exact turn delta from prev.
        let mut prev = base;
        let mut acc = TurnUsageAccumulator::default();
        acc.push(ContextUsage {
            input_tokens: 300,
            output_tokens: 50,
            cached_input_tokens: 100,
            cache_creation_input_tokens: 0,
            total_tokens: 350,
            window_tokens: Some(128_000),
            thread_total: Some(TokenTotals {
                input_tokens: 1_300,
                output_tokens: 250,
                cached_input_tokens: 600,
                cache_creation_input_tokens: 100,
            }),
        });
        acc.push(ContextUsage {
            input_tokens: 400,
            output_tokens: 75,
            cached_input_tokens: 200,
            cache_creation_input_tokens: 50,
            total_tokens: 475,
            window_tokens: None, // omitted on second step -> must keep 128_000
            thread_total: Some(TokenTotals {
                input_tokens: 1_700,
                output_tokens: 325,
                cached_input_tokens: 800,
                cache_creation_input_tokens: 150,
            }),
        });
        let turn = acc
            .finish(Some(&mut prev), InputTokenAccounting::CacheInclusive)
            .unwrap();
        assert_eq!(
            turn.tokens,
            TokenTotals {
                input_tokens: 700,
                output_tokens: 125,
                cached_input_tokens: 300,
                cache_creation_input_tokens: 50,
            }
        );
        assert_eq!(turn.context_used, Some(475));
        assert_eq!(turn.window_tokens, Some(128_000));
        assert_eq!(prev.input_tokens, 1_700);
    }

    #[test]
    fn inv_ua_5_acp_accumulates_with_saturation_window_retention_and_anthropic_context() {
        // Anthropic ACP steps with total_tokens=0 and second step omitting window_tokens.
        let mut acc = TurnUsageAccumulator::default();
        acc.push(ContextUsage {
            input_tokens: 2_000,
            output_tokens: 100,
            cached_input_tokens: 1_000,
            cache_creation_input_tokens: 0,
            total_tokens: 0,
            window_tokens: Some(200_000),
            thread_total: None,
        });
        acc.push(ContextUsage {
            input_tokens: 500,
            output_tokens: 50,
            cached_input_tokens: 2_500,
            cache_creation_input_tokens: 0,
            total_tokens: 0,
            window_tokens: None,
            thread_total: None,
        });
        assert_eq!(acc.latest().unwrap().window_tokens, Some(200_000));
        let finished = acc
            .finish(None, InputTokenAccounting::UncachedOnly)
            .unwrap();
        assert_eq!(finished.tokens.input_tokens, 2_500);
        assert_eq!(finished.tokens.output_tokens, 150);
        assert_eq!(finished.tokens.cached_input_tokens, 3_500);
        // Latest step context under Anthropic UncachedOnly: 500 + 2500 + 50 = 3050.
        assert_eq!(finished.context_used, Some(3_050));
        assert_eq!(finished.window_tokens, Some(200_000));

        // Saturating overflow safety across steps.
        let mut sat = TurnUsageAccumulator::default();
        sat.push(ContextUsage {
            input_tokens: u64::MAX,
            output_tokens: u64::MAX,
            cached_input_tokens: u64::MAX,
            cache_creation_input_tokens: u64::MAX,
            total_tokens: u64::MAX,
            window_tokens: None,
            thread_total: None,
        });
        sat.push(ContextUsage {
            input_tokens: 10,
            output_tokens: 10,
            cached_input_tokens: 10,
            cache_creation_input_tokens: 10,
            total_tokens: 20,
            window_tokens: None,
            thread_total: None,
        });
        let sat_done = sat
            .finish(None, InputTokenAccounting::CacheInclusive)
            .unwrap();
        assert_eq!(sat_done.tokens.input_tokens, u64::MAX);
        assert_eq!(sat_done.tokens.output_tokens, u64::MAX);
    }

    #[test]
    fn bug_12b_transient_cached_token_dip_does_not_reset_or_double_count() {
        // Exact repro: input rises 10000 -> 12000, output rises 500 -> 700,
        // while cached_input_tokens transiently dips 4000 -> 3000.
        let prev = TokenTotals {
            input_tokens: 10_000,
            output_tokens: 500,
            cached_input_tokens: 4_000,
            cache_creation_input_tokens: 0,
        };
        let curr = TokenTotals {
            input_tokens: 12_000,
            output_tokens: 700,
            cached_input_tokens: 3_000,
            cache_creation_input_tokens: 0,
        };
        let delta = thread_total_delta(prev, curr);
        assert_eq!(delta.input_tokens, 2_000);
        assert_eq!(delta.output_tokens, 200);
        assert_eq!(delta.cached_input_tokens, 0);
        assert_eq!(delta.cache_creation_input_tokens, 0);

        // Multi-turn accumulator preserves high-water mark for cache counters so
        // recovery from 3000 -> 5000 does not double-count 3000..4000.
        let mut baseline = prev;
        let mut acc1 = TurnUsageAccumulator::default();
        acc1.push(ContextUsage {
            input_tokens: 2_000,
            output_tokens: 200,
            cached_input_tokens: 0,
            cache_creation_input_tokens: 0,
            total_tokens: 2_200,
            window_tokens: Some(128_000),
            thread_total: Some(curr),
        });
        let turn1 = acc1
            .finish(Some(&mut baseline), InputTokenAccounting::CacheInclusive)
            .unwrap();
        assert_eq!(turn1.tokens.input_tokens, 2_000);
        assert_eq!(turn1.tokens.output_tokens, 200);
        assert_eq!(turn1.tokens.cached_input_tokens, 0);
        assert_eq!(baseline.cached_input_tokens, 4_000);

        let mut acc2 = TurnUsageAccumulator::default();
        acc2.push(ContextUsage {
            input_tokens: 2_000,
            output_tokens: 200,
            cached_input_tokens: 1_000,
            cache_creation_input_tokens: 0,
            total_tokens: 2_200,
            window_tokens: Some(128_000),
            thread_total: Some(TokenTotals {
                input_tokens: 14_000,
                output_tokens: 900,
                cached_input_tokens: 5_000,
                cache_creation_input_tokens: 0,
            }),
        });
        let turn2 = acc2
            .finish(Some(&mut baseline), InputTokenAccounting::CacheInclusive)
            .unwrap();
        assert_eq!(turn2.tokens.input_tokens, 2_000);
        assert_eq!(turn2.tokens.output_tokens, 200);
        assert_eq!(turn2.tokens.cached_input_tokens, 1_000);
        assert_eq!(baseline.cached_input_tokens, 5_000);
    }

    #[test]
    fn acp_turn_usage_accumulator_handles_uncached_only_and_cache_inclusive_payloads() {
        // Provably UncachedOnly ACP payload (e.g. opencode acp): total_tokens (4200)
        // >= input (3000) + output (200) + cached (1000). Even when finish() is called
        // with CacheInclusive default, effective_input must be 4000 and total 4200.
        let mut uncached_acc = TurnUsageAccumulator::default();
        uncached_acc.push(ContextUsage {
            input_tokens: 3_000,
            output_tokens: 200,
            cached_input_tokens: 1_000,
            cache_creation_input_tokens: 0,
            total_tokens: 4_200,
            window_tokens: Some(200_000),
            thread_total: None,
        });
        let uncached_turn = uncached_acc
            .finish(None, InputTokenAccounting::CacheInclusive)
            .unwrap();
        assert_eq!(
            uncached_turn.accounting,
            Some(InputTokenAccounting::UncachedOnly)
        );
        assert_eq!(uncached_turn.context_used, Some(4_200));
        let mut ledger = SessionUsageLedger::new();
        ledger.record_turn("opencode", "gpt-5", Some(uncached_turn));
        assert_eq!(ledger.total_effective_input_tokens(), 4_000);
        assert_eq!(ledger.total_tokens(), 4_200);
        assert_eq!(
            input_accounting_for_harness("opencode"),
            InputTokenAccounting::UncachedOnly
        );

        // Cache-inclusive ACP payload without total_tokens (total_tokens == 0) and
        // with total_tokens == 7322 must both yield used == 7322 and effective_input == 7319.
        for total_tokens in [0u64, 7_322] {
            let mut inc_acc = TurnUsageAccumulator::default();
            inc_acc.push(ContextUsage {
                input_tokens: 7_319,
                output_tokens: 3,
                cached_input_tokens: 7_026,
                cache_creation_input_tokens: 0,
                total_tokens,
                window_tokens: Some(200_000),
                thread_total: None,
            });
            let inc_turn = inc_acc
                .finish(None, InputTokenAccounting::CacheInclusive)
                .unwrap();
            assert_eq!(
                inc_turn.accounting,
                Some(InputTokenAccounting::CacheInclusive)
            );
            assert_eq!(inc_turn.context_used, Some(7_322));
            let mut inc_ledger = SessionUsageLedger::new();
            inc_ledger.record_turn("reasonix", "deepseek", Some(inc_turn));
            assert_eq!(inc_ledger.total_effective_input_tokens(), 7_319);
            assert_eq!(inc_ledger.total_tokens(), 7_322);
        }
    }
}
