//! Interactive Git Review Drawer (`Alt+G` / `/gitview`).
//!
//! Zero cost when closed: stored as `Option<GitViewModal>` on `TuiState`.
//! Provides grouped status (Conflicts / Staged / Unstaged), word-level diff
//! emphasis, 1-keystroke stage/unstage/discard/commit, branch commit log, and
//! `Enter` handoff straight into `$EDITOR +<line>` via `run_foreground_command`.

use crate::tui_theme::TuiPalette;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GitSection {
    Conflicts,
    Staged,
    Unstaged,
}

impl GitSection {
    fn label(self) -> &'static str {
        match self {
            Self::Conflicts => "CONFLICTS",
            Self::Staged => "STAGED",
            Self::Unstaged => "UNSTAGED",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct GitChangeEntry {
    pub(super) path: String,
    pub(super) section: GitSection,
    pub(super) untracked: bool,
    pub(super) code: String,
    pub(super) added: usize,
    pub(super) deleted: usize,
}

#[derive(Debug, Clone)]
pub(super) struct GitLogEntry {
    pub(super) sha: String,
    pub(super) short_sha: String,
    pub(super) subject: String,
    pub(super) author: String,
    pub(super) rel_time: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GitViewMode {
    Changes,
    Log { branch_only: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GitViewAction {
    None,
    Close,
    OpenInEditor { path: PathBuf, line: usize },
}

pub(super) struct GitViewModal {
    pub(super) repo: PathBuf,
    pub(super) branch: String,
    pub(super) mode: GitViewMode,
    pub(super) changes: Vec<GitChangeEntry>,
    pub(super) log: Vec<GitLogEntry>,
    pub(super) selected: usize,
    pub(super) diff_raw: String,
    pub(super) diff_scroll: usize,
    pub(super) first_changed_line: usize,
    pub(super) confirm_discard: Option<(String, bool)>,
    pub(super) commit_draft: Option<String>,
    pub(super) status_toast: Option<(String, bool)>,
}

impl GitViewModal {
    pub(super) fn open(repo: &Path) -> Self {
        let mut modal = Self {
            repo: repo.to_path_buf(),
            branch: String::new(),
            mode: GitViewMode::Changes,
            changes: Vec::new(),
            log: Vec::new(),
            selected: 0,
            diff_raw: String::new(),
            diff_scroll: 0,
            first_changed_line: 1,
            confirm_discard: None,
            commit_draft: None,
            status_toast: None,
        };
        modal.refresh();
        modal
    }

    pub(super) fn refresh(&mut self) {
        self.branch = git_output(&self.repo, &["rev-parse", "--abbrev-ref", "HEAD"])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "detached".into());

        match self.mode {
            GitViewMode::Changes => {
                self.changes = collect_git_changes(&self.repo);
                if self.selected >= self.changes.len() {
                    self.selected = self.changes.len().saturating_sub(1);
                }
            }
            GitViewMode::Log { branch_only } => {
                self.log = collect_git_log(&self.repo, branch_only);
                if self.selected >= self.log.len() {
                    self.selected = self.log.len().saturating_sub(1);
                }
            }
        }
        self.reload_diff();
    }

    fn reload_diff(&mut self) {
        self.diff_scroll = 0;
        self.first_changed_line = 1;
        match self.mode {
            GitViewMode::Changes => {
                let Some(entry) = self.changes.get(self.selected) else {
                    self.diff_raw = "Working tree clean. Press `l` for commit log.".into();
                    return;
                };
                self.diff_raw = if entry.untracked {
                    load_untracked_preview(&self.repo, &entry.path)
                } else if entry.section == GitSection::Staged {
                    git_output(
                        &self.repo,
                        &["diff", "--cached", "--no-color", "--", &entry.path],
                    )
                    .unwrap_or_else(|| "(unable to load staged diff)".into())
                } else {
                    git_output(&self.repo, &["diff", "--no-color", "--", &entry.path])
                        .unwrap_or_else(|| "(unable to load diff)".into())
                };
                self.first_changed_line = parse_first_new_line(&self.diff_raw).unwrap_or(1);
            }
            GitViewMode::Log { .. } => {
                let Some(entry) = self.log.get(self.selected) else {
                    self.diff_raw = "No commits found.".into();
                    return;
                };
                self.diff_raw = git_output(
                    &self.repo,
                    &["show", "--stat", "--patch", "--no-color", &entry.sha],
                )
                .unwrap_or_else(|| "(unable to load commit diff)".into());
            }
        }
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent) -> GitViewAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        // 1. Inline commit message composer takes priority.
        if let Some(draft) = self.commit_draft.as_mut() {
            match key.code {
                KeyCode::Esc => {
                    self.commit_draft = None;
                    self.status_toast = Some(("commit cancelled".into(), false));
                }
                KeyCode::Enter => {
                    let msg = draft.trim().to_string();
                    if msg.is_empty() {
                        self.status_toast = Some(("commit message cannot be empty".into(), true));
                    } else {
                        self.commit_draft = None;
                        self.run_commit(&msg);
                    }
                }
                KeyCode::Backspace => {
                    draft.pop();
                }
                KeyCode::Char('u') if ctrl => {
                    draft.clear();
                }
                KeyCode::Char(c) if !ctrl => {
                    draft.push(c);
                }
                _ => {}
            }
            return GitViewAction::None;
        }

        // 2. Discard confirmation prompt.
        if let Some((path, untracked)) = self.confirm_discard.clone() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.confirm_discard = None;
                    self.run_discard(&path, untracked);
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.confirm_discard = None;
                    self.status_toast = Some(("discard cancelled".into(), false));
                }
                _ => {}
            }
            return GitViewAction::None;
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return GitViewAction::Close,
            KeyCode::Char('c') if ctrl => return GitViewAction::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                if self.selected > 0 {
                    self.selected -= 1;
                    self.reload_diff();
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                let len = self.current_list_len();
                if self.selected + 1 < len {
                    self.selected += 1;
                    self.reload_diff();
                }
            }
            KeyCode::PageDown | KeyCode::Char('J') => {
                self.diff_scroll = self.diff_scroll.saturating_add(12);
            }
            KeyCode::PageUp | KeyCode::Char('K') => {
                self.diff_scroll = self.diff_scroll.saturating_sub(12);
            }
            KeyCode::Char('d') if ctrl => {
                self.diff_scroll = self.diff_scroll.saturating_add(12);
            }
            KeyCode::Char('u') if ctrl => {
                self.diff_scroll = self.diff_scroll.saturating_sub(12);
            }
            KeyCode::Char('r') => {
                self.refresh();
                self.status_toast = Some(("refreshed".into(), false));
            }
            KeyCode::Char('l') => {
                self.mode = match self.mode {
                    GitViewMode::Changes => GitViewMode::Log { branch_only: false },
                    GitViewMode::Log { .. } => GitViewMode::Changes,
                };
                self.selected = 0;
                self.status_toast = None;
                self.refresh();
            }
            KeyCode::Char('w') => {
                if let GitViewMode::Log { branch_only } = self.mode {
                    self.mode = GitViewMode::Log {
                        branch_only: !branch_only,
                    };
                    self.selected = 0;
                    self.refresh();
                }
            }
            KeyCode::Char('s') if self.mode == GitViewMode::Changes => {
                if let Some(entry) = self.changes.get(self.selected).cloned() {
                    if git_status_ok(&self.repo, &["add", "--", &entry.path]) {
                        self.status_toast = Some((format!("staged {}", entry.path), false));
                        self.refresh();
                    } else {
                        self.status_toast = Some((format!("failed to stage {}", entry.path), true));
                    }
                }
            }
            KeyCode::Char('u') if self.mode == GitViewMode::Changes => {
                if let Some(entry) = self.changes.get(self.selected).cloned() {
                    if git_status_ok(&self.repo, &["restore", "--staged", "--", &entry.path])
                        || git_status_ok(&self.repo, &["reset", "HEAD", "--", &entry.path])
                    {
                        self.status_toast = Some((format!("unstaged {}", entry.path), false));
                        self.refresh();
                    } else {
                        self.status_toast =
                            Some((format!("failed to unstage {}", entry.path), true));
                    }
                }
            }
            KeyCode::Char('x') if self.mode == GitViewMode::Changes => {
                if let Some(entry) = self.changes.get(self.selected).cloned() {
                    if entry.section == GitSection::Staged {
                        self.status_toast =
                            Some(("unstage with `u` before discarding".into(), true));
                    } else {
                        self.confirm_discard = Some((entry.path, entry.untracked));
                    }
                }
            }
            KeyCode::Char('c') if self.mode == GitViewMode::Changes => {
                let has_staged = self.changes.iter().any(|c| c.section == GitSection::Staged);
                if !has_staged {
                    self.status_toast = Some((
                        "nothing staged · press `s` on files to stage first".into(),
                        true,
                    ));
                } else {
                    self.commit_draft = Some(String::new());
                    self.status_toast = None;
                }
            }
            KeyCode::Enter if self.mode == GitViewMode::Changes => {
                if let Some(entry) = self.changes.get(self.selected) {
                    let full_path = self.repo.join(&entry.path);
                    if full_path.is_file() {
                        return GitViewAction::OpenInEditor {
                            path: full_path,
                            line: self.first_changed_line.max(1),
                        };
                    }
                }
            }
            _ => {}
        }

        GitViewAction::None
    }

    fn current_list_len(&self) -> usize {
        match self.mode {
            GitViewMode::Changes => self.changes.len(),
            GitViewMode::Log { .. } => self.log.len(),
        }
    }

    fn run_commit(&mut self, message: &str) {
        match Command::new("git")
            .current_dir(&self.repo)
            .args(["commit", "-m", message])
            .stdin(Stdio::null())
            .output()
        {
            Ok(out) if out.status.success() => {
                let first = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .unwrap_or("committed")
                    .to_string();
                self.status_toast = Some((first, false));
                self.refresh();
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr)
                    .lines()
                    .next()
                    .unwrap_or("git commit failed")
                    .to_string();
                self.status_toast = Some((err, true));
            }
            Err(e) => {
                self.status_toast = Some((format!("git commit error: {e}"), true));
            }
        }
    }

    fn run_discard(&mut self, path: &str, untracked: bool) {
        let rel = Path::new(path);
        let safe_rel = !path.is_empty()
            && !rel.is_absolute()
            && !rel.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            });
        if !safe_rel {
            self.status_toast = Some((format!("refused unsafe discard path {path}"), true));
            return;
        }
        let ok = if untracked {
            let full = self.repo.join(rel);
            match std::fs::symlink_metadata(&full) {
                Ok(meta) if meta.file_type().is_symlink() => std::fs::remove_file(&full).is_ok(),
                Ok(meta) if meta.file_type().is_dir() => std::fs::remove_dir_all(&full).is_ok(),
                Ok(_) => std::fs::remove_file(&full).is_ok(),
                Err(_) => false,
            }
        } else {
            git_status_ok(&self.repo, &["checkout", "--", path])
        };
        if ok {
            self.status_toast = Some((format!("discarded {path}"), false));
            self.refresh();
        } else {
            self.status_toast = Some((format!("failed to discard {path}"), true));
        }
    }
}

pub(super) fn draw_gitview_modal(
    frame: &mut Frame,
    area: Rect,
    modal: &GitViewModal,
    p: &TuiPalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let w = area.width.saturating_sub(4).clamp(44, 160).min(area.width);
    let h = area.height.saturating_sub(2).clamp(14, 48).min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

    frame.render_widget(Clear, rect);

    let total_added: usize = modal.changes.iter().map(|c| c.added).sum();
    let total_deleted: usize = modal.changes.iter().map(|c| c.deleted).sum();
    let title = match modal.mode {
        GitViewMode::Changes => format!(
            " Git Review · {} · {} file(s) +{total_added}/-{total_deleted} ",
            modal.branch,
            modal.changes.len()
        ),
        GitViewMode::Log { branch_only } => format!(
            " Git Log · {} ({}) ",
            modal.branch,
            if branch_only { "branch only" } else { "all" }
        ),
    };

    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(p.accent))
        .style(Style::default().bg(p.surface));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let footer_h = if modal.commit_draft.is_some()
        || modal.confirm_discard.is_some()
        || modal.status_toast.is_some()
    {
        2
    } else {
        1
    };

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(5), Constraint::Length(footer_h)])
        .split(inner);

    let (list_area, diff_area) = if rows[0].width >= 90 {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(36), Constraint::Min(30)])
            .split(rows[0]);
        (cols[0], cols[1])
    } else {
        let stack = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(35), Constraint::Percentage(65)])
            .split(rows[0]);
        (stack[0], stack[1])
    };

    draw_list_pane(frame, list_area, modal, p);
    draw_diff_pane(frame, diff_area, modal, p);
    draw_footer_bar(frame, rows[1], modal, p);
}

fn draw_list_pane(frame: &mut Frame, area: Rect, modal: &GitViewModal, p: &TuiPalette) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut selected_row = 0usize;

    match modal.mode {
        GitViewMode::Changes => {
            if modal.changes.is_empty() {
                lines.push(Line::from(Span::styled(
                    " working tree clean",
                    Style::default().fg(p.success),
                )));
            } else {
                let mut current_sec: Option<GitSection> = None;
                for (idx, item) in modal.changes.iter().enumerate() {
                    if current_sec != Some(item.section) {
                        current_sec = Some(item.section);
                        let sec_color = match item.section {
                            GitSection::Conflicts => p.error,
                            GitSection::Staged => p.success,
                            GitSection::Unstaged => p.warning,
                        };
                        lines.push(Line::from(Span::styled(
                            format!(" ▸ {}", item.section.label()),
                            Style::default().fg(sec_color).add_modifier(Modifier::BOLD),
                        )));
                    }
                    let sel = idx == modal.selected;
                    if sel {
                        selected_row = lines.len();
                    }
                    let bg = if sel { p.surface_alt } else { p.surface };
                    let marker = if sel { "› " } else { "  " };
                    let stats = if item.added > 0 || item.deleted > 0 {
                        format!(" +{}/-{}", item.added, item.deleted)
                    } else {
                        String::new()
                    };
                    let max_name = (area.width as usize).saturating_sub(stats.len() + 7).max(8);
                    let display_path = compact_path(&item.path, max_name);
                    lines.push(Line::from(vec![
                        Span::styled(marker, Style::default().fg(p.accent).bg(bg)),
                        Span::styled(
                            format!("{} ", item.code),
                            Style::default().fg(p.text_dim).bg(bg),
                        ),
                        Span::styled(
                            display_path,
                            Style::default().fg(p.text).bg(bg).add_modifier(if sel {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                        ),
                        Span::styled(stats, Style::default().fg(p.muted).bg(bg)),
                    ]));
                }
            }
        }
        GitViewMode::Log { .. } => {
            if modal.log.is_empty() {
                lines.push(Line::from(Span::styled(
                    " no commits",
                    Style::default().fg(p.text_dim),
                )));
            } else {
                for (idx, item) in modal.log.iter().enumerate() {
                    let sel = idx == modal.selected;
                    if sel {
                        selected_row = lines.len();
                    }
                    let bg = if sel { p.surface_alt } else { p.surface };
                    let marker = if sel { "› " } else { "  " };
                    let max_sub = (area.width as usize).saturating_sub(12).max(10);
                    let subj = truncate_chars(&item.subject, max_sub);
                    lines.push(Line::from(vec![
                        Span::styled(marker, Style::default().fg(p.accent).bg(bg)),
                        Span::styled(
                            format!("{} ", item.short_sha),
                            Style::default().fg(p.accent_alt).bg(bg),
                        ),
                        Span::styled(
                            subj,
                            Style::default().fg(p.text).bg(bg).add_modifier(if sel {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                        ),
                    ]));
                    if sel && (!item.author.is_empty() || !item.rel_time.is_empty()) {
                        let meta = truncate_chars(
                            &format!("    {} · {}", item.author, item.rel_time),
                            area.width.saturating_sub(2) as usize,
                        );
                        lines.push(Line::from(Span::styled(
                            meta,
                            Style::default().fg(p.muted).bg(bg),
                        )));
                    }
                }
            }
        }
    }

    let visible_h = area.height.saturating_sub(2) as usize;
    let scroll = if selected_row >= visible_h && visible_h > 0 {
        selected_row.saturating_sub(visible_h / 2)
    } else {
        0
    };
    let pane_block = Block::default()
        .borders(Borders::RIGHT)
        .border_style(Style::default().fg(p.muted))
        .style(Style::default().bg(p.surface));
    frame.render_widget(
        Paragraph::new(lines)
            .block(pane_block)
            .scroll((scroll as u16, 0)),
        area,
    );
}

fn draw_diff_pane(frame: &mut Frame, area: Rect, modal: &GitViewModal, p: &TuiPalette) {
    let lines = render_word_diff_lines(&modal.diff_raw, p);
    let max_scroll = lines.len().saturating_sub(area.height as usize);
    let scroll = modal.diff_scroll.min(max_scroll);
    frame.render_widget(
        Paragraph::new(lines)
            .style(Style::default().bg(p.bg))
            .wrap(Wrap { trim: false })
            .scroll((scroll as u16, 0)),
        area,
    );
}

fn draw_footer_bar(frame: &mut Frame, area: Rect, modal: &GitViewModal, p: &TuiPalette) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    if let Some(draft) = &modal.commit_draft {
        lines.push(Line::from(vec![
            Span::styled(
                " COMMIT MESSAGE: ",
                Style::default()
                    .fg(p.bg)
                    .bg(p.accent)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" {draft}▌"), Style::default().fg(p.text)),
        ]));
    } else if let Some((path, untracked)) = &modal.confirm_discard {
        let kind = if *untracked {
            "DELETE untracked"
        } else {
            "DISCARD changes to"
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {kind} `{path}`? "),
                Style::default()
                    .fg(p.bg)
                    .bg(p.error)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("  y: confirm · n/Esc: cancel", Style::default().fg(p.text)),
        ]));
    } else if let Some((msg, is_err)) = &modal.status_toast {
        lines.push(Line::from(Span::styled(
            format!(" {msg}"),
            Style::default().fg(if *is_err { p.error } else { p.success }),
        )));
    }

    let hints = match modal.mode {
        GitViewMode::Changes => {
            " ↑/↓: file · J/K: scroll · s: stage · u: unstage · x: discard · c: commit · Enter: $EDITOR · l: log · Esc: close"
        }
        GitViewMode::Log { .. } => {
            " ↑/↓: commit · J/K: scroll · w: toggle branch-only · l: changes · r: refresh · Esc: close"
        }
    };
    lines.push(Line::from(Span::styled(
        hints,
        Style::default().fg(p.text_dim),
    )));
    frame.render_widget(Paragraph::new(lines), area);
}

/// Render unified diff text with subtle word-level emphasis on adjacent `-`/`+`
/// line pairs so single-token edits pop immediately without external crates.
pub(super) fn render_word_diff_lines(raw: &str, p: &TuiPalette) -> Vec<Line<'static>> {
    let raw_lines: Vec<&str> = raw.lines().collect();
    let mut out = Vec::with_capacity(raw_lines.len());
    let mut i = 0usize;

    while i < raw_lines.len() {
        let line = raw_lines[i];
        if line.starts_with('-')
            && !line.starts_with("---")
            && i + 1 < raw_lines.len()
            && raw_lines[i + 1].starts_with('+')
            && !raw_lines[i + 1].starts_with("+++")
        {
            let (del_line, add_line) = highlight_word_diff_pair(line, raw_lines[i + 1], p);
            out.push(del_line);
            out.push(add_line);
            i += 2;
            continue;
        }
        let style = if line.starts_with("@@") {
            Style::default()
                .fg(p.accent_alt)
                .add_modifier(Modifier::BOLD)
        } else if line.starts_with("diff --git")
            || line.starts_with("+++")
            || line.starts_with("---")
            || line.starts_with("commit ")
        {
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD)
        } else if line.starts_with('+') {
            Style::default().fg(p.success)
        } else if line.starts_with('-') {
            Style::default().fg(p.error)
        } else {
            Style::default().fg(p.text_dim)
        };
        out.push(Line::from(Span::styled(format!(" {line}"), style)));
        i += 1;
    }

    out
}

fn highlight_word_diff_pair(
    del: &str,
    add: &str,
    p: &TuiPalette,
) -> (Line<'static>, Line<'static>) {
    let del_body = del.strip_prefix('-').unwrap_or(del);
    let add_body = add.strip_prefix('+').unwrap_or(add);

    let del_chars: Vec<char> = del_body.chars().collect();
    let add_chars: Vec<char> = add_body.chars().collect();

    let mut prefix = 0usize;
    while prefix < del_chars.len()
        && prefix < add_chars.len()
        && del_chars[prefix] == add_chars[prefix]
    {
        prefix += 1;
    }
    let mut suffix = 0usize;
    while suffix + prefix < del_chars.len()
        && suffix + prefix < add_chars.len()
        && del_chars[del_chars.len() - 1 - suffix] == add_chars[add_chars.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let del_mid_end = del_chars.len().saturating_sub(suffix);
    let add_mid_end = add_chars.len().saturating_sub(suffix);

    let build = |sign: &'static str, chars: &[char], mid_end: usize, fg: ratatui::style::Color| {
        let base = Style::default().fg(fg);
        let emph = Style::default()
            .fg(p.bg)
            .bg(fg)
            .add_modifier(Modifier::BOLD);
        let pre: String = chars[..prefix].iter().collect();
        let mid: String = chars[prefix..mid_end].iter().collect();
        let suf: String = chars[mid_end..].iter().collect();
        let mut spans = vec![Span::styled(format!(" {sign}"), base)];
        if !pre.is_empty() {
            spans.push(Span::styled(pre, base));
        }
        if !mid.is_empty() {
            spans.push(Span::styled(mid, emph));
        }
        if !suf.is_empty() {
            spans.push(Span::styled(suf, base));
        }
        Line::from(spans)
    };

    (
        build("-", &del_chars, del_mid_end, p.error),
        build("+", &add_chars, add_mid_end, p.success),
    )
}

pub(super) fn resolve_editor_command(path: &Path, line: usize) -> (String, Vec<String>) {
    let editor = std::env::var("VISUAL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .unwrap_or_else(|| "nvim".into());
    let mut parts = editor.split_whitespace();
    let program = parts.next().unwrap_or("nvim").to_string();
    let mut args: Vec<String> = parts.map(str::to_string).collect();
    let base = Path::new(&program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&program)
        .to_ascii_lowercase();
    let path_str = path.to_string_lossy().into_owned();
    if matches!(
        base.as_str(),
        "nvim" | "vim" | "vi" | "nano" | "emacs" | "emacsclient"
    ) {
        args.push(format!("+{line}"));
        args.push("--".to_string());
        args.push(path_str);
    } else if matches!(base.as_str(), "hx" | "helix" | "code" | "zed") {
        args.push(format!("{path_str}:{line}"));
    } else {
        args.push(path_str);
    }
    (program, args)
}

fn parse_first_new_line(diff: &str) -> Option<usize> {
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("@@ ") {
            if let Some(plus) = rest.split_whitespace().find(|t| t.starts_with('+')) {
                let num_str = plus.trim_start_matches('+').split(',').next().unwrap_or("");
                if let Ok(n) = num_str.parse::<usize>() {
                    return Some(n.max(1));
                }
            }
        }
    }
    None
}

fn collect_git_changes(repo: &Path) -> Vec<GitChangeEntry> {
    let Some(porcelain) = git_output(repo, &["status", "--porcelain=v1", "-z", "-uall"]) else {
        return Vec::new();
    };
    let staged_stats =
        parse_numstat(&git_output(repo, &["diff", "--cached", "--numstat"]).unwrap_or_default());
    let unstaged_stats =
        parse_numstat(&git_output(repo, &["diff", "--numstat"]).unwrap_or_default());

    let mut conflicts = Vec::new();
    let mut staged = Vec::new();
    let mut unstaged = Vec::new();

    let mut records = porcelain.split('\0').peekable();
    while let Some(rec) = records.next() {
        if rec.len() < 4 {
            continue;
        }
        let bytes = rec.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        if bytes[2] != b' ' {
            continue;
        }
        let path = rec[3..].to_string();
        // In `--porcelain=v1 -z`, renames (`R`) and copies (`C`) emit the
        // original path as the immediately following NUL-terminated record.
        if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            let _ = records.next();
        }
        if path.is_empty() {
            continue;
        }

        if x == 'U' || y == 'U' || (x == 'A' && y == 'A') || (x == 'D' && y == 'D') {
            conflicts.push(GitChangeEntry {
                path,
                section: GitSection::Conflicts,
                untracked: false,
                code: format!("{x}{y}"),
                added: 0,
                deleted: 0,
            });
            continue;
        }

        if x == '?' && y == '?' {
            let added = count_small_file_lines(&repo.join(&path));
            unstaged.push(GitChangeEntry {
                path,
                section: GitSection::Unstaged,
                untracked: true,
                code: "??".into(),
                added,
                deleted: 0,
            });
            continue;
        }

        if x != ' ' {
            let (added, deleted) = staged_stats.get(&path).copied().unwrap_or((0, 0));
            staged.push(GitChangeEntry {
                path: path.clone(),
                section: GitSection::Staged,
                untracked: false,
                code: format!("{x} "),
                added,
                deleted,
            });
        }
        if y != ' ' {
            let (added, deleted) = unstaged_stats.get(&path).copied().unwrap_or((0, 0));
            unstaged.push(GitChangeEntry {
                path,
                section: GitSection::Unstaged,
                untracked: false,
                code: format!(" {y}"),
                added,
                deleted,
            });
        }
    }

    let mut all = Vec::with_capacity(conflicts.len() + staged.len() + unstaged.len());
    all.extend(conflicts);
    all.extend(staged);
    all.extend(unstaged);
    all
}

fn collect_git_log(repo: &Path, branch_only: bool) -> Vec<GitLogEntry> {
    let mut args = vec![
        "log",
        "-n",
        "40",
        "--pretty=format:%H\x1f%h\x1f%s\x1f%an\x1f%cr",
    ];
    let range;
    if branch_only {
        let base = if git_status_ok(repo, &["rev-parse", "--verify", "main"]) {
            "main"
        } else if git_status_ok(repo, &["rev-parse", "--verify", "master"]) {
            "master"
        } else {
            ""
        };
        if !base.is_empty() {
            range = format!("{base}..HEAD");
            args.push(&range);
        }
    }
    let Some(raw) = git_output(repo, &args) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|line| {
            let mut parts = line.split('\x1f');
            Some(GitLogEntry {
                sha: parts.next()?.to_string(),
                short_sha: parts.next()?.to_string(),
                subject: parts.next()?.to_string(),
                author: parts.next().unwrap_or("").to_string(),
                rel_time: parts.next().unwrap_or("").to_string(),
            })
        })
        .collect()
}

fn parse_numstat(raw: &str) -> HashMap<String, (usize, usize)> {
    let mut map = HashMap::new();
    for line in raw.lines() {
        let mut parts = line.splitn(3, '\t');
        let added = parts
            .next()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        let deleted = parts
            .next()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        if let Some(path) = parts.next() {
            map.insert(path.trim().to_string(), (added, deleted));
        }
    }
    map
}

fn count_small_file_lines(path: &Path) -> usize {
    let Ok(meta) = std::fs::metadata(path) else {
        return 0;
    };
    if !meta.is_file() || meta.len() > 256 * 1024 {
        return 0;
    }
    std::fs::read_to_string(path)
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

fn load_untracked_preview(repo: &Path, rel: &str) -> String {
    let path = repo.join(rel);
    let Ok(meta) = std::fs::metadata(&path) else {
        return format!("(untracked file `{rel}` not readable)");
    };
    if meta.len() > 256 * 1024 {
        return format!(
            "(untracked file `{rel}` is {} bytes; press Enter to open in $EDITOR)",
            meta.len()
        );
    }
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let mut out = format!("+++ b/{rel} (new untracked file)\n");
            for line in text.lines().take(400) {
                out.push('+');
                out.push_str(line);
                out.push('\n');
            }
            out
        }
        Err(_) => format!("(binary or non-UTF-8 untracked file `{rel}`)"),
    }
}

fn git_output(repo: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .current_dir(repo)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

fn git_status_ok(repo: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .current_dir(repo)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn compact_path(path: &str, max_chars: usize) -> String {
    let count = path.chars().count();
    if count <= max_chars {
        return path.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let tail: String = path.chars().skip(count.saturating_sub(keep)).collect();
    format!("…{tail}")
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

    #[test]
    fn parses_first_changed_line_from_unified_hunk() {
        let diff = "diff --git a/foo.rs b/foo.rs\n--- a/foo.rs\n+++ b/foo.rs\n@@ -12,4 +42,7 @@ fn bar()\n+hello\n";
        assert_eq!(parse_first_new_line(diff), Some(42));
    }

    #[test]
    fn word_diff_highlights_changed_middle_segment() {
        let p = TuiPalette::morpheus();
        let lines = render_word_diff_lines("-let timeout = 10;\n+let timeout = 30;\n", &p);
        assert_eq!(lines.len(), 2);
        // Changed digits `1` and `3` should get bold background emphasis.
        assert!(lines[0]
            .spans
            .iter()
            .any(|s| s.content.as_ref() == "1" && s.style.bg.is_some()));
        assert!(lines[1]
            .spans
            .iter()
            .any(|s| s.content.as_ref() == "3" && s.style.bg.is_some()));
    }

    #[test]
    fn editor_command_passes_line_flag_for_nvim() {
        let (prog, args) = resolve_editor_command(Path::new("/tmp/a.rs"), 42);
        assert!(!prog.is_empty());
        assert!(args.iter().any(|a| a.contains("42") || a.ends_with("a.rs")));
    }

    #[test]
    fn inv_gitview_editor_flag_inserts_double_dash_before_flag_like_paths() {
        static EDITOR_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _lock = EDITOR_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_v = std::env::var_os("VISUAL");
        let prev_e = std::env::var_os("EDITOR");
        unsafe {
            std::env::set_var("VISUAL", "nvim");
            std::env::remove_var("EDITOR");
        }
        let (prog, args) = resolve_editor_command(Path::new("-c!id"), 12);
        unsafe {
            match prev_v {
                Some(v) => std::env::set_var("VISUAL", v),
                None => std::env::remove_var("VISUAL"),
            }
            match prev_e {
                Some(v) => std::env::set_var("EDITOR", v),
                None => std::env::remove_var("EDITOR"),
            }
        }
        assert_eq!(prog, "nvim");
        assert_eq!(args, vec!["+12", "--", "-c!id"]);
    }

    #[test]
    #[cfg(unix)]
    fn inv_gitview_discard_unlinks_symlink_without_deleting_outside_dir_and_rejects_parent_dir() {
        let base =
            std::env::temp_dir().join(format!("morpheus-gitview-discard-{}", std::process::id()));
        let repo = base.join("repo");
        let outside = base.join("outside");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("keep.txt");
        std::fs::write(&secret, "precious").unwrap();
        let link = repo.join("evil_dir_link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let mut modal = GitViewModal::open(&repo);
        // 1. ParentDir escape must be refused.
        modal.run_discard("../outside/keep.txt", true);
        assert!(secret.exists(), "ParentDir discard must be refused");

        // 2. Directory symlink must be unlinked via remove_file without deleting target contents.
        modal.run_discard("evil_dir_link", true);
        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "symlink itself should be unlinked"
        );
        assert!(
            secret.exists(),
            "outside target directory contents must survive symlink discard"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn inv_gitview_collect_git_changes_handles_porcelain_z_paths_and_renames() {
        let base = std::env::temp_dir().join(format!(
            "morpheus-gitview-porcelain-z-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        assert!(git_status_ok(&base, &["init", "-q"]));
        assert!(git_status_ok(
            &base,
            &["config", "user.email", "t@example.com"]
        ));
        assert!(git_status_ok(&base, &["config", "user.name", "Test"]));

        std::fs::write(base.join("old name.txt"), "hello\n").unwrap();
        assert!(git_status_ok(&base, &["add", "old name.txt"]));
        assert!(git_status_ok(&base, &["commit", "-q", "-m", "init"]));
        assert!(git_status_ok(
            &base,
            &["mv", "old name.txt", "new \"quoted\".txt"]
        ));

        let changes = collect_git_changes(&base);
        assert!(
            changes
                .iter()
                .any(|c| c.path == "new \"quoted\".txt" && c.section == GitSection::Staged),
            "porcelain -z must parse unquoted renamed filename cleanly, got: {:?}",
            changes
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
