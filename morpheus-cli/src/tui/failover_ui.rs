//! Non-blocking 1-keystroke 429 / quota-wall auto-failover banner.
//!
//! When an external harness or built-in provider hits a rate limit, quota wall,
//! 529 overload, or 403 auth block, Morpheus surfaces an inline banner directly
//! above the composer:
//!
//! `⚡ Rate limit / quota hit on <harness> — [Enter] hotswap to <next_harness> (sealed handoff + retry) · [Tab] next option · [Esc] dismiss`
//!
//! Pressing `Enter` executes a sealed `HandoffPacket` hotswap and retries the
//! interrupted prompt; `Tab` cycles candidate fallback harnesses; `Esc`
//! dismisses cleanly without blocking normal typing or slash commands.

use super::layout::str_display_width;
use super::AttachedImage;
use crate::theme;
use crate::tui_theme::TuiPalette;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use morpheus_runtime::failover::{FailoverCandidate, FailoverPlan, FailoverReason};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

#[derive(Debug, Clone)]
pub(super) struct FailoverBanner {
    pub(super) plan: FailoverPlan,
    pub(super) interrupted_prompt: String,
    pub(super) interrupted_internal: bool,
    pub(super) interrupted_images: Vec<AttachedImage>,
}

#[derive(Debug)]
pub(super) struct FailoverHotswapRequest {
    pub(super) failed_harness: String,
    pub(super) target: FailoverCandidate,
    pub(super) reason: FailoverReason,
    pub(super) prompt: String,
    pub(super) internal: bool,
    pub(super) images: Vec<AttachedImage>,
}

#[derive(Debug)]
pub(super) enum FailoverBannerAction {
    None,
    HotswapAndRetry(Box<FailoverHotswapRequest>),
    Cycled,
    Dismissed,
}

impl FailoverBanner {
    pub(super) fn from_plan(
        plan: FailoverPlan,
        prompt: String,
        internal: bool,
        images: Vec<AttachedImage>,
    ) -> Self {
        Self {
            plan,
            interrupted_prompt: prompt,
            interrupted_internal: internal,
            interrupted_images: images,
        }
    }

    pub(super) fn selected(&self) -> &FailoverCandidate {
        self.plan.selected()
    }

    pub(super) fn cycle_next(&mut self) {
        self.plan.cycle_next();
    }

    pub(super) fn candidate_count(&self) -> usize {
        self.plan.candidate_count()
    }

    pub(super) fn reason_headline(&self) -> &'static str {
        reason_headline(self.plan.reason)
    }

    /// Plain-text summary matching the rendered inline banner copy.
    #[cfg(test)]
    pub(super) fn summary_text(&self) -> String {
        let target = self.selected();
        let next_label = candidate_display_label(target);
        let tab_label = if self.candidate_count() > 1 {
            format!(
                "[Tab] next option ({}/{})",
                self.plan.selected_index + 1,
                self.candidate_count()
            )
        } else {
            "[Tab] next option".to_string()
        };
        format!(
            "⚡ {} on {} — [Enter] hotswap to {} (sealed handoff + retry) · {} · [Esc] dismiss",
            self.reason_headline(),
            self.plan.failed_harness,
            next_label,
            tab_label
        )
    }

    /// Handle a key event for the inline failover banner.
    ///
    /// When `composer_empty` is `true`, `Enter` triggers a 1-keystroke sealed
    /// hotswap + retry, `Tab` cycles candidates, and `Esc` dismisses.
    /// When the operator has already started typing in the composer, only `Esc`
    /// dismisses the banner so typing and slash commands stay non-blocking.
    pub(super) fn handle_key(
        &mut self,
        key: KeyEvent,
        composer_empty: bool,
    ) -> FailoverBannerAction {
        let has_mods = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if has_mods {
            return FailoverBannerAction::None;
        }
        match key.code {
            KeyCode::Esc => FailoverBannerAction::Dismissed,
            KeyCode::Tab if composer_empty => {
                self.cycle_next();
                FailoverBannerAction::Cycled
            }
            KeyCode::Enter if composer_empty => {
                FailoverBannerAction::HotswapAndRetry(Box::new(FailoverHotswapRequest {
                    failed_harness: self.plan.failed_harness.clone(),
                    target: self.selected().clone(),
                    reason: self.plan.reason,
                    prompt: self.interrupted_prompt.clone(),
                    internal: self.interrupted_internal,
                    images: self.interrupted_images.clone(),
                }))
            }
            _ => FailoverBannerAction::None,
        }
    }
}

pub(super) fn reason_headline(reason: FailoverReason) -> &'static str {
    match reason {
        FailoverReason::RateLimit429 | FailoverReason::QuotaExceeded => "Rate limit / quota hit",
        FailoverReason::Overloaded529 => "Provider overloaded (529)",
        FailoverReason::AuthBlocked403 => "Auth / plan blocked (403)",
        FailoverReason::StallTimeout => "Harness stall timeout",
    }
}

fn candidate_display_label(candidate: &FailoverCandidate) -> String {
    if candidate.harness == "morpheus" && !candidate.provider.is_empty() {
        format!("morpheus/{}", candidate.provider)
    } else {
        candidate.harness.clone()
    }
}

pub(super) fn draw_failover_banner(
    frame: &mut Frame,
    area: Rect,
    banner: &FailoverBanner,
    p: &TuiPalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let target = banner.selected();
    let next_label = candidate_display_label(target);
    let failed_label = theme::harness_display(&banner.plan.failed_harness);
    let badge_bg = match banner.plan.reason {
        FailoverReason::AuthBlocked403 => p.error,
        _ => p.warning,
    };
    let count = banner.candidate_count();
    let tab_text = if count > 1 {
        format!(" next ({}/{}) · ", banner.plan.selected_index + 1, count)
    } else {
        " next option · ".to_string()
    };

    let mut spans = vec![
        Span::styled(
            format!(" ⚡ {} on {} ", banner.reason_headline(), failed_label),
            Style::default()
                .fg(p.bg)
                .bg(badge_bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" — ", Style::default().fg(p.muted).bg(p.surface_alt)),
        Span::styled(
            "[Enter]",
            Style::default()
                .fg(p.accent)
                .bg(p.surface_alt)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(" hotswap to {next_label}"),
            Style::default()
                .fg(p.text)
                .bg(p.surface_alt)
                .add_modifier(Modifier::BOLD),
        ),
    ];

    let base_w: usize = spans
        .iter()
        .map(|s| str_display_width(s.content.as_ref()))
        .sum();
    let detail_part = " (sealed handoff + retry) · ";
    let controls_w = str_display_width("[Tab]")
        + str_display_width(&tab_text)
        + str_display_width("[Esc] dismiss ");

    if base_w + str_display_width(detail_part) + controls_w <= area.width as usize {
        spans.push(Span::styled(
            detail_part,
            Style::default().fg(p.text_dim).bg(p.surface_alt),
        ));
        spans.push(Span::styled(
            "[Tab]",
            Style::default()
                .fg(p.accent_alt)
                .bg(p.surface_alt)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            tab_text,
            Style::default().fg(p.text_dim).bg(p.surface_alt),
        ));
        spans.push(Span::styled(
            "[Esc]",
            Style::default()
                .fg(p.muted)
                .bg(p.surface_alt)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            " dismiss ",
            Style::default().fg(p.muted).bg(p.surface_alt),
        ));
    } else if base_w + 3 + controls_w <= area.width as usize {
        spans.push(Span::styled(
            " · ",
            Style::default().fg(p.muted).bg(p.surface_alt),
        ));
        spans.push(Span::styled(
            "[Tab]",
            Style::default()
                .fg(p.accent_alt)
                .bg(p.surface_alt)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            tab_text,
            Style::default().fg(p.text_dim).bg(p.surface_alt),
        ));
        spans.push(Span::styled(
            "[Esc]",
            Style::default()
                .fg(p.muted)
                .bg(p.surface_alt)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            " dismiss ",
            Style::default().fg(p.muted).bg(p.surface_alt),
        ));
    } else if base_w + str_display_width(" · [Tab] · [Esc] ") <= area.width as usize {
        spans.push(Span::styled(
            " · ",
            Style::default().fg(p.muted).bg(p.surface_alt),
        ));
        spans.push(Span::styled(
            "[Tab]",
            Style::default()
                .fg(p.accent_alt)
                .bg(p.surface_alt)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            " · ",
            Style::default().fg(p.muted).bg(p.surface_alt),
        ));
        spans.push(Span::styled(
            "[Esc] ",
            Style::default()
                .fg(p.muted)
                .bg(p.surface_alt)
                .add_modifier(Modifier::BOLD),
        ));
    } else if base_w + str_display_width(" · [Esc] ") <= area.width as usize {
        spans.push(Span::styled(
            " · ",
            Style::default().fg(p.muted).bg(p.surface_alt),
        ));
        spans.push(Span::styled(
            "[Esc] ",
            Style::default()
                .fg(p.muted)
                .bg(p.surface_alt)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let total_w: usize = spans
        .iter()
        .map(|s| str_display_width(s.content.as_ref()))
        .sum();
    let pad = (area.width as usize).saturating_sub(total_w);
    if pad > 0 {
        spans.push(Span::styled(
            " ".repeat(pad),
            Style::default().bg(p.surface_alt),
        ));
    }

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(p.surface_alt)),
        area,
    );
}
