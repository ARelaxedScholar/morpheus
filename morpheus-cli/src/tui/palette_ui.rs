//! Unified Command Palette (`Ctrl+K` when composer is empty, `Alt+K` anytime,
//! or `/palette`).
//!
//! Surfaces every high-value Morpheus action, active branch/worktree/sub-agent,
//! built-in slash command, custom `.morpheus/commands` template, and discovered
//! Agent Skill in one instant, zero-I/O modal with right-aligned keybind hints.

use super::layout::str_display_width;
use super::triage_ui::collapse_single_line;
use crate::tui_theme::TuiPalette;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum PaletteCategory {
    #[default]
    All,
    Suggested,
    TabsAndGit,
    Commands,
    Skills,
}

impl PaletteCategory {
    pub(super) const ALL_TABS: &[Self] = &[
        Self::All,
        Self::Suggested,
        Self::TabsAndGit,
        Self::Commands,
        Self::Skills,
    ];

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Suggested => "Suggested",
            Self::TabsAndGit => "Tabs & Git",
            Self::Commands => "Commands",
            Self::Skills => "Skills",
        }
    }

    pub(super) const fn badge(self) -> &'static str {
        match self {
            Self::All => "ALL",
            Self::Suggested => "NOW",
            Self::TabsAndGit => "GIT",
            Self::Commands => "CMD",
            Self::Skills => "SKL",
        }
    }

    pub(super) fn next(self) -> Self {
        match self {
            Self::All => Self::Suggested,
            Self::Suggested => Self::TabsAndGit,
            Self::TabsAndGit => Self::Commands,
            Self::Commands => Self::Skills,
            Self::Skills => Self::All,
        }
    }

    pub(super) fn prev(self) -> Self {
        match self {
            Self::All => Self::Skills,
            Self::Suggested => Self::All,
            Self::TabsAndGit => Self::Suggested,
            Self::Commands => Self::TabsAndGit,
            Self::Skills => Self::Commands,
        }
    }

    pub(super) fn matches(self, item_cat: Self) -> bool {
        self == Self::All || self == item_cat
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PaletteTarget {
    RunKeyCommand(&'static str),
    SubmitSlash(String),
    PrefillComposer(String),
    SwitchBranch(String),
    SwitchWorktree(String),
    FocusAgent(usize),
    TriggerFailover,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PaletteItem {
    pub(super) category: PaletteCategory,
    pub(super) priority: u16,
    pub(super) title: String,
    pub(super) subtitle: String,
    pub(super) shortcut: Option<String>,
    pub(super) keywords: String,
    pub(super) target: PaletteTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PaletteAction {
    None,
    Close,
    Execute(PaletteTarget),
}

#[derive(Debug, Clone)]
pub(super) struct CommandPaletteModal {
    pub(super) query: String,
    pub(super) category: PaletteCategory,
    pub(super) selected: usize,
    pub(super) items: Vec<PaletteItem>,
    pub(super) visible: Vec<usize>,
}

impl CommandPaletteModal {
    pub(super) fn open(items: Vec<PaletteItem>, initial_query: &str) -> Self {
        let mut modal = Self {
            query: initial_query.trim().to_string(),
            category: PaletteCategory::All,
            selected: 0,
            items,
            visible: Vec::new(),
        };
        modal.refilter();
        modal
    }

    pub(super) fn set_category(&mut self, category: PaletteCategory) {
        self.category = category;
        self.selected = 0;
        self.refilter();
    }

    pub(super) fn selected_item(&self) -> Option<&PaletteItem> {
        let idx = *self.visible.get(self.selected)?;
        self.items.get(idx)
    }

    fn refilter(&mut self) {
        let needle = self.query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            let mut pairs: Vec<(u16, usize)> = self
                .items
                .iter()
                .enumerate()
                .filter(|(_, item)| self.category.matches(item.category))
                .map(|(idx, item)| (item.priority, idx))
                .collect();
            pairs.sort_by_key(|(prio, idx)| (*prio, *idx));
            self.visible = pairs.into_iter().map(|(_, idx)| idx).collect();
        } else {
            let terms: Vec<&str> = needle.split_whitespace().collect();
            let mut scored: Vec<(i64, u16, usize)> = Vec::new();
            for (idx, item) in self.items.iter().enumerate() {
                if !self.category.matches(item.category) {
                    continue;
                }
                if let Some(score) = score_palette_item(item, &terms) {
                    scored.push((score, item.priority, idx));
                }
            }
            scored.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.cmp(&b.2))
            });
            self.visible = scored.into_iter().map(|(_, _, idx)| idx).collect();
        }
        if self.visible.is_empty() || self.selected >= self.visible.len() {
            self.selected = 0;
        }
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent) -> PaletteAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if (ctrl || alt) && matches!(key.code, KeyCode::Char('k') | KeyCode::Char('K')) {
            return PaletteAction::Close;
        }
        if ctrl {
            match key.code {
                KeyCode::Char('c') => return PaletteAction::Close,
                KeyCode::Char('u') => {
                    if !self.query.is_empty() {
                        self.query.clear();
                        self.selected = 0;
                        self.refilter();
                    }
                    return PaletteAction::None;
                }
                KeyCode::Char('n') | KeyCode::Char('j') => {
                    if !self.visible.is_empty() {
                        self.selected = (self.selected + 1).min(self.visible.len() - 1);
                    }
                    return PaletteAction::None;
                }
                KeyCode::Char('p') => {
                    if !self.visible.is_empty() {
                        self.selected = self.selected.saturating_sub(1);
                    }
                    return PaletteAction::None;
                }
                _ => return PaletteAction::None,
            }
        }

        match key.code {
            KeyCode::Esc => PaletteAction::Close,
            KeyCode::Tab => {
                self.set_category(self.category.next());
                PaletteAction::None
            }
            KeyCode::BackTab => {
                self.set_category(self.category.prev());
                PaletteAction::None
            }
            KeyCode::Up => {
                if !self.visible.is_empty() {
                    self.selected = self.selected.saturating_sub(1);
                }
                PaletteAction::None
            }
            KeyCode::Down => {
                if !self.visible.is_empty() {
                    self.selected = (self.selected + 1).min(self.visible.len() - 1);
                }
                PaletteAction::None
            }
            KeyCode::PageUp => {
                if !self.visible.is_empty() {
                    self.selected = self.selected.saturating_sub(8);
                }
                PaletteAction::None
            }
            KeyCode::PageDown => {
                if !self.visible.is_empty() {
                    self.selected = (self.selected + 8).min(self.visible.len() - 1);
                }
                PaletteAction::None
            }
            KeyCode::Backspace => {
                if self.query.pop().is_some() {
                    self.selected = 0;
                    self.refilter();
                }
                PaletteAction::None
            }
            KeyCode::Enter => self
                .selected_item()
                .map(|item| PaletteAction::Execute(item.target.clone()))
                .unwrap_or(PaletteAction::Close),
            KeyCode::Char(c) if !alt => {
                self.query.push(c);
                self.selected = 0;
                self.refilter();
                PaletteAction::None
            }
            _ => PaletteAction::None,
        }
    }
}

fn fuzzy_subseq_score(hay: &str, term: &str) -> Option<i64> {
    if term.is_empty() {
        return Some(0);
    }
    let hay_clean = hay.trim_start_matches('/');
    let term_clean = term.trim_start_matches('/');
    if term_clean.is_empty() {
        return Some(10);
    }
    if hay_clean == term_clean || hay == term {
        return Some(1_000);
    }
    if hay_clean.starts_with(term_clean) {
        return Some(750 - (hay_clean.len().saturating_sub(term_clean.len()) as i64).min(80));
    }
    // Word-boundary prefix match (e.g., "wt" or "git" at token start)
    for token in hay.split(|c: char| !c.is_ascii_alphanumeric()) {
        if !token.is_empty() && token.starts_with(term_clean) {
            return Some(620 - (token.len().saturating_sub(term_clean.len()) as i64).min(60));
        }
    }
    if let Some(pos) = hay.find(term_clean) {
        return Some(450 - (pos as i64).min(120));
    }

    // Ordered subsequence fallback with adjacency bonus
    let mut t_chars = term_clean.chars().peekable();
    let mut last_match_idx: Option<usize> = None;
    let mut score = 150i64;
    for (idx, ch) in hay.chars().enumerate() {
        if t_chars.peek().copied() == Some(ch) {
            let _ = t_chars.next();
            if let Some(prev) = last_match_idx {
                if idx == prev + 1 {
                    score += 18;
                } else {
                    score -= ((idx - prev) as i64).min(12);
                }
            } else {
                score -= (idx as i64).min(30);
            }
            last_match_idx = Some(idx);
            if t_chars.peek().is_none() {
                return Some(score.max(1));
            }
        }
    }
    None
}

fn score_palette_item(item: &PaletteItem, terms: &[&str]) -> Option<i64> {
    let title_l = item.title.to_ascii_lowercase();
    let sub_l = item.subtitle.to_ascii_lowercase();
    let kw_l = item.keywords.to_ascii_lowercase();
    let sc_l = item
        .shortcut
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();

    let mut total = 0i64;
    let mut all_in_title = true;
    for &term in terms {
        let title_hit = fuzzy_subseq_score(&title_l, term).map(|s| s * 3);
        if title_hit.is_none() {
            all_in_title = false;
        }
        let best = [
            title_hit,
            fuzzy_subseq_score(&kw_l, term).map(|s| s * 2),
            fuzzy_subseq_score(&sc_l, term).map(|s| s * 2),
            fuzzy_subseq_score(&sub_l, term),
        ]
        .into_iter()
        .flatten()
        .max()?;
        total += best;
        if term.starts_with('/') && title_l == term {
            total += 900;
        }
    }
    if all_in_title && terms.len() > 1 {
        total += 650;
    }
    // Slight priority nudge for curated actions on ties
    total += (100u16.saturating_sub(item.priority.min(100))) as i64;
    Some(total)
}

/// Canonical keyboard shortcut badge for built-in slash commands, surfaced on
/// the right edge of Command Palette rows for instant discoverability.
pub(super) fn slash_shortcut_hint(cmd: &str) -> Option<&'static str> {
    match cmd {
        "/model" | "/swap" => Some("Ctrl+P"),
        "/palette" | "/commands" => Some("Ctrl+K"),
        "/inbox" => Some("Alt+N"),
        "/gitview" => Some("Alt+G"),
        "/agents" => Some("Alt+A"),
        "/plan" => Some("Alt+P"),
        "/team" => Some("Ctrl+G"),
        "/inspect" => Some("Ctrl+I"),
        "/view" => Some("Ctrl+T"),
        "/voice" => Some("Ctrl+Space"),
        "/thinking" => Some("Shift+Tab"),
        "/role" => Some("Tab"),
        "/force" => Some("Ctrl+S"),
        "/steer" => Some("Alt+S"),
        "/clear" => Some("Ctrl+L"),
        "/quit" => Some("Ctrl+C"),
        _ => None,
    }
}

/// Returns `true` when selecting a slash command from the palette should prefill
/// the composer with `<cmd> ` rather than executing with empty arguments.
pub(super) fn slash_requires_argument(cmd: &str, desc: &str) -> bool {
    let first_tok = desc.split_whitespace().next().unwrap_or("");
    matches!(
        cmd,
        "/bug"
            | "/git_issue"
            | "/name"
            | "/goal"
            | "/steer"
            | "/role"
            | "/swap"
            | "/provider"
            | "/base-url"
            | "/verify"
            | "/learn"
    ) || (first_tok.starts_with('<') && !first_tok.contains('|'))
}

pub(super) struct PaletteRenderHits {
    pub(super) modal_rect: Rect,
    pub(super) filter_pills: Vec<(Rect, usize)>,
    pub(super) list_area: Rect,
    pub(super) scroll_offset: usize,
}

pub(super) fn draw_command_palette(
    frame: &mut Frame,
    area: Rect,
    modal: &CommandPaletteModal,
    p: &TuiPalette,
) -> PaletteRenderHits {
    let modal_w = ((area.width as f32 * 0.72) as u16)
        .clamp(52, 98)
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
        return PaletteRenderHits {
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
        return PaletteRenderHits {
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
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);

    let header = Line::from(vec![
        Span::styled(
            "◆ COMMAND PALETTE",
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("   {} actions", modal.visible.len()),
            Style::default().fg(p.muted),
        ),
    ]);
    frame.render_widget(Paragraph::new(header), chunks[0]);

    // Filter pills
    let mut pill_spans = Vec::new();
    let mut cur_x = chunks[1].x;
    for (idx, cat) in PaletteCategory::ALL_TABS.iter().copied().enumerate() {
        let label = format!(" {} ", cat.label());
        let w = str_display_width(&label) as u16;
        let active = cat == modal.category;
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

    // Search input row
    let query_line = if modal.query.is_empty() {
        Line::from(vec![
            Span::styled("▸ ", Style::default().fg(p.accent).bg(p.surface_alt)),
            Span::styled(
                "type an action, git/worktree task, tab, command, or skill...",
                Style::default().fg(p.muted).bg(p.surface_alt),
            ),
        ])
    } else {
        Line::from(vec![
            Span::styled("▸ ", Style::default().fg(p.accent).bg(p.surface_alt)),
            Span::styled(
                modal.query.clone(),
                Style::default()
                    .fg(p.text)
                    .bg(p.surface_alt)
                    .add_modifier(Modifier::BOLD),
            ),
        ])
    };
    frame.render_widget(
        Paragraph::new(query_line).style(Style::default().bg(p.surface_alt)),
        chunks[2],
    );

    let list_area = chunks[4];
    let capacity = (list_area.height as usize).max(1);
    let scroll_offset = if modal.selected >= capacity {
        modal.selected + 1 - capacity
    } else {
        0
    };

    if modal.visible.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No matching actions · Ctrl+U to clear filter or Tab to switch category.",
                Style::default().fg(p.muted),
            ))),
            list_area,
        );
        return PaletteRenderHits {
            modal_rect: rect,
            filter_pills,
            list_area,
            scroll_offset,
        };
    }

    let max_w = list_area.width as usize;
    let mut rows: Vec<Line<'static>> = Vec::with_capacity(capacity);
    for (vis_idx, &item_idx) in modal
        .visible
        .iter()
        .enumerate()
        .skip(scroll_offset)
        .take(capacity)
    {
        let item = &modal.items[item_idx];
        let is_sel = vis_idx == modal.selected;
        let row_bg = if is_sel { p.surface_alt } else { p.surface };
        let cat_tag = format!("[{}]", item.category.badge());
        let sc_text = item
            .shortcut
            .as_ref()
            .map(|s| format!(" {s} "))
            .unwrap_or_default();
        let sc_w = str_display_width(&sc_text);
        let prefix_w = 2 + str_display_width(&cat_tag) + 1;
        let avail = max_w
            .saturating_sub(prefix_w + sc_w + usize::from(sc_w > 0))
            .max(8);

        let title_budget = (avail / 2).clamp(14, 32).min(avail);
        let title = collapse_single_line(&item.title, title_budget);
        let title_w = str_display_width(&title);
        let sub_budget = avail.saturating_sub(title_w + 2);
        let sub = if sub_budget >= 8 && !item.subtitle.is_empty() {
            format!("  {}", collapse_single_line(&item.subtitle, sub_budget))
        } else {
            String::new()
        };
        let content_used = prefix_w + title_w + str_display_width(&sub) + sc_w;
        let pad = max_w.saturating_sub(content_used);

        let mut spans = vec![
            Span::styled(
                if is_sel { "▸ " } else { "  " },
                Style::default()
                    .fg(if is_sel { p.accent } else { p.muted })
                    .bg(row_bg),
            ),
            Span::styled(
                cat_tag,
                Style::default()
                    .fg(if item.category == PaletteCategory::Suggested {
                        p.warning
                    } else {
                        p.accent_alt
                    })
                    .bg(row_bg),
            ),
            Span::styled(" ", Style::default().bg(row_bg)),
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
        ];
        if !sub.is_empty() {
            spans.push(Span::styled(sub, Style::default().fg(p.muted).bg(row_bg)));
        }
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), Style::default().bg(row_bg)));
        }
        if !sc_text.is_empty() {
            spans.push(Span::styled(
                sc_text,
                Style::default()
                    .fg(if is_sel { p.bg } else { p.accent })
                    .bg(if is_sel { p.accent } else { p.surface_alt })
                    .add_modifier(Modifier::BOLD),
            ));
        }
        rows.push(Line::from(spans));
    }

    frame.render_widget(Paragraph::new(rows), list_area);

    PaletteRenderHits {
        modal_rect: rect,
        filter_pills,
        list_area,
        scroll_offset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    #[test]
    fn draw_command_palette_clamps_cleanly_on_tiny_and_zero_viewports() {
        let palette = TuiPalette::morpheus();
        let modal = CommandPaletteModal::open(
            vec![PaletteItem {
                category: PaletteCategory::Commands,
                priority: 100,
                title: "/swap".into(),
                subtitle: "Switch active harness".into(),
                shortcut: Some("Ctrl+P".into()),
                keywords: "swap model harness".into(),
                target: PaletteTarget::SubmitSlash("/swap".into()),
            }],
            "",
        );

        for (w, h) in [(1u16, 1u16), (2, 2), (5, 3), (12, 7), (80, 24)] {
            let backend = TestBackend::new(w, h);
            let mut terminal = Terminal::new(backend).expect("test terminal");
            terminal
                .draw(|frame| {
                    let area = frame.area();
                    let hits = draw_command_palette(frame, area, &modal, &palette);
                    assert!(hits.modal_rect.width <= area.width);
                    assert!(hits.modal_rect.height <= area.height);
                })
                .expect("draw succeeds without buffer out-of-bounds");
        }

        // Also verify zero-dimension sub-areas inside a valid frame do not panic.
        let backend = TestBackend::new(10, 10);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| {
                for zero_area in [
                    Rect::new(0, 0, 0, 0),
                    Rect::new(0, 0, 0, 5),
                    Rect::new(0, 0, 5, 0),
                ] {
                    let hits = draw_command_palette(frame, zero_area, &modal, &palette);
                    assert_eq!(hits.modal_rect.area(), 0);
                }
            })
            .expect("zero-area draw succeeds");
    }
}
