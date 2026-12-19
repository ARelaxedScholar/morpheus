//! Interactive fuzzy `/skills` picker modal.
//!
//! Zero startup cost: `TuiState` stores `Option<SkillsModalState>` (`None` until
//! `/skills` is opened). Supports instant case-insensitive fuzzy search over
//! skill name, description, source, and `[dag]` tag; multi-skill session
//! pinning (`Space` / `p`); inline DAG execution gating (`r` / `Alt+R`);
//! live registry reload (`Ctrl+R`); and a two-pane Ratatui preview showing
//! slash syntax, `allowed-tools`, bundled `references/` & `scripts/` files,
//! and a scrollable `SKILL.md` excerpt.

use crate::tui_theme::TuiPalette;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;
use std::collections::BTreeSet;
use std::path::PathBuf;

/// Maximum UTF-8 bytes kept in memory per skill for the modal's `SKILL.md`
/// preview pane so opening `/skills` with hundreds of installed skills stays
/// instantaneous and memory-light.
pub(super) const DEFAULT_PREVIEW_BODY_BYTES: usize = 8 * 1024;
const MAX_DISPLAYED_BUNDLED_FILES: usize = 24;
const PREVIEW_PAGE_STEP: u16 = 8;

/// Lightweight snapshot of a discovered skill rendered by [`SkillsModalState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SkillModalItem {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) source: String,
    pub(super) path: PathBuf,
    pub(super) sha256: String,
    pub(super) allowed_tools: Option<String>,
    pub(super) argument_hint: Option<String>,
    pub(super) disable_slash_command: bool,
    pub(super) is_compiled: bool,
    pub(super) dag_node_count: usize,
    pub(super) bundled_files: Vec<String>,
    pub(super) body_excerpt: String,
}

/// Action returned by [`SkillsModalState::handle_key`] to `TuiState`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SkillsModalAction {
    /// Key was handled internally (filter edit, navigation, preview scroll).
    None,
    /// Close the modal (`Esc` / `Ctrl+C`).
    Close,
    /// Invoke the named skill once (`Enter`).
    InvokeOnce(String),
    /// Toggle session pin state for the named skill (`Space` / `p`).
    TogglePin(String),
    /// Execute the named skill's compiled `skill.dag.json` (`r` / `Alt+R`).
    RunDag(String),
    /// Reload the skill registry (`Ctrl+R`).
    Reload,
}

/// Interactive state for the `/skills` fuzzy picker modal.
#[derive(Debug, Clone)]
pub(super) struct SkillsModalState {
    items: Vec<SkillModalItem>,
    filtered: Vec<usize>,
    pub(super) query: String,
    pub(super) selected: usize,
    pub(super) pinned: BTreeSet<String>,
    pub(super) scroll: u16,
    pub(super) status_msg: Option<String>,
    search_mode: bool,
}

impl SkillsModalState {
    /// Create a new modal state from discovered skill snapshots and currently
    /// pinned skill names.
    pub(super) fn new(mut items: Vec<SkillModalItem>, pinned: BTreeSet<String>) -> Self {
        normalize_items(&mut items);
        let mut state = Self {
            items,
            filtered: Vec::new(),
            query: String::new(),
            selected: 0,
            pinned,
            scroll: 0,
            status_msg: None,
            search_mode: false,
        };
        state.recompute_filter();
        state
    }

    /// Set the fuzzy filter query and recompute the filtered ranking.
    pub(super) fn set_query(&mut self, query: impl Into<String>) {
        self.query = query.into();
        self.search_mode = !self.query.is_empty();
        self.selected = 0;
        self.scroll = 0;
        self.recompute_filter();
    }

    /// Replace the backing skill list after a live registry reload while
    /// preserving the active query, pinned skills, and current selection where
    /// possible.
    pub(super) fn replace_items(&mut self, mut items: Vec<SkillModalItem>, status: Option<String>) {
        let prev_name = self.selected_item().map(|s| s.name.clone());
        normalize_items(&mut items);
        self.items = items;
        self.recompute_filter();
        if let Some(prev) = prev_name {
            if let Some(pos) = self
                .filtered
                .iter()
                .position(|&idx| self.items[idx].name.eq_ignore_ascii_case(&prev))
            {
                self.selected = pos;
            }
        }
        self.clamp_selection();
        self.scroll = 0;
        self.status_msg = status;
    }

    /// Currently highlighted skill, if any matches remain.
    pub(super) fn selected_item(&self) -> Option<&SkillModalItem> {
        self.filtered
            .get(self.selected)
            .and_then(|&idx| self.items.get(idx))
    }

    /// Case-insensitive membership check against [`Self::pinned`].
    pub(super) fn is_pinned(&self, name: &str) -> bool {
        self.pinned.contains(name)
            || self
                .pinned
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(name))
    }

    /// Handle a single terminal key event.
    pub(super) fn handle_key(&mut self, key: KeyEvent) -> SkillsModalAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        match key.code {
            KeyCode::Esc => return SkillsModalAction::Close,
            KeyCode::Char('c') if ctrl => return SkillsModalAction::Close,
            KeyCode::Char('r') if ctrl => {
                self.status_msg = Some("reloading skills…".to_string());
                return SkillsModalAction::Reload;
            }
            KeyCode::Char('r') if alt => return self.try_run_selected_dag(false),
            KeyCode::Enter => {
                if let Some(item) = self.selected_item() {
                    return SkillsModalAction::InvokeOnce(item.name.clone());
                }
                return SkillsModalAction::None;
            }
            KeyCode::Up => {
                self.move_up();
                return SkillsModalAction::None;
            }
            KeyCode::Down => {
                self.move_down();
                return SkillsModalAction::None;
            }
            KeyCode::Char('p') if ctrl => {
                self.move_up();
                return SkillsModalAction::None;
            }
            KeyCode::Char('n') if ctrl => {
                self.move_down();
                return SkillsModalAction::None;
            }
            KeyCode::Home => {
                self.selected = 0;
                self.scroll = 0;
                return SkillsModalAction::None;
            }
            KeyCode::End => {
                if !self.filtered.is_empty() {
                    self.selected = self.filtered.len() - 1;
                    self.scroll = 0;
                }
                return SkillsModalAction::None;
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_add(PREVIEW_PAGE_STEP);
                return SkillsModalAction::None;
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(PREVIEW_PAGE_STEP);
                return SkillsModalAction::None;
            }
            KeyCode::Char('d') if ctrl => {
                self.scroll = self.scroll.saturating_add(PREVIEW_PAGE_STEP);
                return SkillsModalAction::None;
            }
            KeyCode::Char('b') if ctrl => {
                self.scroll = self.scroll.saturating_sub(PREVIEW_PAGE_STEP);
                return SkillsModalAction::None;
            }
            KeyCode::Char('u') if ctrl => {
                self.set_query(String::new());
                self.status_msg = None;
                return SkillsModalAction::None;
            }
            KeyCode::Char('w') if ctrl => {
                pop_last_word(&mut self.query);
                if self.query.is_empty() {
                    self.search_mode = false;
                }
                self.selected = 0;
                self.scroll = 0;
                self.recompute_filter();
                return SkillsModalAction::None;
            }
            KeyCode::Backspace => {
                self.query.pop();
                if self.query.is_empty() {
                    self.search_mode = false;
                }
                self.selected = 0;
                self.scroll = 0;
                self.status_msg = None;
                self.recompute_filter();
                return SkillsModalAction::None;
            }
            KeyCode::Char(' ') if !ctrl && !alt => {
                return self.toggle_selected_pin();
            }
            _ => {}
        }

        // Single-key browse shortcuts when the filter bar is empty and not
        // explicitly focused via `/`.
        let browsing = self.query.is_empty() && !self.search_mode;
        if let KeyCode::Char(c) = key.code {
            if !ctrl && !alt {
                if browsing {
                    match c {
                        '/' => {
                            self.search_mode = true;
                            self.status_msg = None;
                            return SkillsModalAction::None;
                        }
                        'j' => {
                            self.move_down();
                            return SkillsModalAction::None;
                        }
                        'k' => {
                            self.move_up();
                            return SkillsModalAction::None;
                        }
                        'J' => {
                            self.scroll = self.scroll.saturating_add(4);
                            return SkillsModalAction::None;
                        }
                        'K' => {
                            self.scroll = self.scroll.saturating_sub(4);
                            return SkillsModalAction::None;
                        }
                        'p' => return self.toggle_selected_pin(),
                        'r' => return self.try_run_selected_dag(true),
                        _ => {}
                    }
                }
                if !c.is_control() {
                    self.search_mode = true;
                    self.query.push(c);
                    self.selected = 0;
                    self.scroll = 0;
                    self.status_msg = None;
                    self.recompute_filter();
                }
            }
        }

        SkillsModalAction::None
    }

    fn move_up(&mut self) {
        if self.selected > 0 {
            self.selected -= 1;
            self.scroll = 0;
        }
    }

    fn move_down(&mut self) {
        if self.selected + 1 < self.filtered.len() {
            self.selected += 1;
            self.scroll = 0;
        }
    }

    fn toggle_selected_pin(&mut self) -> SkillsModalAction {
        let Some(name) = self.selected_item().map(|item| item.name.clone()) else {
            return SkillsModalAction::None;
        };
        if let Some(existing) = self
            .pinned
            .iter()
            .find(|p| p.eq_ignore_ascii_case(&name))
            .cloned()
        {
            self.pinned.remove(&existing);
            self.status_msg = Some(format!("unpinned {name} ({} pinned)", self.pinned.len()));
        } else {
            self.pinned.insert(name.clone());
            self.status_msg = Some(format!("pinned {name} ({} pinned)", self.pinned.len()));
        }
        SkillsModalAction::TogglePin(name)
    }

    fn try_run_selected_dag(&mut self, hint_slash: bool) -> SkillsModalAction {
        let Some(item) = self.selected_item() else {
            return SkillsModalAction::None;
        };
        let name = item.name.clone();
        if item.is_compiled {
            SkillsModalAction::RunDag(name)
        } else {
            self.status_msg = Some(if hint_slash {
                format!("'{name}' has no compiled skill.dag.json (press / to filter)")
            } else {
                format!("'{name}' has no compiled skill.dag.json")
            });
            SkillsModalAction::None
        }
    }

    fn clamp_selection(&mut self) {
        if self.filtered.is_empty() {
            self.selected = 0;
        } else if self.selected >= self.filtered.len() {
            self.selected = self.filtered.len() - 1;
        }
    }

    fn recompute_filter(&mut self) {
        let trimmed = self.query.trim();
        if trimmed.is_empty() {
            self.filtered = (0..self.items.len()).collect();
            self.clamp_selection();
            return;
        }

        let tokens: Vec<String> = trimmed
            .split_whitespace()
            .map(|t| t.to_ascii_lowercase())
            .collect();
        let mut scored: Vec<(i32, usize)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| score_skill_item(item, &tokens).map(|score| (score, idx)))
            .collect();

        scored.sort_by(|(sa, ia), (sb, ib)| {
            sb.cmp(sa).then_with(|| {
                let a = &self.items[*ia];
                let b = &self.items[*ib];
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
                    .then_with(|| a.source.cmp(&b.source))
            })
        });

        self.filtered = scored.into_iter().map(|(_, idx)| idx).collect();
        self.clamp_selection();
    }
}

/// Truncate a `SKILL.md` body safely on a UTF-8 char boundary for modal preview.
pub(super) fn truncate_preview_body(body: &str, max_bytes: usize) -> String {
    let trimmed = body.trim();
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n\n… [preview truncated]", &trimmed[..end])
}

/// Compact display badge for a skill discovery source.
pub(super) fn compact_source_tag(source: &str) -> &str {
    let lower = source.trim();
    if lower.starts_with("workspace") {
        "ws"
    } else if lower.contains("plugin") {
        "plugin"
    } else if lower.starts_with("agy") {
        "agy"
    } else if lower.eq_ignore_ascii_case("claude") {
        "claude"
    } else if lower.eq_ignore_ascii_case("codex") {
        "codex"
    } else if lower.eq_ignore_ascii_case("morpheus") {
        "morpheus"
    } else if lower.eq_ignore_ascii_case("pi") {
        "pi"
    } else if lower.eq_ignore_ascii_case("agents") {
        "agents"
    } else {
        lower
    }
}

/// Render the two-pane interactive `/skills` modal centered inside `area`.
pub(super) fn render_skills_modal(
    frame: &mut Frame,
    area: Rect,
    state: &SkillsModalState,
    p: &TuiPalette,
) {
    if area.width < 16 || area.height < 8 {
        return;
    }

    let w = area.width.saturating_sub(4).clamp(48, 152).min(area.width);
    let h = area.height.saturating_sub(2).clamp(14, 44).min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

    frame.render_widget(Clear, rect);

    let count_part = if state.query.trim().is_empty() {
        format!("{}", state.items.len())
    } else {
        format!("{}/{}", state.filtered.len(), state.items.len())
    };
    let title = if state.pinned.is_empty() {
        format!(" Skills · {count_part} ")
    } else {
        format!(" Skills · {count_part} · ★ {} pinned ", state.pinned.len())
    };

    let block = Block::default()
        .title(Span::styled(
            title,
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(p.accent))
        .style(Style::default().bg(p.surface));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let footer_h = if state.status_msg.is_some() { 2 } else { 1 };
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(footer_h)])
        .split(inner);

    let horizontal = rows[0].width >= 84;
    let (left_area, right_area) = if horizontal {
        let left_w = ((u32::from(rows[0].width) * 42) / 100).clamp(32, 54) as u16;
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(left_w), Constraint::Min(30)])
            .split(rows[0]);
        (cols[0], cols[1])
    } else {
        let stack = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(42), Constraint::Percentage(58)])
            .split(rows[0]);
        (stack[0], stack[1])
    };

    render_list_pane(frame, left_area, state, p, horizontal);
    render_preview_pane(frame, right_area, state, p);
    render_footer_bar(frame, rows[1], state, p);
}

fn render_list_pane(
    frame: &mut Frame,
    area: Rect,
    state: &SkillsModalState,
    p: &TuiPalette,
    horizontal: bool,
) {
    let divider_border = if horizontal {
        Borders::RIGHT
    } else {
        Borders::BOTTOM
    };
    let pane_block = Block::default()
        .borders(divider_border)
        .border_style(Style::default().fg(p.muted))
        .style(Style::default().bg(p.surface));
    let inner = pane_block.inner(area);
    frame.render_widget(pane_block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(1)])
        .split(inner);

    // 1. Live fuzzy filter bar.
    let filter_active = state.search_mode || !state.query.is_empty();
    let filter_spans = if filter_active {
        vec![
            Span::styled(
                " / ",
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(state.query.clone(), Style::default().fg(p.text)),
            Span::styled("▌", Style::default().fg(p.accent)),
        ]
    } else {
        vec![
            Span::styled(" / ", Style::default().fg(p.muted)),
            Span::styled(
                "filter skills (name, source, dag)…",
                Style::default().fg(p.muted),
            ),
        ]
    };
    let filter_block = Block::default()
        .borders(Borders::BOTTOM)
        .border_style(Style::default().fg(if filter_active { p.accent } else { p.muted }))
        .style(Style::default().bg(p.surface_alt));
    frame.render_widget(
        Paragraph::new(Line::from(filter_spans)).block(filter_block),
        chunks[0],
    );

    // 2. Scrollable filtered skill list.
    let list_area = chunks[1];
    let mut lines: Vec<Line<'static>> = Vec::new();
    let content_w = list_area.width as usize;

    if state.filtered.is_empty() {
        if state.items.is_empty() {
            lines.push(Line::from(Span::styled(
                " no skills discovered",
                Style::default().fg(p.text_dim),
            )));
            lines.push(Line::from(Span::styled(
                " add SKILL.md under .agents/skills",
                Style::default().fg(p.muted),
            )));
        } else {
            lines.push(Line::from(Span::styled(
                format!(" no match for '{}'", state.query.trim()),
                Style::default().fg(p.warning),
            )));
            lines.push(Line::from(Span::styled(
                " press Ctrl+U to clear filter",
                Style::default().fg(p.muted),
            )));
        }
    } else {
        for (pos, &item_idx) in state.filtered.iter().enumerate() {
            let item = &state.items[item_idx];
            let selected = pos == state.selected;
            let pinned = state.is_pinned(&item.name);
            let bg = if selected { p.surface_alt } else { p.surface };
            let marker = if selected { "› " } else { "  " };
            let pin_badge = if pinned { "[★] " } else { "" };
            let dag_badge = if item.is_compiled { " [dag]" } else { "" };
            let src_tag = compact_source_tag(&item.source);
            let src_badge = format!(" [{src_tag}]");

            let reserved = marker.chars().count()
                + pin_badge.chars().count()
                + dag_badge.chars().count()
                + src_badge.chars().count()
                + 1;
            let max_name = content_w.saturating_sub(reserved).max(6);
            let display_name = truncate_chars(&item.name, max_name);

            let mut spans = vec![Span::styled(
                marker,
                Style::default()
                    .fg(p.accent)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD),
            )];
            if pinned {
                spans.push(Span::styled(
                    pin_badge,
                    Style::default()
                        .fg(p.warning)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            let name_style = if selected {
                Style::default()
                    .fg(p.text)
                    .bg(bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(p.text).bg(bg)
            };
            spans.push(Span::styled(display_name, name_style));
            if item.is_compiled {
                spans.push(Span::styled(
                    dag_badge,
                    Style::default()
                        .fg(p.accent_alt)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            spans.push(Span::styled(
                src_badge,
                Style::default().fg(source_tag_color(src_tag, p)).bg(bg),
            ));
            lines.push(Line::from(spans));
        }
    }

    let visible_h = list_area.height as usize;
    let scroll = if visible_h > 0 && state.selected >= visible_h {
        state
            .selected
            .saturating_sub(visible_h / 2)
            .min(lines.len().saturating_sub(visible_h))
    } else {
        0
    };

    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::default().bg(p.surface))
            .scroll((scroll.min(u16::MAX as usize) as u16, 0)),
        list_area,
    );
}

fn render_preview_pane(frame: &mut Frame, area: Rect, state: &SkillsModalState, p: &TuiPalette) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let Some(item) = state.selected_item() else {
        let empty = vec![
            Line::from(""),
            Line::from(Span::styled(
                " Select a skill to inspect its slash syntax, allowed tools, bundled files, and SKILL.md.",
                Style::default().fg(p.muted),
            )),
        ];
        frame.render_widget(
            Paragraph::new(empty)
                .style(Style::default().bg(p.bg))
                .wrap(Wrap { trim: false }),
            area,
        );
        return;
    };

    let pinned = state.is_pinned(&item.name);
    let src_tag = compact_source_tag(&item.source);
    let mut lines: Vec<Line<'static>> = Vec::new();

    // Header banner.
    let mut header_spans = vec![Span::styled(
        format!(" {}", item.name),
        Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
    )];
    if pinned {
        header_spans.push(Span::styled(
            " [★ pinned]",
            Style::default().fg(p.warning).add_modifier(Modifier::BOLD),
        ));
    }
    if item.is_compiled {
        let dag_label = if item.dag_node_count > 0 {
            format!(" [dag · {} nodes]", item.dag_node_count)
        } else {
            " [dag]".to_string()
        };
        header_spans.push(Span::styled(
            dag_label,
            Style::default()
                .fg(p.accent_alt)
                .add_modifier(Modifier::BOLD),
        ));
    }
    header_spans.push(Span::styled(
        format!(" [{src_tag}]"),
        Style::default().fg(source_tag_color(src_tag, p)),
    ));
    lines.push(Line::from(header_spans));

    // Description.
    if item.description.trim().is_empty() {
        lines.push(Line::from(Span::styled(
            " (no description)",
            Style::default().fg(p.muted),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            format!(" {}", item.description.trim()),
            Style::default().fg(p.text),
        )));
    }
    lines.push(Line::from(""));

    // Metadata rows.
    let slash_span = if item.disable_slash_command {
        Span::styled("(disabled · model/tool only)", Style::default().fg(p.muted))
    } else {
        let slash_text = match item.argument_hint.as_deref().map(str::trim) {
            Some(hint) if !hint.is_empty() => format!("/{} {}", item.name, hint),
            _ => format!("/{}", item.name),
        };
        Span::styled(
            slash_text,
            Style::default().fg(p.code_fg).add_modifier(Modifier::BOLD),
        )
    };
    lines.push(Line::from(vec![
        Span::styled(" slash   ", Style::default().fg(p.muted)),
        slash_span,
    ]));

    lines.push(Line::from(vec![
        Span::styled(" path    ", Style::default().fg(p.muted)),
        Span::styled(
            item.path.display().to_string(),
            Style::default().fg(p.text_dim),
        ),
    ]));

    lines.push(Line::from(vec![
        Span::styled(" source  ", Style::default().fg(p.muted)),
        Span::styled(item.source.clone(), Style::default().fg(p.text_dim)),
    ]));

    let tools_span = match item.allowed_tools.as_deref().map(str::trim) {
        Some(tools) if !tools.is_empty() => {
            Span::styled(tools.to_string(), Style::default().fg(p.warning))
        }
        _ => Span::styled("unrestricted", Style::default().fg(p.success)),
    };
    lines.push(Line::from(vec![
        Span::styled(" tools   ", Style::default().fg(p.muted)),
        tools_span,
    ]));

    if item.is_compiled {
        let node_desc = if item.dag_node_count > 0 {
            format!(
                "compiled skill.dag.json ({} node(s)) · press r to run",
                item.dag_node_count
            )
        } else {
            "compiled skill.dag.json · press r to run".to_string()
        };
        lines.push(Line::from(vec![
            Span::styled(" dag     ", Style::default().fg(p.muted)),
            Span::styled(node_desc, Style::default().fg(p.accent_alt)),
        ]));
    }

    if !item.sha256.is_empty() {
        let short_sha: String = item.sha256.chars().take(12).collect();
        lines.push(Line::from(vec![
            Span::styled(" sha256  ", Style::default().fg(p.muted)),
            Span::styled(short_sha, Style::default().fg(p.muted)),
        ]));
    }

    // Bundled references/ & scripts/ files.
    if item.bundled_files.is_empty() {
        lines.push(Line::from(vec![
            Span::styled(" files   ", Style::default().fg(p.muted)),
            Span::styled("(none)", Style::default().fg(p.muted)),
        ]));
    } else {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!(" Bundled files ({})", item.bundled_files.len()),
            Style::default()
                .fg(p.accent_alt)
                .add_modifier(Modifier::BOLD),
        )));
        for rel in item.bundled_files.iter().take(MAX_DISPLAYED_BUNDLED_FILES) {
            let color = if rel.starts_with("references/") || rel.starts_with("docs/") {
                p.code_fg
            } else if rel.starts_with("scripts/") {
                p.warning
            } else {
                p.text_dim
            };
            lines.push(Line::from(vec![
                Span::styled("   · ", Style::default().fg(p.muted)),
                Span::styled(rel.clone(), Style::default().fg(color)),
            ]));
        }
        if item.bundled_files.len() > MAX_DISPLAYED_BUNDLED_FILES {
            lines.push(Line::from(Span::styled(
                format!(
                    "   … and {} more bundled file(s)",
                    item.bundled_files.len() - MAX_DISPLAYED_BUNDLED_FILES
                ),
                Style::default().fg(p.muted),
            )));
        }
    }

    // Scrollable SKILL.md excerpt.
    lines.push(Line::from(""));
    let rule_w = (area.width as usize).saturating_sub(16).clamp(4, 48);
    let rule = "─".repeat(rule_w);
    lines.push(Line::from(Span::styled(
        format!(" ─── SKILL.md {rule}"),
        Style::default().fg(p.muted),
    )));

    if item.body_excerpt.trim().is_empty() {
        let msg = if item.is_compiled {
            " (DAG-only compiled skill — no prose SKILL.md body)"
        } else {
            " (empty SKILL.md body)"
        };
        lines.push(Line::from(Span::styled(msg, Style::default().fg(p.muted))));
    } else {
        let mut in_fence = false;
        for raw_line in item.body_excerpt.lines() {
            let trimmed = raw_line.trim_start();
            if trimmed.starts_with("```") {
                in_fence = !in_fence;
                lines.push(Line::from(Span::styled(
                    format!(" {raw_line}"),
                    Style::default().fg(p.muted),
                )));
            } else if in_fence {
                lines.push(Line::from(Span::styled(
                    format!(" {raw_line}"),
                    Style::default().fg(p.code_fg),
                )));
            } else if trimmed.starts_with('#') {
                lines.push(Line::from(Span::styled(
                    format!(" {raw_line}"),
                    Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
                )));
            } else if let Some(rest) = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix("* "))
            {
                let indent = &raw_line[..raw_line.len() - trimmed.len()];
                lines.push(Line::from(vec![
                    Span::styled(format!(" {indent}• "), Style::default().fg(p.accent_alt)),
                    Span::styled(rest.to_string(), Style::default().fg(p.text)),
                ]));
            } else {
                lines.push(Line::from(Span::styled(
                    format!(" {raw_line}"),
                    Style::default().fg(p.text),
                )));
            }
        }
    }

    let max_scroll = lines
        .len()
        .saturating_sub(area.height as usize)
        .min(u16::MAX as usize) as u16;
    let scroll = state.scroll.min(max_scroll);

    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::default().bg(p.bg))
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        area,
    );
}

fn render_footer_bar(frame: &mut Frame, area: Rect, state: &SkillsModalState, p: &TuiPalette) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(msg) = &state.status_msg {
        let color =
            if msg.contains("no compiled") || msg.contains("error") || msg.contains("failed") {
                p.warning
            } else {
                p.success
            };
        lines.push(Line::from(Span::styled(
            format!(" {msg}"),
            Style::default().fg(color),
        )));
    }

    let key_style = Style::default().fg(p.accent).add_modifier(Modifier::BOLD);
    let dim_style = Style::default().fg(p.text_dim);
    let dag_ready = state.selected_item().is_some_and(|s| s.is_compiled);
    let dag_key_style = if dag_ready {
        Style::default()
            .fg(p.accent_alt)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(p.muted)
    };
    let dag_desc_style = if dag_ready {
        dim_style
    } else {
        Style::default().fg(p.muted)
    };

    lines.push(Line::from(vec![
        Span::styled(" Enter", key_style),
        Span::styled(" invoke · ", dim_style),
        Span::styled("Space", key_style),
        Span::styled(" pin/unpin · ", dim_style),
        Span::styled("r", dag_key_style),
        Span::styled(" run DAG · ", dag_desc_style),
        Span::styled("Ctrl+R", key_style),
        Span::styled(" reload · ", dim_style),
        Span::styled("Esc", key_style),
        Span::styled(" close", dim_style),
    ]));

    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(p.surface)),
        area,
    );
}

fn source_tag_color(tag: &str, p: &TuiPalette) -> Color {
    match tag {
        "ws" => p.success,
        "morpheus" => p.accent,
        "claude" => p.warning,
        "agy" | "codex" => p.code_fg,
        "plugin" => p.accent_alt,
        _ => p.muted,
    }
}

fn normalize_items(items: &mut [SkillModalItem]) {
    for item in items.iter_mut() {
        if item.body_excerpt.len() > DEFAULT_PREVIEW_BODY_BYTES {
            item.body_excerpt =
                truncate_preview_body(&item.body_excerpt, DEFAULT_PREVIEW_BODY_BYTES);
        }
    }
    items.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.source.cmp(&b.source))
    });
}

fn score_skill_item(item: &SkillModalItem, tokens: &[String]) -> Option<i32> {
    let name_lc = item.name.to_ascii_lowercase();
    let desc_lc = item.description.to_ascii_lowercase();
    let src_lc = item.source.to_ascii_lowercase();
    let tag_lc = compact_source_tag(&item.source).to_ascii_lowercase();

    let mut total = 0i32;
    for token in tokens {
        let mut best: Option<i32> = None;
        if let Some(s) = fuzzy_score_field(&name_lc, token) {
            best = Some(best.map_or(s * 4, |cur| cur.max(s * 4)));
        }
        if item.is_compiled {
            if let Some(s) = substring_score_field("[dag]", token)
                .or_else(|| substring_score_field("compiled", token))
            {
                best = Some(best.map_or(s * 3, |cur| cur.max(s * 3)));
            }
        }
        if let Some(s) =
            substring_score_field(&tag_lc, token).or_else(|| substring_score_field(&src_lc, token))
        {
            best = Some(best.map_or(s * 2, |cur| cur.max(s * 2)));
        }
        if let Some(s) = substring_score_field(&desc_lc, token) {
            best = Some(best.map_or(s, |cur| cur.max(s)));
        }
        total += best?;
    }
    Some(total)
}

/// Case-insensitive exact / prefix / contiguous substring scorer used for
/// descriptions, source tags, and `[dag]` badges so short tokens like `ws`
/// do not falsely match unrelated prose via sparse subsequences.
fn substring_score_field(haystack: &str, needle: &str) -> Option<i32> {
    if needle.is_empty() {
        return Some(1);
    }
    if haystack.is_empty() {
        return None;
    }

    if haystack == needle {
        return Some(1_000);
    }
    if haystack.starts_with(needle) {
        let len_penalty = (haystack
            .chars()
            .count()
            .saturating_sub(needle.chars().count())) as i32;
        return Some(600 - len_penalty.min(120));
    }
    if let Some(byte_pos) = haystack.find(needle) {
        let at_boundary = byte_pos == 0
            || haystack[..byte_pos]
                .chars()
                .next_back()
                .is_some_and(is_word_sep);
        let base = if at_boundary { 420 } else { 260 };
        let pos_penalty = (byte_pos as i32).min(120);
        return Some(base - pos_penalty);
    }
    None
}

/// Fast case-insensitive fuzzy matcher (expects both `haystack` and `needle`
/// already lowercased). Higher score means a tighter, earlier, or more
/// boundary-aligned match.
fn fuzzy_score_field(haystack: &str, needle: &str) -> Option<i32> {
    if let Some(score) = substring_score_field(haystack, needle) {
        return Some(score);
    }
    if haystack.is_empty() {
        return None;
    }

    // Subsequence fuzzy scan with consecutive + word-boundary bonuses.
    let mut score = 80i32;
    let mut needle_chars = needle.chars();
    let mut current = needle_chars.next()?;
    let mut prev_match_idx: Option<usize> = None;
    let mut prev_char: Option<char> = None;
    let mut matched = 0usize;

    for (idx, ch) in haystack.chars().enumerate() {
        if ch == current {
            matched += 1;
            if idx == 0 || prev_char.is_some_and(is_word_sep) {
                score += 18;
            }
            if let Some(prev) = prev_match_idx {
                let gap = idx.saturating_sub(prev + 1);
                if gap == 0 {
                    score += 20;
                } else {
                    score -= (gap as i32).min(12);
                }
            } else {
                score -= (idx as i32).min(24);
            }
            prev_match_idx = Some(idx);
            match needle_chars.next() {
                Some(next) => current = next,
                None => {
                    let excess = haystack.chars().count().saturating_sub(matched) as i32;
                    return Some((score - excess.min(40)).max(1));
                }
            }
        }
        prev_char = Some(ch);
    }

    None
}

fn is_word_sep(ch: char) -> bool {
    matches!(ch, '-' | '_' | '/' | ' ' | '.' | ':' | '[' | ']')
}

fn pop_last_word(s: &mut String) {
    while s.chars().next_back().is_some_and(char::is_whitespace) {
        s.pop();
    }
    while s
        .chars()
        .next_back()
        .is_some_and(|c| !char::is_whitespace(c))
    {
        s.pop();
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let head: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{head}…")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn sample_items() -> Vec<SkillModalItem> {
        vec![
            SkillModalItem {
                name: "rust-review".into(),
                description: "Audit Rust lifetimes, unsafe blocks, and clippy lints".into(),
                source: "workspace-agents".into(),
                path: PathBuf::from("/repo/.agents/skills/rust-review/SKILL.md"),
                sha256: "abcdef0123456789abcdef0123456789".into(),
                allowed_tools: Some("read, search, grep".into()),
                argument_hint: Some("<path-or-crate>".into()),
                disable_slash_command: false,
                is_compiled: false,
                dag_node_count: 0,
                bundled_files: vec![
                    "references/clippy-checklist.md".into(),
                    "scripts/check.sh".into(),
                ],
                body_excerpt: "# Rust Review\n\n- Check unsafe invariants\n- Verify tests\n".into(),
            },
            SkillModalItem {
                name: "release-gate".into(),
                description: "Compiled release readiness DAG pipeline".into(),
                source: "morpheus".into(),
                path: PathBuf::from("/home/user/.morpheus/skills/release-gate/skill.dag.json"),
                sha256: "11223344556677889900aabbccddeeff".into(),
                allowed_tools: None,
                argument_hint: None,
                disable_slash_command: false,
                is_compiled: true,
                dag_node_count: 4,
                bundled_files: vec![],
                body_excerpt: "# Release Gate\n\nRuns deterministic checks.".into(),
            },
            SkillModalItem {
                name: "hyperframes-cli".into(),
                description: "Scaffold, preview, and render HTML video timelines".into(),
                source: "agy-plugin".into(),
                path: PathBuf::from(
                    "/home/user/.gemini/config/plugins/hf/skills/hyperframes-cli/SKILL.md",
                ),
                sha256: "99887766554433221100ffeeddccbbaa".into(),
                allowed_tools: Some("bash, read".into()),
                argument_hint: Some("<subcommand>".into()),
                disable_slash_command: false,
                is_compiled: false,
                dag_node_count: 0,
                bundled_files: vec!["references/cli-json.md".into()],
                body_excerpt: "```bash\nhyperframes render\n```".into(),
            },
            SkillModalItem {
                name: "claude-memory".into(),
                description: "Maintain project memory notes".into(),
                source: "claude".into(),
                path: PathBuf::from("/home/user/.claude/skills/claude-memory/SKILL.md"),
                sha256: "deadbeefcafebabe0011223344556677".into(),
                allowed_tools: None,
                argument_hint: None,
                disable_slash_command: true,
                is_compiled: false,
                dag_node_count: 0,
                bundled_files: vec![],
                body_excerpt: "Memory policy body.".into(),
            },
        ]
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn fuzzy_filtering_matches_name_description_source_and_dag() {
        let mut state = SkillsModalState::new(sample_items(), BTreeSet::new());
        assert_eq!(state.filtered.len(), 4);

        // Subsequence fuzzy match on name.
        state.set_query("hfcli");
        assert_eq!(
            state.selected_item().map(|s| s.name.as_str()),
            Some("hyperframes-cli")
        );

        // Source tag match (`ws` -> workspace-agents).
        state.set_query("ws");
        assert_eq!(state.filtered.len(), 1);
        assert_eq!(
            state.selected_item().map(|s| s.name.as_str()),
            Some("rust-review")
        );

        // `[dag]` badge match.
        state.set_query("[dag]");
        assert_eq!(state.filtered.len(), 1);
        assert_eq!(
            state.selected_item().map(|s| s.name.as_str()),
            Some("release-gate")
        );

        // Description match (case-insensitive).
        state.set_query("CLIPPY");
        assert_eq!(state.filtered.len(), 1);
        assert_eq!(
            state.selected_item().map(|s| s.name.as_str()),
            Some("rust-review")
        );

        // Multi-token AND match across source + description.
        state.set_query("plugin video");
        assert_eq!(state.filtered.len(), 1);
        assert_eq!(
            state.selected_item().map(|s| s.name.as_str()),
            Some("hyperframes-cli")
        );
    }

    #[test]
    fn multi_skill_pin_and_unpin_toggle() {
        let mut state = SkillsModalState::new(sample_items(), BTreeSet::new());
        // Sorted order: claude-memory (0), hyperframes-cli (1), release-gate (2), rust-review (3)
        assert_eq!(
            state.selected_item().map(|s| s.name.as_str()),
            Some("claude-memory")
        );

        // Pin first skill via Space.
        assert_eq!(
            state.handle_key(key(KeyCode::Char(' '))),
            SkillsModalAction::TogglePin("claude-memory".into())
        );
        assert!(state.is_pinned("claude-memory"));

        // Move down and pin second skill via `p`.
        assert_eq!(
            state.handle_key(key(KeyCode::Char('j'))),
            SkillsModalAction::None
        );
        assert_eq!(
            state.handle_key(key(KeyCode::Char('p'))),
            SkillsModalAction::TogglePin("hyperframes-cli".into())
        );
        assert_eq!(state.pinned.len(), 2);
        assert!(state.is_pinned("claude-memory"));
        assert!(state.is_pinned("hyperframes-cli"));

        // Unpin second skill while first remains pinned.
        assert_eq!(
            state.handle_key(key(KeyCode::Char(' '))),
            SkillsModalAction::TogglePin("hyperframes-cli".into())
        );
        assert_eq!(state.pinned.len(), 1);
        assert!(state.is_pinned("claude-memory"));
        assert!(!state.is_pinned("hyperframes-cli"));
    }

    #[test]
    fn dag_run_gating_only_fires_for_compiled_skills() {
        let mut state = SkillsModalState::new(sample_items(), BTreeSet::new());
        // Index 0 is `claude-memory` (not compiled).
        assert_eq!(
            state.handle_key(key(KeyCode::Char('r'))),
            SkillsModalAction::None
        );
        assert!(
            state
                .status_msg
                .as_deref()
                .is_some_and(|m| m.contains("no compiled skill.dag.json")),
            "non-compiled skill should explain why DAG cannot run"
        );

        // Move down twice to `release-gate` (compiled).
        state.handle_key(key(KeyCode::Down));
        state.handle_key(key(KeyCode::Down));
        assert_eq!(
            state.selected_item().map(|s| s.name.as_str()),
            Some("release-gate")
        );
        assert_eq!(
            state.handle_key(key(KeyCode::Char('r'))),
            SkillsModalAction::RunDag("release-gate".into())
        );

        // Alt+R also works while filtering.
        state.set_query("release");
        assert_eq!(
            state.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT)),
            SkillsModalAction::RunDag("release-gate".into())
        );
    }

    #[test]
    fn keyboard_navigation_scroll_reload_invoke_and_close() {
        let mut state = SkillsModalState::new(sample_items(), BTreeSet::new());

        // Down / Ctrl+N / Up / Ctrl+P navigation + PgDn / PgUp scroll.
        state.handle_key(key(KeyCode::Down));
        assert_eq!(state.selected, 1);
        state.handle_key(ctrl('n'));
        assert_eq!(state.selected, 2);
        state.handle_key(key(KeyCode::PageDown));
        assert_eq!(state.scroll, PREVIEW_PAGE_STEP);
        state.handle_key(key(KeyCode::PageUp));
        assert_eq!(state.scroll, 0);

        // Moving resets preview scroll.
        state.handle_key(key(KeyCode::PageDown));
        state.handle_key(ctrl('p'));
        assert_eq!(state.selected, 1);
        assert_eq!(state.scroll, 0);

        // Typing filters; `/` lets users start a query with `r`/`j`/`k`/`p`.
        state.handle_key(key(KeyCode::Char('/')));
        state.handle_key(key(KeyCode::Char('r')));
        state.handle_key(key(KeyCode::Char('u')));
        state.handle_key(key(KeyCode::Char('s')));
        state.handle_key(key(KeyCode::Char('t')));
        assert_eq!(state.query, "rust");
        assert_eq!(
            state.selected_item().map(|s| s.name.as_str()),
            Some("rust-review")
        );

        // Enter invokes selected skill.
        assert_eq!(
            state.handle_key(key(KeyCode::Enter)),
            SkillsModalAction::InvokeOnce("rust-review".into())
        );

        // Ctrl+R requests reload.
        assert_eq!(state.handle_key(ctrl('r')), SkillsModalAction::Reload);

        // replace_items preserves selection by name and updates status.
        state.replace_items(sample_items(), Some("reloaded 4 skills".into()));
        assert_eq!(
            state.selected_item().map(|s| s.name.as_str()),
            Some("rust-review")
        );
        assert_eq!(state.status_msg.as_deref(), Some("reloaded 4 skills"));

        // Ctrl+U clears filter.
        state.handle_key(ctrl('u'));
        assert!(state.query.is_empty());
        assert_eq!(state.filtered.len(), 4);

        // Esc and Ctrl+C close the modal.
        assert_eq!(
            state.handle_key(key(KeyCode::Esc)),
            SkillsModalAction::Close
        );
        assert_eq!(state.handle_key(ctrl('c')), SkillsModalAction::Close);
    }

    #[test]
    fn preview_truncation_is_utf8_safe() {
        let unicode = "🦀".repeat(40);
        let truncated = truncate_preview_body(&unicode, 15);
        assert!(truncated.contains("[preview truncated]"));
        assert!(truncated.starts_with("🦀🦀🦀"));
    }

    #[test]
    fn ratatui_test_backend_render_smoke_test() {
        let mut pinned = BTreeSet::new();
        pinned.insert("rust-review".to_string());
        let mut state = SkillsModalState::new(sample_items(), pinned);
        // Select `rust-review` so bundled files, argument hint, and allowed-tools render.
        state.set_query("rust");
        state.status_msg = Some("pinned rust-review (1 pinned)".into());

        let palette = TuiPalette::morpheus();
        let backend = TestBackend::new(120, 34);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|frame| {
                let area = frame.area();
                render_skills_modal(frame, area, &state, &palette);
            })
            .unwrap();

        let buf = terminal.backend().buffer();
        let mut screen = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }

        assert!(screen.contains("Skills"), "modal title missing:\n{screen}");
        assert!(
            screen.contains("[★]"),
            "pinned indicator missing:\n{screen}"
        );
        assert!(
            screen.contains("rust-review"),
            "skill name missing:\n{screen}"
        );
        assert!(screen.contains("[ws]"), "source badge missing:\n{screen}");
        assert!(
            screen.contains("/rust-review <path-or-crate>"),
            "slash command + argument-hint missing:\n{screen}"
        );
        assert!(
            screen.contains("read, search, grep"),
            "allowed-tools missing:\n{screen}"
        );
        assert!(
            screen.contains("references/clippy-checklist.md"),
            "bundled references file missing:\n{screen}"
        );
        assert!(
            screen.contains("scripts/check.sh"),
            "bundled scripts file missing:\n{screen}"
        );
        assert!(
            screen.contains("Enter invoke"),
            "footer legend missing:\n{screen}"
        );

        // Also smoke-test narrow stacked layout & compiled `[dag]` badge + unrestricted tools.
        let mut narrow_state = SkillsModalState::new(sample_items(), BTreeSet::new());
        narrow_state.set_query("release");
        let narrow_backend = TestBackend::new(64, 24);
        let mut narrow_term = Terminal::new(narrow_backend).unwrap();
        narrow_term
            .draw(|frame| {
                render_skills_modal(frame, frame.area(), &narrow_state, &palette);
            })
            .unwrap();
        let nbuf = narrow_term.backend().buffer();
        let mut nscreen = String::new();
        for y in 0..nbuf.area.height {
            for x in 0..nbuf.area.width {
                nscreen.push_str(nbuf[(x, y)].symbol());
            }
            nscreen.push('\n');
        }
        assert!(nscreen.contains("[dag]"), "dag badge missing:\n{nscreen}");
        assert!(
            nscreen.contains("unrestricted"),
            "unrestricted tools label missing:\n{nscreen}"
        );

        // Tiny terminal size must not panic.
        let tiny_backend = TestBackend::new(10, 5);
        let mut tiny_term = Terminal::new(tiny_backend).unwrap();
        tiny_term
            .draw(|frame| {
                render_skills_modal(frame, frame.area(), &narrow_state, &palette);
            })
            .unwrap();
    }
}
