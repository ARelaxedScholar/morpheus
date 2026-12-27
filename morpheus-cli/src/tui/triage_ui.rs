//! Tab lifecycle triage (`Working` / `Needs You` / `Settled` / `Snoozed`),
//! unified Attention & Triage Inbox (`Alt+N` / `/inbox`), stateful width-aware
//! footer strip composer, and multiplexer-aware OSC 9 + OSC 777 notifications.
//!
//! Zero cost when closed: `InboxModal` lives as `Option<InboxModal>` on
//! `TuiState`, and all rendering helpers operate strictly on in-memory cached
//! state (zero subprocesses or disk reads on the render thread).

use super::layout::str_display_width;
use crate::tui_theme::TuiPalette;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;
use std::path::PathBuf;

/// Triage lifecycle state for a conversation tab, branch, or supervised worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum TabTriageStatus {
    #[default]
    Active,
    Working,
    NeedsYou,
    Settled,
    Snoozed,
}

impl TabTriageStatus {
    pub(super) const fn glyph(self) -> &'static str {
        match self {
            Self::Active => "○",
            Self::Working => "●",
            Self::NeedsYou => "◈",
            Self::Settled => "✓",
            Self::Snoozed => "⏸",
        }
    }

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Working => "working",
            Self::NeedsYou => "needs you",
            Self::Settled => "settled",
            Self::Snoozed => "snoozed",
        }
    }

    pub(super) const fn rank(self) -> u8 {
        match self {
            Self::NeedsYou => 0,
            Self::Working => 1,
            Self::Settled => 2,
            Self::Active => 3,
            Self::Snoozed => 4,
        }
    }
}

/// Per-tab / per-branch triage state preserved across `/fork` and `/tree` switches.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct TabTriageMeta {
    pub(super) status: TabTriageStatus,
    pub(super) unread: bool,
    pub(super) preview: String,
    pub(super) snooze_note: Option<String>,
}

impl TabTriageMeta {
    pub(super) fn mark_working(&mut self, prompt: &str) {
        self.status = TabTriageStatus::Working;
        self.unread = false;
        self.snooze_note = None;
        let clean = collapse_single_line(prompt, 96);
        if !clean.is_empty() {
            self.preview = clean;
        }
    }

    pub(super) fn mark_needs_you(&mut self, reason: &str, unread: bool) {
        self.status = TabTriageStatus::NeedsYou;
        self.unread = unread;
        let clean = collapse_single_line(reason, 96);
        if !clean.is_empty() {
            self.preview = clean;
        }
    }

    pub(super) fn mark_settled(&mut self, summary: &str, unread: bool) {
        self.status = TabTriageStatus::Settled;
        self.unread = unread;
        self.snooze_note = None;
        let clean = collapse_single_line(summary, 96);
        if !clean.is_empty() {
            self.preview = clean;
        }
    }

    pub(super) fn mark_snoozed(&mut self, note: Option<String>) {
        self.status = TabTriageStatus::Snoozed;
        self.unread = false;
        let note = note
            .map(|n| collapse_single_line(&n, 80))
            .filter(|n| !n.is_empty());
        if let Some(ref text) = note {
            self.preview = text.clone();
        }
        self.snooze_note = note;
    }

    pub(super) fn wake(&mut self) {
        if matches!(
            self.status,
            TabTriageStatus::Snoozed | TabTriageStatus::Settled
        ) {
            self.status = TabTriageStatus::Active;
        }
        self.snooze_note = None;
        self.unread = false;
    }
}

pub(super) fn collapse_single_line(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_space = true;
    let mut count = 0usize;
    for ch in raw.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_space && count < max_chars {
                out.push(' ');
                count += 1;
                prev_space = true;
            }
        } else {
            if count >= max_chars {
                out.push('…');
                break;
            }
            out.push(ch);
            count += 1;
            prev_space = false;
        }
    }
    out.trim().to_string()
}

/// Filter tabs inside the Attention & Triage Inbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum InboxFilter {
    #[default]
    All,
    NeedsYou,
    Working,
    Settled,
    Snoozed,
}

impl InboxFilter {
    pub(super) const ALL_TABS: &[Self] = &[
        Self::All,
        Self::NeedsYou,
        Self::Working,
        Self::Settled,
        Self::Snoozed,
    ];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::NeedsYou => "Needs You",
            Self::Working => "Working",
            Self::Settled => "Settled",
            Self::Snoozed => "Snoozed",
        }
    }

    pub(super) fn next(self) -> Self {
        match self {
            Self::All => Self::NeedsYou,
            Self::NeedsYou => Self::Working,
            Self::Working => Self::Settled,
            Self::Settled => Self::Snoozed,
            Self::Snoozed => Self::All,
        }
    }

    pub(super) fn prev(self) -> Self {
        match self {
            Self::All => Self::Snoozed,
            Self::NeedsYou => Self::All,
            Self::Working => Self::NeedsYou,
            Self::Settled => Self::Working,
            Self::Snoozed => Self::Settled,
        }
    }

    pub(super) fn parse(arg: &str) -> Option<Self> {
        match arg.trim().to_ascii_lowercase().as_str() {
            "" | "all" => Some(Self::All),
            "needs-you" | "needsyou" | "needs" | "blocked" => Some(Self::NeedsYou),
            "working" | "running" | "busy" => Some(Self::Working),
            "settled" | "done" => Some(Self::Settled),
            "snoozed" | "snooze" | "paused" => Some(Self::Snoozed),
            _ => None,
        }
    }

    pub(super) fn matches(self, status: TabTriageStatus) -> bool {
        match self {
            Self::All => true,
            Self::NeedsYou => status == TabTriageStatus::NeedsYou,
            Self::Working => status == TabTriageStatus::Working,
            Self::Settled => matches!(status, TabTriageStatus::Settled | TabTriageStatus::Active),
            Self::Snoozed => status == TabTriageStatus::Snoozed,
        }
    }
}

/// Destination triggered when selecting a row in the Attention & Triage Inbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum InboxTarget {
    FocusActiveTab,
    SwitchBranch { tab: String },
    OpenAgentsPane { index: usize },
    OpenAskOverlay,
    SwitchWorktree { name: String, path: PathBuf },
    OpenStash,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct InboxItem {
    pub(super) status: TabTriageStatus,
    pub(super) kind_badge: &'static str,
    pub(super) title: String,
    pub(super) detail: String,
    pub(super) unread: bool,
    pub(super) target: InboxTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum InboxAction {
    None,
    Close,
    Activate(InboxTarget),
    ToggleSettle(InboxTarget),
    ToggleSnooze(InboxTarget),
    ClearUnread,
    Refresh,
}

/// Floating Attention & Triage Inbox (`Alt+N` / `/inbox`).
#[derive(Debug, Clone)]
pub(super) struct InboxModal {
    pub(super) filter: InboxFilter,
    pub(super) selected: usize,
    pub(super) items: Vec<InboxItem>,
    pub(super) visible: Vec<usize>,
}

impl InboxModal {
    pub(super) fn open(items: Vec<InboxItem>, filter: InboxFilter) -> Self {
        let mut modal = Self {
            filter,
            selected: 0,
            items,
            visible: Vec::new(),
        };
        modal.recompute_visible();
        modal
    }

    pub(super) fn set_items(&mut self, mut items: Vec<InboxItem>) {
        items.sort_by_key(|item| (item.status.rank(), !item.unread));
        self.items = items;
        self.recompute_visible();
    }

    pub(super) fn set_filter(&mut self, filter: InboxFilter) {
        self.filter = filter;
        self.selected = 0;
        self.recompute_visible();
    }

    fn recompute_visible(&mut self) {
        self.items
            .sort_by_key(|item| (item.status.rank(), !item.unread));
        self.visible = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, item)| self.filter.matches(item.status))
            .map(|(idx, _)| idx)
            .collect();
        if self.visible.is_empty() {
            self.selected = 0;
        } else if self.selected >= self.visible.len() {
            self.selected = self.visible.len() - 1;
        }
    }

    pub(super) fn selected_item(&self) -> Option<&InboxItem> {
        let idx = *self.visible.get(self.selected)?;
        self.items.get(idx)
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent) -> InboxAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if alt && matches!(key.code, KeyCode::Char('n') | KeyCode::Char('N')) {
            return InboxAction::Close;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => InboxAction::Close,
            KeyCode::Char('c') if ctrl => InboxAction::Close,
            KeyCode::Tab => {
                self.set_filter(self.filter.next());
                InboxAction::None
            }
            KeyCode::BackTab => {
                self.set_filter(self.filter.prev());
                InboxAction::None
            }
            KeyCode::Char('1') => {
                self.set_filter(InboxFilter::All);
                InboxAction::None
            }
            KeyCode::Char('2') => {
                self.set_filter(InboxFilter::NeedsYou);
                InboxAction::None
            }
            KeyCode::Char('3') => {
                self.set_filter(InboxFilter::Working);
                InboxAction::None
            }
            KeyCode::Char('4') => {
                self.set_filter(InboxFilter::Settled);
                InboxAction::None
            }
            KeyCode::Char('5') => {
                self.set_filter(InboxFilter::Snoozed);
                InboxAction::None
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if !self.visible.is_empty() {
                    self.selected = self.selected.saturating_sub(1);
                }
                InboxAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !self.visible.is_empty() {
                    self.selected = (self.selected + 1).min(self.visible.len() - 1);
                }
                InboxAction::None
            }
            KeyCode::Enter => self
                .selected_item()
                .map(|item| InboxAction::Activate(item.target.clone()))
                .unwrap_or(InboxAction::Close),
            KeyCode::Char('s') | KeyCode::Char('S') => self
                .selected_item()
                .map(|item| InboxAction::ToggleSettle(item.target.clone()))
                .unwrap_or(InboxAction::None),
            KeyCode::Char('z') | KeyCode::Char('Z') => self
                .selected_item()
                .map(|item| InboxAction::ToggleSnooze(item.target.clone()))
                .unwrap_or(InboxAction::None),
            KeyCode::Char('c') | KeyCode::Char('C') => InboxAction::ClearUnread,
            KeyCode::Char('r') | KeyCode::Char('R') => InboxAction::Refresh,
            _ => InboxAction::None,
        }
    }
}

pub(super) struct InboxRenderHits {
    pub(super) modal_rect: Rect,
    pub(super) filter_pills: Vec<(Rect, usize)>,
    pub(super) list_area: Rect,
    pub(super) scroll_offset: usize,
}

fn triage_color(status: TabTriageStatus, p: &TuiPalette) -> ratatui::style::Color {
    match status {
        TabTriageStatus::NeedsYou => p.warning,
        TabTriageStatus::Working => p.accent,
        TabTriageStatus::Settled => p.success,
        TabTriageStatus::Active => p.text_dim,
        TabTriageStatus::Snoozed => p.muted,
    }
}

pub(super) fn draw_inbox_modal(
    frame: &mut Frame,
    area: Rect,
    modal: &InboxModal,
    p: &TuiPalette,
) -> InboxRenderHits {
    let modal_w = ((area.width as f32 * 0.74) as u16)
        .clamp(52, 102)
        .min(area.width);
    let modal_h = 22u16
        .min(area.height.saturating_sub(2).max(8))
        .min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(modal_w) / 2,
        y: area.y + area.height.saturating_sub(modal_h) / 2,
        width: modal_w,
        height: modal_h,
    };
    if rect.width == 0 || rect.height == 0 {
        return InboxRenderHits {
            modal_rect: rect,
            filter_pills: Vec::new(),
            list_area: Rect::default(),
            scroll_offset: 0,
        };
    }
    frame.render_widget(Clear, rect);
    frame.render_widget(Block::default().style(Style::default().bg(p.surface)), rect);

    let inner = Rect {
        x: rect.x.saturating_add(2),
        y: rect.y.saturating_add(1),
        width: rect.width.saturating_sub(4),
        height: rect.height.saturating_sub(2),
    };
    let mut filter_pills = Vec::new();
    if inner.width == 0 || inner.height < 4 {
        return InboxRenderHits {
            modal_rect: rect,
            filter_pills,
            list_area: inner,
            scroll_offset: 0,
        };
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);

    let needs_cnt = modal
        .items
        .iter()
        .filter(|i| i.status == TabTriageStatus::NeedsYou)
        .count();
    let work_cnt = modal
        .items
        .iter()
        .filter(|i| i.status == TabTriageStatus::Working)
        .count();
    let settled_cnt = modal
        .items
        .iter()
        .filter(|i| i.status == TabTriageStatus::Settled)
        .count();

    let header = Line::from(vec![
        Span::styled(
            "◆ ATTENTION & TRIAGE INBOX",
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "   {} needs you · {} working · {} settled",
                needs_cnt, work_cnt, settled_cnt
            ),
            Style::default().fg(p.muted),
        ),
    ]);
    frame.render_widget(Paragraph::new(header), chunks[0]);

    // Filter tabs row
    let mut pill_spans = Vec::new();
    let mut cur_x = chunks[1].x;
    for (idx, tab) in InboxFilter::ALL_TABS.iter().copied().enumerate() {
        let count = modal.items.iter().filter(|i| tab.matches(i.status)).count();
        let label = format!(" {} ({count}) ", tab.label());
        let w = str_display_width(&label) as u16;
        let active = tab == modal.filter;
        let style = if active {
            Style::default()
                .fg(p.bg)
                .bg(p.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(p.text_dim).bg(p.surface_alt)
        };
        if cur_x.saturating_add(w) <= chunks[1].right() {
            filter_pills.push((
                Rect {
                    x: cur_x,
                    y: chunks[1].y,
                    width: w,
                    height: 1,
                },
                idx,
            ));
        }
        pill_spans.push(Span::styled(label, style));
        pill_spans.push(Span::styled(" ", Style::default().bg(p.surface)));
        cur_x = cur_x.saturating_add(w + 1);
    }
    frame.render_widget(Paragraph::new(Line::from(pill_spans)), chunks[1]);

    let list_area = chunks[3];
    let row_capacity = (list_area.height as usize / 2).max(1);
    let scroll_offset = if modal.selected >= row_capacity {
        modal.selected + 1 - row_capacity
    } else {
        0
    };

    if modal.visible.is_empty() {
        let empty_msg = Line::from(Span::styled(
            format!(
                "No items in '{}' · press Tab to switch filters or Esc to close.",
                modal.filter.label()
            ),
            Style::default().fg(p.muted),
        ));
        frame.render_widget(Paragraph::new(empty_msg), list_area);
        return InboxRenderHits {
            modal_rect: rect,
            filter_pills,
            list_area,
            scroll_offset,
        };
    }

    let mut rows: Vec<Line<'static>> = Vec::with_capacity(row_capacity * 2);
    let max_w = list_area.width as usize;
    for (vis_idx, &item_idx) in modal
        .visible
        .iter()
        .enumerate()
        .skip(scroll_offset)
        .take(row_capacity)
    {
        let item = &modal.items[item_idx];
        let is_sel = vis_idx == modal.selected;
        let row_bg = if is_sel { p.surface_alt } else { p.surface };
        let status_fg = triage_color(item.status, p);
        let status_pill = format!("{} {:<9}", item.status.glyph(), item.status.label());
        let badge = format!("[{}]", item.kind_badge);
        let unread_dot = if item.unread { "● " } else { "" };
        let used = 2
            + str_display_width(&status_pill)
            + 1
            + str_display_width(&badge)
            + 1
            + str_display_width(unread_dot);
        let title_budget = max_w.saturating_sub(used).max(8);
        let title = collapse_single_line(&item.title, title_budget);
        let pad = max_w.saturating_sub(used + str_display_width(&title));

        rows.push(Line::from(vec![
            Span::styled(
                if is_sel { "▸ " } else { "  " },
                Style::default()
                    .fg(if is_sel { p.accent } else { p.muted })
                    .bg(row_bg),
            ),
            Span::styled(
                status_pill,
                Style::default()
                    .fg(status_fg)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ", Style::default().bg(row_bg)),
            Span::styled(badge, Style::default().fg(p.accent_alt).bg(row_bg)),
            Span::styled(" ", Style::default().bg(row_bg)),
            Span::styled(
                unread_dot,
                Style::default()
                    .fg(p.warning)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                title,
                Style::default()
                    .fg(if is_sel { p.text } else { p.text_dim })
                    .bg(row_bg)
                    .add_modifier(if is_sel {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(" ".repeat(pad), Style::default().bg(row_bg)),
        ]));

        let detail_budget = max_w.saturating_sub(6).max(8);
        let detail = if item.detail.is_empty() {
            "ready".to_string()
        } else {
            collapse_single_line(&item.detail, detail_budget)
        };
        let detail_pad = max_w.saturating_sub(4 + str_display_width(&detail));
        rows.push(Line::from(vec![
            Span::styled("    ", Style::default().bg(row_bg)),
            Span::styled(detail, Style::default().fg(p.muted).bg(row_bg)),
            Span::styled(" ".repeat(detail_pad), Style::default().bg(row_bg)),
        ]));
    }

    frame.render_widget(Paragraph::new(rows), list_area);

    InboxRenderHits {
        modal_rect: rect,
        filter_pills,
        list_area,
        scroll_offset,
    }
}

/// Sanitize untrusted strings before embedding in OSC 9 / OSC 777 sequences so
/// control bytes, BEL, ESC, semicolons, and backslashes cannot inject escapes.
pub(super) fn sanitize_osc_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_control() || ch == ';' || ch == '\\' {
            continue;
        }
        if out.chars().count() >= max_chars {
            break;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

fn wrap_tmux_dcs(osc: &str) -> String {
    let mut out = String::with_capacity(osc.len() + 16);
    out.push_str("\x1bPtmux;");
    for ch in osc.chars() {
        if ch == '\x1b' {
            out.push('\x1b');
            out.push('\x1b');
        } else {
            out.push(ch);
        }
    }
    out.push_str("\x1b\\");
    out
}

/// Build dual OSC 9 (iTerm2 / Kitty / Ghostty) + OSC 777 (Foot / WezTerm /
/// Ghostty / urxvt) desktop notification sequences, wrapping in `tmux` DCS
/// passthrough when running inside `tmux`.
pub(super) fn format_terminal_notification_sequence(
    title: &str,
    body: &str,
    in_tmux: bool,
) -> String {
    let clean_title = sanitize_osc_text(title, 64);
    let clean_body = sanitize_osc_text(body, 120);
    let combined = if clean_title.is_empty() {
        clean_body.clone()
    } else if clean_body.is_empty() {
        clean_title.clone()
    } else {
        format!("{clean_title}: {clean_body}")
    };
    if combined.is_empty() {
        return String::new();
    }
    let osc9 = format!("\x1b]9;{combined}\x07");
    let osc777_title = if clean_title.is_empty() {
        "Morpheus"
    } else {
        clean_title.as_str()
    };
    let osc777 = format!("\x1b]777;notify;{osc777_title};{clean_body}\x07");
    if in_tmux {
        format!("{}{}", wrap_tmux_dcs(&osc9), wrap_tmux_dcs(&osc777))
    } else {
        format!("{osc9}{osc777}")
    }
}

/// Stateful, width-fitted idle bottom-bar composer.
///
/// Guarantees `"Ctrl+C quit"` always fits whenever `width >= 16` so narrow
/// terminals and black-box PTY tests never clip the quit hint, while surfacing
/// `Ctrl+K actions`, `Alt+G git (+A/-D)`, `Alt+N inbox (...)`, and `Ctrl+P models`
/// on frame 1.
pub(super) fn compose_idle_footer_line(
    width: u16,
    git_dirty_badge: Option<&str>,
    inbox_counts: (usize, usize),
    p: &TuiPalette,
) -> Line<'static> {
    let budget = width as usize;
    let tail_key = "Ctrl+C";
    let tail_desc = "quit";
    let tail_text = format!("{tail_key} {tail_desc}");
    if budget <= tail_text.len() + 2 {
        return Line::from(Span::styled(
            format!(" {tail_text}"),
            Style::default().fg(p.muted).bg(p.bg),
        ));
    }

    let (needs_you, working_bg) = inbox_counts;
    let git_desc = match git_dirty_badge {
        Some(stat) if !stat.is_empty() => format!("git ({stat})"),
        _ => "git".to_string(),
    };
    let git_urgent = git_dirty_badge.is_some_and(|s| !s.is_empty());

    let (inbox_desc, inbox_urgent) = if needs_you > 0 {
        (format!("inbox ({needs_you} needs you)"), true)
    } else if working_bg > 0 {
        (format!("inbox ({working_bg} active)"), false)
    } else {
        ("inbox".to_string(), false)
    };

    // Ordered by operator discoverability priority; we pack greedily while
    // reserving exact width for ` · Ctrl+C quit`.
    let mut candidates: Vec<(&str, String, bool)> = Vec::with_capacity(7);
    candidates.push(("Enter", "send".into(), false));
    if inbox_urgent {
        candidates.push(("Alt+N", inbox_desc.clone(), true));
    }
    candidates.push(("Ctrl+K", "actions".into(), false));
    candidates.push(("Alt+G", git_desc, git_urgent));
    if !inbox_urgent {
        candidates.push(("Alt+N", inbox_desc, false));
    }
    candidates.push(("Ctrl+P", "models".into(), false));
    candidates.push(("Tab", "role".into(), false));
    candidates.push(("Ctrl+I", "inspect".into(), false));

    let tail_reserve = 3 + str_display_width(&tail_text); // " · Ctrl+C quit"
    let mut used = 1usize; // leading " "
    let mut chosen: Vec<(&str, String, bool)> = Vec::new();
    for (key, desc, highlight) in candidates {
        let seg_w = str_display_width(key) + 1 + str_display_width(&desc);
        let sep_w = if chosen.is_empty() { 0 } else { 3 };
        if used + sep_w + seg_w + tail_reserve <= budget {
            used += sep_w + seg_w;
            chosen.push((key, desc, highlight));
        }
    }

    let mut spans: Vec<Span<'static>> = Vec::with_capacity(chosen.len() * 3 + 4);
    spans.push(Span::styled(" ", Style::default().bg(p.bg)));
    for (idx, (key, desc, highlight)) in chosen.into_iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(" · ", Style::default().fg(p.muted).bg(p.bg)));
        }
        let key_fg = if highlight { p.warning } else { p.text_dim };
        let desc_fg = if highlight { p.text } else { p.muted };
        spans.push(Span::styled(
            key.to_string(),
            Style::default()
                .fg(key_fg)
                .bg(p.bg)
                .add_modifier(if highlight {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ));
        spans.push(Span::styled(
            format!(" {desc}"),
            Style::default().fg(desc_fg).bg(p.bg),
        ));
    }
    if spans.len() > 1 {
        spans.push(Span::styled(" · ", Style::default().fg(p.muted).bg(p.bg)));
    }
    spans.push(Span::styled(
        tail_key,
        Style::default().fg(p.text_dim).bg(p.bg),
    ));
    spans.push(Span::styled(
        format!(" {tail_desc}"),
        Style::default().fg(p.muted).bg(p.bg),
    ));

    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    #[test]
    fn draw_inbox_modal_clamps_cleanly_on_tiny_and_zero_viewports() {
        let palette = TuiPalette::morpheus();
        let modal = InboxModal::open(
            vec![InboxItem {
                status: TabTriageStatus::NeedsYou,
                kind_badge: "TAB",
                title: "main".into(),
                detail: "Awaiting confirmation".into(),
                unread: true,
                target: InboxTarget::FocusActiveTab,
            }],
            InboxFilter::All,
        );

        for (w, h) in [(1u16, 1u16), (2, 2), (5, 3), (12, 7), (80, 24)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).expect("test terminal");
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    let hits = draw_inbox_modal(frame, area, &modal, &palette);
                    assert!(hits.modal_rect.width <= area.width);
                    assert!(hits.modal_rect.height <= area.height);
                })
                .expect("draw succeeds without buffer out-of-bounds");
        }

        let backend = TestBackend::new(10, 10);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| {
                for zero_area in [
                    Rect::new(0, 0, 0, 0),
                    Rect::new(0, 0, 0, 5),
                    Rect::new(0, 0, 5, 0),
                ] {
                    let hits = draw_inbox_modal(frame, zero_area, &modal, &palette);
                    assert_eq!(hits.modal_rect.area(), 0);
                }
            })
            .expect("zero-area draw succeeds");
    }
}
