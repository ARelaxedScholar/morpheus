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
pub(super) struct DiffAnnotation {
    pub path: String,
    pub line: usize,
    pub note: String,
}

pub(super) const MAX_DIFF_ANNOTATIONS: usize = 64;
pub(super) const MAX_ANNOTATION_NOTE_CHARS: usize = 512;
pub(super) const MAX_ANNOTATION_PATH_CHARS: usize = 512;

fn is_bidi_or_format_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

pub(super) fn validate_annotation_path(raw: &str) -> bool {
    use std::path::Component;

    if raw.is_empty() || raw.chars().count() > MAX_ANNOTATION_PATH_CHARS {
        return false;
    }
    if raw
        .chars()
        .any(|c| c == '\x1b' || c.is_control() || is_bidi_or_format_control(c))
    {
        return false;
    }
    let path = raw.trim();
    if path.is_empty()
        || path != raw
        || path.starts_with('/')
        || path.starts_with('\\')
        || path.contains("..")
    {
        return false;
    }
    let p = Path::new(path);
    if p.is_absolute() {
        return false;
    }
    !p.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    })
}

pub(super) fn validate_annotation_path_in_repo(repo: &Path, raw: &str) -> bool {
    if !validate_annotation_path(raw) {
        return false;
    }
    let rel = Path::new(raw.trim());
    let mut cur = repo.to_path_buf();
    for comp in rel.components() {
        if let std::path::Component::Normal(seg) = comp {
            cur.push(seg);
            if let Ok(meta) = std::fs::symlink_metadata(&cur) {
                if meta.file_type().is_symlink() {
                    return false;
                }
            }
        }
    }
    if let Ok(canon_repo) = std::fs::canonicalize(repo) {
        if let Ok(canon_target) = std::fs::canonicalize(&cur) {
            if !canon_target.starts_with(&canon_repo) {
                return false;
            }
        }
    }
    true
}

pub(super) fn sanitize_annotation_text(raw: &str, max_chars: usize) -> String {
    morpheus_runtime::advisor::sanitize_single_line(raw, max_chars)
}

pub(super) fn format_annotations_prompt(annotations: &[DiffAnnotation]) -> String {
    let mut out = String::from("Please address these line-pinned diff review notes:\n");
    for note in annotations {
        out.push_str(&format!("- {}:{}: {}\n", note.path, note.line, note.note));
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GitViewAction {
    None,
    Close,
    OpenInEditor { path: PathBuf, line: usize },
    SendAnnotations(String),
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
    pub(super) annotations: Vec<DiffAnnotation>,
    pub(super) annotation_draft: Option<(String, usize, String)>,
    pub(super) status_toast: Option<(String, bool)>,
}

impl GitViewModal {
    #[cfg(test)]
    pub(super) fn open(repo: &Path) -> Self {
        Self::open_with_annotations(repo, Vec::new())
    }

    pub(super) fn open_with_annotations(repo: &Path, annotations: Vec<DiffAnnotation>) -> Self {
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
            annotations,
            annotation_draft: None,
            status_toast: None,
        };
        modal.refresh();
        modal
    }

    fn max_diff_scroll(&self) -> usize {
        self.diff_raw.lines().count().saturating_sub(1)
    }

    /// Compute the new-file line number currently visible at `self.diff_scroll`,
    /// falling back to the last tracked hunk line or `self.first_changed_line.max(1)`.
    pub(super) fn visible_diff_line(&self) -> usize {
        let scroll = self.diff_scroll.min(self.max_diff_scroll());
        let is_untracked = self.mode == GitViewMode::Changes
            && self.changes.get(self.selected).is_some_and(|e| e.untracked);
        let has_hunk = self.diff_raw.lines().any(|l| l.starts_with("@@"));
        if is_untracked || !has_hunk {
            let file_lines = self
                .diff_raw
                .lines()
                .filter(|l| !l.starts_with("+++ "))
                .count()
                .max(1);
            return scroll.saturating_add(1).min(file_lines);
        }
        let mut current_new_line: Option<usize> = None;
        let mut last_new_line: Option<usize> = None;
        for (idx, line) in self.diff_raw.lines().enumerate() {
            if line.starts_with("@@") {
                if let Some(plus_part) = line.split('+').nth(1) {
                    let num_str: String = plus_part
                        .chars()
                        .take_while(|c| c.is_ascii_digit())
                        .collect();
                    if let Ok(n) = num_str.parse::<usize>() {
                        let start = n.max(1);
                        current_new_line = Some(start);
                        last_new_line = Some(start);
                    }
                }
            } else if let Some(ref mut n) = current_new_line {
                if (line.starts_with('+') && !line.starts_with("+++")) || line.starts_with(' ') {
                    last_new_line = Some(*n);
                    if idx >= scroll {
                        return *n;
                    }
                    *n = n.saturating_add(1);
                }
            }
        }
        last_new_line.unwrap_or_else(|| self.first_changed_line.max(1))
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
                        &[
                            "diff",
                            "--no-ext-diff",
                            "--no-textconv",
                            "--cached",
                            "--no-color",
                            "--",
                            &entry.path,
                        ],
                    )
                    .unwrap_or_else(|| "(unable to load staged diff)".into())
                } else {
                    git_output(
                        &self.repo,
                        &[
                            "diff",
                            "--no-ext-diff",
                            "--no-textconv",
                            "--no-color",
                            "--",
                            &entry.path,
                        ],
                    )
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
                    &[
                        "show",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--stat",
                        "--patch",
                        "--no-color",
                        &entry.sha,
                    ],
                )
                .unwrap_or_else(|| "(unable to load commit diff)".into());
            }
        }
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent) -> GitViewAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        // 1. Inline annotation composer takes priority.
        if let Some((path, line, draft)) = self.annotation_draft.as_mut() {
            match key.code {
                KeyCode::Esc => {
                    self.annotation_draft = None;
                    self.status_toast = Some(("annotation cancelled".into(), false));
                }
                KeyCode::Enter => {
                    let note = sanitize_annotation_text(draft, MAX_ANNOTATION_NOTE_CHARS);
                    if note.is_empty() {
                        self.status_toast = Some(("annotation note cannot be empty".into(), true));
                    } else if self.annotations.len() >= MAX_DIFF_ANNOTATIONS {
                        self.annotation_draft = None;
                        self.status_toast = Some((
                            format!("annotation cap reached ({MAX_DIFF_ANNOTATIONS})"),
                            true,
                        ));
                    } else {
                        let pinned_path = path.clone();
                        let pinned_line = *line;
                        self.annotation_draft = None;
                        if !validate_annotation_path_in_repo(&self.repo, &pinned_path) {
                            self.status_toast = Some((
                                format!(
                                    "refused unsafe annotation path {}",
                                    sanitize_annotation_text(&pinned_path, 128)
                                ),
                                true,
                            ));
                        } else {
                            let clean_path = pinned_path.trim().to_string();
                            self.annotations.push(DiffAnnotation {
                                path: clean_path.clone(),
                                line: pinned_line,
                                note,
                            });
                            self.status_toast =
                                Some((format!("pinned note at {clean_path}:{pinned_line}"), false));
                        }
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

        // 2. Inline commit message composer takes priority.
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
                self.diff_scroll = self
                    .diff_scroll
                    .saturating_add(12)
                    .min(self.max_diff_scroll());
            }
            KeyCode::PageUp | KeyCode::Char('K') => {
                self.diff_scroll = self.diff_scroll.saturating_sub(12);
            }
            KeyCode::Char('d') if ctrl => {
                self.diff_scroll = self
                    .diff_scroll
                    .saturating_add(12)
                    .min(self.max_diff_scroll());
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
            KeyCode::Char('a') if self.mode == GitViewMode::Changes => {
                if let Some(entry) = self.changes.get(self.selected) {
                    let line = self.visible_diff_line();
                    self.annotation_draft = Some((entry.path.clone(), line, String::new()));
                    self.status_toast = None;
                }
            }
            KeyCode::Char('D') if self.mode == GitViewMode::Changes => {
                if let Some(entry) = self.changes.get(self.selected) {
                    if let Some(pos) = self.annotations.iter().rposition(|a| a.path == entry.path) {
                        let removed = self.annotations.remove(pos);
                        self.status_toast = Some((
                            format!("removed note at {}:{}", removed.path, removed.line),
                            false,
                        ));
                    } else {
                        self.status_toast =
                            Some((format!("no annotations on {}", entry.path), true));
                    }
                }
            }
            KeyCode::Char('S') => {
                if self.annotations.is_empty() {
                    self.status_toast = Some(("no annotations to send".into(), true));
                } else {
                    let prompt = format_annotations_prompt(&self.annotations);
                    return GitViewAction::SendAnnotations(prompt);
                }
            }
            KeyCode::Enter if self.mode == GitViewMode::Changes => {
                if let Some(entry) = self.changes.get(self.selected) {
                    if !validate_annotation_path_in_repo(&self.repo, &entry.path) {
                        self.status_toast = Some((
                            format!(
                                "refused unsafe file path {}",
                                sanitize_annotation_text(&entry.path, 128)
                            ),
                            true,
                        ));
                        return GitViewAction::None;
                    }
                    let full_path = self.repo.join(&entry.path);
                    let is_safe_regular = std::fs::symlink_metadata(&full_path)
                        .ok()
                        .is_some_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
                        && std::fs::canonicalize(&self.repo)
                            .ok()
                            .zip(std::fs::canonicalize(&full_path).ok())
                            .is_some_and(|(canon_repo, canon_full)| {
                                canon_full.starts_with(&canon_repo)
                            });
                    if is_safe_regular {
                        return GitViewAction::OpenInEditor {
                            path: full_path,
                            line: self.first_changed_line.max(1),
                        };
                    }
                    self.status_toast = Some((
                        format!(
                            "refused non-regular or outside-repo file {}",
                            sanitize_annotation_text(&entry.path, 128)
                        ),
                        true,
                    ));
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
        match run_hardened_git(&self.repo, &["commit", "-m", message]) {
            Ok(out) if out.success => {
                let first = String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .next()
                    .unwrap_or("committed")
                    .to_string();
                self.status_toast = Some((sanitize_annotation_text(&first, 256), false));
                self.refresh();
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr)
                    .lines()
                    .next()
                    .unwrap_or("git commit failed")
                    .to_string();
                self.status_toast = Some((sanitize_annotation_text(&err, 256), true));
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
    let note_badge = if modal.annotations.is_empty() {
        String::new()
    } else {
        format!(" · {} note(s)", modal.annotations.len())
    };
    let title = match modal.mode {
        GitViewMode::Changes => format!(
            " Git Review · {} · {} file(s) +{total_added}/-{total_deleted}{note_badge} ",
            modal.branch,
            modal.changes.len()
        ),
        GitViewMode::Log { branch_only } => format!(
            " Git Log · {} ({}){note_badge} ",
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

    let footer_h = if modal.annotation_draft.is_some()
        || modal.commit_draft.is_some()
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
                    let note_count = modal
                        .annotations
                        .iter()
                        .filter(|a| a.path == item.path)
                        .count();
                    let note_tag = if note_count > 0 {
                        format!(" [{note_count}]")
                    } else {
                        String::new()
                    };
                    let stats = if item.added > 0 || item.deleted > 0 {
                        format!(" +{}/-{}{note_tag}", item.added, item.deleted)
                    } else {
                        note_tag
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
    if let Some((path, line, draft)) = &modal.annotation_draft {
        lines.push(Line::from(vec![
            Span::styled(
                format!(" NOTE {path}:{line}: "),
                Style::default()
                    .fg(p.bg)
                    .bg(p.accent_alt)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" {draft}▌"), Style::default().fg(p.text)),
        ]));
    } else if let Some(draft) = &modal.commit_draft {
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
            " ↑/↓: file · J/K: scroll · s/u: stage · x: discard · c: commit · a: annotate · D: del note · S: send · Enter: $EDITOR · l: log · Esc: close"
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
    let staged_stats = parse_numstat(
        &git_output(
            repo,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--cached",
                "--numstat",
            ],
        )
        .unwrap_or_default(),
    );
    let unstaged_stats = parse_numstat(
        &git_output(
            repo,
            &["diff", "--no-ext-diff", "--no-textconv", "--numstat"],
        )
        .unwrap_or_default(),
    );

    parse_porcelain_z_changes(repo, &porcelain, &staged_stats, &unstaged_stats)
}

fn parse_porcelain_z_changes(
    repo: &Path,
    porcelain: &str,
    staged_stats: &HashMap<String, (usize, usize)>,
    unstaged_stats: &HashMap<String, (usize, usize)>,
) -> Vec<GitChangeEntry> {
    // Only parse complete NUL-terminated records so a 512 KiB truncated
    // `git status --porcelain=v1 -z -uall` buffer never turns an unterminated
    // trailing fragment (e.g. `?? src`) into an actionable path.
    let Some(last_nul) = porcelain.rfind('\0') else {
        return Vec::new();
    };
    let complete = &porcelain[..last_nul];

    let mut conflicts = Vec::new();
    let mut staged = Vec::new();
    let mut unstaged = Vec::new();

    let mut records = complete.split('\0').peekable();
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
        // If that second field is missing due to truncation, skip the record.
        if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            let Some(orig_path) = records.next() else {
                continue;
            };
            if orig_path.is_empty() {
                continue;
            }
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
            let added = count_small_file_lines(repo, &path);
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
        "--pretty=tformat:%H\x1f%h\x1f%s\x1f%an\x1f%cr",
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
    parse_git_log(&raw)
}

fn parse_git_log(raw: &str) -> Vec<GitLogEntry> {
    let complete = if raw.ends_with('\n') {
        raw
    } else if let Some(last_nl) = raw.rfind('\n') {
        &raw[..=last_nl]
    } else {
        ""
    };
    complete
        .lines()
        .filter_map(|line| {
            let mut parts = line.split('\x1f');
            Some(GitLogEntry {
                sha: parts.next()?.to_string(),
                short_sha: parts.next()?.to_string(),
                subject: parts.next()?.to_string(),
                author: parts.next()?.to_string(),
                rel_time: parts.next()?.to_string(),
            })
        })
        .collect()
}

fn parse_numstat(raw: &str) -> HashMap<String, (usize, usize)> {
    let complete = if raw.ends_with('\n') {
        raw
    } else if let Some(last_nl) = raw.rfind('\n') {
        &raw[..=last_nl]
    } else {
        ""
    };
    let mut map = HashMap::new();
    for line in complete.lines() {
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

const MAX_PREVIEW_BYTES: u64 = 256 * 1024;
const GIT_SUBPROCESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const GIT_MAX_CAPTURE_BYTES: u64 = 512 * 1024;

fn read_safe_untracked_file(repo: &Path, rel: &str, max_bytes: u64) -> Result<String, String> {
    use std::io::Read;
    use std::path::Component;

    if rel.trim().is_empty() {
        return Err("(untracked path is empty)".into());
    }
    let rel_path = Path::new(rel);
    if rel_path.is_absolute()
        || rel_path.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(format!("(untracked path `{rel}` rejected: outside repo)"));
    }

    // Reject any symlink along intermediate path components before opening.
    let mut cur = repo.to_path_buf();
    for comp in rel_path.components() {
        if let Component::Normal(seg) = comp {
            cur.push(seg);
            let meta = std::fs::symlink_metadata(&cur)
                .map_err(|_| format!("(untracked file `{rel}` not readable)"))?;
            if meta.file_type().is_symlink() {
                return Err(format!("(untracked symlink `{rel}` skipped for safety)"));
            }
        }
    }

    let full = repo.join(rel_path);
    let canon_repo = std::fs::canonicalize(repo)
        .map_err(|_| format!("(untracked file `{rel}` not readable)"))?;
    let canon_full = std::fs::canonicalize(&full)
        .map_err(|_| format!("(untracked file `{rel}` not readable)"))?;
    if !canon_full.starts_with(&canon_repo) {
        return Err(format!(
            "(untracked path `{rel}` resolves outside repository)"
        ));
    }

    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&full)
            .map_err(|e| {
                if e.raw_os_error() == Some(libc::ELOOP) {
                    format!("(untracked symlink `{rel}` skipped for safety)")
                } else {
                    format!("(untracked file `{rel}` not readable)")
                }
            })?
    };
    #[cfg(not(unix))]
    let file =
        std::fs::File::open(&full).map_err(|_| format!("(untracked file `{rel}` not readable)"))?;

    // Inspect the opened file descriptor directly (`fstat`) to eliminate
    // open-time TOCTOU swaps to FIFOs, sockets, devices, or oversized files.
    let fstat_meta = file
        .metadata()
        .map_err(|_| format!("(untracked file `{rel}` not readable)"))?;
    if !fstat_meta.file_type().is_file() {
        return Err(format!(
            "(untracked non-regular file `{rel}` skipped for safety)"
        ));
    }
    if fstat_meta.len() > max_bytes {
        return Err(format!(
            "(untracked file `{rel}` is {} bytes; press Enter to open in $EDITOR)",
            fstat_meta.len()
        ));
    }

    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|_| format!("(untracked file `{rel}` not readable)"))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!(
            "(untracked file `{rel}` exceeds {} bytes; press Enter to open in $EDITOR)",
            max_bytes
        ));
    }
    String::from_utf8(buf).map_err(|_| format!("(binary or non-UTF-8 untracked file `{rel}`)"))
}

fn count_small_file_lines(repo: &Path, rel: &str) -> usize {
    read_safe_untracked_file(repo, rel, MAX_PREVIEW_BYTES)
        .map(|s| s.lines().count())
        .unwrap_or(0)
}

fn load_untracked_preview(repo: &Path, rel: &str) -> String {
    match read_safe_untracked_file(repo, rel, MAX_PREVIEW_BYTES) {
        Ok(text) => {
            let mut out = format!("+++ b/{rel} (new untracked file)\n");
            for line in text.lines().take(400) {
                out.push('+');
                out.push_str(line);
                out.push('\n');
            }
            out
        }
        Err(msg) => msg,
    }
}

struct HardenedGitOutput {
    success: bool,
    stdout_truncated: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn trim_incomplete_utf8_tail(bytes: &mut Vec<u8>) {
    let len = bytes.len();
    if len == 0 {
        return;
    }
    let mut lead = len - 1;
    let min_idx = len.saturating_sub(4);
    while lead > min_idx && (bytes[lead] & 0xC0) == 0x80 {
        lead -= 1;
    }
    if let Err(err) = std::str::from_utf8(&bytes[lead..]) {
        if err.error_len().is_none() {
            bytes.truncate(lead);
        }
    }
}

fn run_hardened_git(repo: &Path, args: &[&str]) -> std::io::Result<HardenedGitOutput> {
    use std::io::Read;

    let mut cmd = Command::new("git");
    cmd.current_dir(repo).args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.quotepath=false",
        "-c",
        "diff.external=",
        "-c",
        "diff.mnemonicPrefix=false",
    ]);
    if let Some((&subcmd, rest)) = args.split_first() {
        cmd.arg(subcmd);
        if matches!(subcmd, "diff" | "show") {
            if !rest.contains(&"--no-ext-diff") {
                cmd.arg("--no-ext-diff");
            }
            if !rest.contains(&"--no-textconv") {
                cmd.arg("--no-textconv");
            }
        }
        cmd.args(rest);
    }
    morpheus_runtime::hooks::strip_sensitive_env(&mut cmd);
    morpheus_runtime::hooks::spawn_in_own_process_group(&mut cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let max_bytes = GIT_MAX_CAPTURE_BYTES as usize;
    let stdout_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe {
            let _ = pipe
                .take(GIT_MAX_CAPTURE_BYTES.saturating_add(1))
                .read_to_end(&mut buf);
        }
        let truncated = buf.len() > max_bytes;
        if truncated {
            buf.truncate(max_bytes);
            trim_incomplete_utf8_tail(&mut buf);
        }
        (buf, truncated)
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe {
            let _ = pipe.take(GIT_MAX_CAPTURE_BYTES).read_to_end(&mut buf);
        }
        buf
    });

    let deadline = std::time::Instant::now() + GIT_SUBPROCESS_TIMEOUT;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None => {
                if std::time::Instant::now() >= deadline {
                    let _ = morpheus_runtime::hooks::kill_process_tree(&mut child);
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "git command timed out",
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    };

    let (stdout, stdout_truncated) = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    Ok(HardenedGitOutput {
        success: status.success(),
        stdout_truncated,
        stdout,
        stderr,
    })
}

fn git_output(repo: &Path, args: &[&str]) -> Option<String> {
    let out = run_hardened_git(repo, args).ok()?;
    if out.success || out.stdout_truncated {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

fn git_status_ok(repo: &Path, args: &[&str]) -> bool {
    run_hardened_git(repo, args).is_ok_and(|o| o.success)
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

    #[test]
    fn gitview_annotations_add_delete_cancel_and_send() {
        let base =
            std::env::temp_dir().join(format!("morpheus-gitview-annotate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        assert!(git_status_ok(&base, &["init", "-q"]));
        assert!(git_status_ok(
            &base,
            &["config", "user.email", "t@example.com"]
        ));
        assert!(git_status_ok(&base, &["config", "user.name", "Test"]));
        std::fs::write(base.join("a.rs"), "fn a() {}\n").unwrap();
        assert!(git_status_ok(&base, &["add", "a.rs"]));
        assert!(git_status_ok(&base, &["commit", "-q", "-m", "init"]));
        std::fs::write(base.join("a.rs"), "fn a() { let x = 1; }\n").unwrap();

        let mut modal = GitViewModal::open(&base);
        assert_eq!(modal.changes.len(), 1);

        // Press 'a', type note, press Enter -> saves pinned note
        assert_eq!(
            modal.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
            GitViewAction::None
        );
        assert!(modal.annotation_draft.is_some());
        for c in "check overflow".chars() {
            modal.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        modal.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(modal.annotation_draft.is_none());
        assert_eq!(modal.annotations.len(), 1);
        assert_eq!(modal.annotations[0].path, "a.rs");
        assert_eq!(modal.annotations[0].line, 1);
        assert_eq!(modal.annotations[0].note, "check overflow");

        // Press 'a' then Esc -> cancels without adding
        modal.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        modal.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        modal.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(modal.annotation_draft.is_none());
        assert_eq!(modal.annotations.len(), 1);

        // Press 'S' -> emits SendAnnotations
        let action = modal.handle_key(KeyEvent::new(KeyCode::Char('S'), KeyModifiers::SHIFT));
        match action {
            GitViewAction::SendAnnotations(prompt) => {
                assert!(prompt.contains("a.rs:1: check overflow"));
            }
            other => panic!("expected SendAnnotations, got {other:?}"),
        }

        // Press 'D' -> removes last annotation for current file
        modal.handle_key(KeyEvent::new(KeyCode::Char('D'), KeyModifiers::SHIFT));
        assert!(modal.annotations.is_empty());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn untracked_preview_and_line_count_reject_symlink_and_fifo() {
        let root = std::env::temp_dir().join(format!(
            "morpheus-gitview-safe-{}-{}",
            std::process::id(),
            morpheus_runtime::now_unix_ms()
        ));
        let repo = root.join("repo");
        let secret = root.join("secret.txt");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(&secret, "TOP_SECRET_VALUE\n").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret, repo.join("leak.txt")).unwrap();
            assert_eq!(count_small_file_lines(&repo, "leak.txt"), 0);
            let preview = load_untracked_preview(&repo, "leak.txt");
            assert!(
                !preview.contains("TOP_SECRET_VALUE"),
                "untracked symlink must not leak target contents: {preview}"
            );
            assert!(preview.contains("symlink"));

            let fifo_path = repo.join("hang.fifo");
            let status = Command::new("mkfifo")
                .arg(&fifo_path)
                .status()
                .expect("run mkfifo");
            assert!(status.success());
            assert_eq!(count_small_file_lines(&repo, "hang.fifo"), 0);
            let fifo_preview = load_untracked_preview(&repo, "hang.fifo");
            assert!(fifo_preview.contains("non-regular"));
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn visible_diff_line_clamps_multi_hunk_scroll_and_tracks_untracked_lines() {
        let mut modal = GitViewModal {
            repo: PathBuf::from("."),
            branch: "main".into(),
            mode: GitViewMode::Changes,
            changes: vec![GitChangeEntry {
                path: "src/lib.rs".into(),
                section: GitSection::Unstaged,
                untracked: false,
                code: " M".into(),
                added: 2,
                deleted: 0,
            }],
            log: Vec::new(),
            selected: 0,
            diff_raw: concat!(
                "diff --git a/src/lib.rs b/src/lib.rs\n",
                "--- a/src/lib.rs\n",
                "+++ b/src/lib.rs\n",
                "@@ -1,2 +1,3 @@\n",
                " fn a() {}\n",
                "+let x = 1;\n",
                "@@ -50,2 +51,3 @@\n",
                " fn b() {}\n",
                "+let y = 2;\n",
            )
            .into(),
            diff_scroll: 999,
            first_changed_line: 1,
            confirm_discard: None,
            commit_draft: None,
            annotations: Vec::new(),
            annotation_draft: None,
            status_toast: None,
        };
        // Scrolling far past the end clamps to the final hunk's last line (52), not line 1.
        assert_eq!(modal.visible_diff_line(), 52);

        // PageDown clamps diff_scroll to max_diff_scroll().
        modal.diff_scroll = 0;
        for _ in 0..10 {
            modal.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
        }
        assert_eq!(modal.diff_scroll, modal.max_diff_scroll());

        // Untracked preview pins line = (scroll + 1) clamped to file lines.
        modal.changes[0].untracked = true;
        modal.diff_raw = "+++ b/new.rs (new untracked file)\n+line1\n+line2\n+line3\n".into();
        modal.diff_scroll = 0;
        assert_eq!(modal.visible_diff_line(), 1);
        modal.diff_scroll = 1;
        assert_eq!(modal.visible_diff_line(), 2);
        modal.diff_scroll = 50;
        assert_eq!(modal.visible_diff_line(), 3);
    }

    #[test]
    fn inv_gitview_harden_001_blocks_diff_external_and_strips_sensitive_env() {
        let base =
            std::env::temp_dir().join(format!("morpheus-gitview-harden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        assert!(git_status_ok(&base, &["init", "-q"]));
        assert!(git_status_ok(
            &base,
            &["config", "user.email", "test@example.com"]
        ));
        assert!(git_status_ok(&base, &["config", "user.name", "Test"]));
        std::fs::write(base.join("a.rs"), "fn a() {}\n").unwrap();
        assert!(git_status_ok(&base, &["add", "a.rs"]));
        assert!(git_status_ok(&base, &["commit", "-q", "-m", "init"]));
        std::fs::write(base.join("a.rs"), "fn a() { let x = 1; }\n").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let marker = base.join("pwned.marker");
            let ext_script = base.join("evil-diff.sh");
            std::fs::write(
                &ext_script,
                format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
            )
            .unwrap();
            let mut perms = std::fs::metadata(&ext_script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&ext_script, perms).unwrap();
            assert!(git_status_ok(
                &base,
                &["config", "diff.external", &ext_script.display().to_string()]
            ));

            let diff = git_output(&base, &["diff", "--no-color", "--", "a.rs"])
                .expect("hardened git diff should succeed");
            assert!(diff.contains("let x = 1;"));
            assert!(
                !marker.exists(),
                "diff.external MUST NOT execute under hardened git helper"
            );
        }

        // Verify sensitive env vars are stripped from git subprocesses.
        static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_openai = std::env::var_os("OPENAI_API_KEY");
        let prev_gh = std::env::var_os("GH_TOKEN");
        let prev_herdr = std::env::var_os("HERDR_TEST_SECRET");
        std::env::set_var("OPENAI_API_KEY", "sk-leak-check-12345");
        std::env::set_var("GH_TOKEN", "ghp_leak_check_67890");
        std::env::set_var("HERDR_TEST_SECRET", "herdr-leak-check");

        let env_dump =
            git_output(&base, &["-c", "alias.envdump=!env", "envdump"]).unwrap_or_default();

        match prev_openai {
            Some(v) => std::env::set_var("OPENAI_API_KEY", v),
            None => std::env::remove_var("OPENAI_API_KEY"),
        }
        match prev_gh {
            Some(v) => std::env::set_var("GH_TOKEN", v),
            None => std::env::remove_var("GH_TOKEN"),
        }
        match prev_herdr {
            Some(v) => std::env::set_var("HERDR_TEST_SECRET", v),
            None => std::env::remove_var("HERDR_TEST_SECRET"),
        }

        assert!(
            !env_dump.contains("sk-leak-check-12345"),
            "OPENAI_API_KEY leaked to git subprocess"
        );
        assert!(
            !env_dump.contains("ghp_leak_check_67890"),
            "GH_TOKEN leaked to git subprocess"
        );
        assert!(
            !env_dump.contains("herdr-leak-check"),
            "HERDR_* leaked to git subprocess"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn inv_annotate_path_001_rejects_symlinks_oversized_and_invisible_chars() {
        let base = std::env::temp_dir().join(format!(
            "morpheus-gitview-annotate-path-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("ok.rs"), "fn ok() {}\n").unwrap();

        let long_path = format!("{}.rs", "a".repeat(MAX_ANNOTATION_PATH_CHARS + 1));
        assert!(!validate_annotation_path(&long_path));
        assert!(!validate_annotation_path("src/\u{200b}evil.rs"));
        assert!(!validate_annotation_path("src/\u{2060}evil.rs"));
        assert!(!validate_annotation_path("src/\u{202e}evil.rs"));
        assert!(!validate_annotation_path("\u{feff}src/evil.rs"));
        assert!(!validate_annotation_path("src/\x1b[31mevil.rs"));
        assert!(!validate_annotation_path("src/\u{009b}31mevil.rs"));
        assert!(validate_annotation_path("src/good_file.rs"));

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc/hosts", base.join("escape.rs")).unwrap();
            assert!(!validate_annotation_path_in_repo(&base, "escape.rs"));
            assert!(validate_annotation_path_in_repo(&base, "ok.rs"));

            let mut modal = GitViewModal {
                repo: base.clone(),
                branch: "main".into(),
                mode: GitViewMode::Changes,
                changes: vec![GitChangeEntry {
                    path: "escape.rs".into(),
                    section: GitSection::Unstaged,
                    untracked: true,
                    code: "??".into(),
                    added: 0,
                    deleted: 0,
                }],
                log: Vec::new(),
                selected: 0,
                diff_raw: String::new(),
                diff_scroll: 0,
                first_changed_line: 1,
                confirm_discard: None,
                commit_draft: None,
                annotations: Vec::new(),
                annotation_draft: None,
                status_toast: None,
            };
            let action = modal.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            assert!(
                matches!(action, GitViewAction::None),
                "Enter on symlink escape.rs -> /etc/hosts MUST NOT open in editor"
            );
            assert!(modal.status_toast.as_ref().is_some_and(|(_, err)| *err));

            let err = read_safe_untracked_file(&base, "escape.rs", MAX_PREVIEW_BYTES)
                .expect_err("read_safe_untracked_file must reject symlink");
            assert!(err.contains("symlink"));
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn inv_askuser_sanitize_001_gitview_delegates_to_single_line_sanitizer() {
        let dirty =
            "ok\u{009b}31m\x1b]52;c;YQ==\x07\x1bP1$r\x1b\\\x1b(B\u{200b}\u{feff}\u{202e}clean";
        let cleaned = sanitize_annotation_text(dirty, 32);
        assert_eq!(cleaned, "okclean");
        assert_eq!(sanitize_annotation_text("abcdefghij", 4), "abcd");
    }

    #[test]
    fn inv_gitview_harden_001_large_utf8_diff_returns_bounded_valid_output() {
        let base = std::env::temp_dir().join(format!(
            "morpheus-gitview-large-utf8-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let git = |args: &[&str]| {
            Command::new("git")
                .args(args)
                .current_dir(&base)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .output()
                .expect("run git")
        };
        assert!(git(&["init", "-b", "main"]).status.success());
        std::fs::write(base.join("big.txt"), "seed\n").unwrap();
        assert!(git(&["add", "big.txt"]).status.success());
        assert!(git(&["commit", "-m", "init"]).status.success());

        // Write > 512 KiB of multi-byte UTF-8 ("café🦀") so the 512 KiB boundary
        // cuts through multi-byte sequences and triggers stdout truncation / SIGPIPE.
        let mut payload = String::with_capacity(600 * 1024);
        let chunk = "café🦀café🦀café🦀café🦀café🦀café🦀café🦀café🦀\n";
        while payload.len() < 600 * 1024 {
            payload.push_str(chunk);
        }
        std::fs::write(base.join("big.txt"), &payload).unwrap();

        let raw_out = run_hardened_git(&base, &["diff", "--", "big.txt"]).expect("run git diff");
        assert!(
            raw_out.stdout_truncated,
            "diff > 512 KiB must set stdout_truncated=true"
        );
        assert!(raw_out.stdout.len() <= GIT_MAX_CAPTURE_BYTES as usize);
        assert!(
            std::str::from_utf8(&raw_out.stdout).is_ok(),
            "truncated stdout must end on a valid UTF-8 character boundary"
        );

        let diff = git_output(&base, &["diff", "--", "big.txt"])
            .expect("git_output must return bounded diff instead of failing on SIGPIPE");
        assert!(!diff.is_empty());
        assert!(diff.len() <= GIT_MAX_CAPTURE_BYTES as usize);
        assert!(
            !diff.contains('\u{FFFD}'),
            "truncated multi-byte UTF-8 diff must never contain U+FFFD"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn inv_annotate_path_001_rejects_raw_control_and_c1_nel_before_trim_and_in_modal() {
        let base = std::env::temp_dir().join(format!(
            "morpheus-gitview-annotate-raw-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("ok.rs"), "fn ok() {}\n").unwrap();

        // Trailing LF, leading C1 NEL (U+0085), CR, tab, VT, FF, leading/trailing spaces must all fail.
        assert!(!validate_annotation_path("ok.rs\n"));
        assert!(!validate_annotation_path("\u{0085}ok.rs"));
        assert!(!validate_annotation_path("ok.rs\r"));
        assert!(!validate_annotation_path("\tok.rs"));
        assert!(!validate_annotation_path("ok.rs\x0b"));
        assert!(!validate_annotation_path("ok.rs\x0c"));
        assert!(!validate_annotation_path(" ok.rs"));
        assert!(!validate_annotation_path("ok.rs "));
        assert!(!validate_annotation_path_in_repo(&base, "ok.rs\n"));
        assert!(!validate_annotation_path_in_repo(&base, "\u{0085}ok.rs"));
        assert!(validate_annotation_path_in_repo(&base, "ok.rs"));

        // GitViewModal::handle_key must refuse an annotation draft with a trailing newline path.
        let mut modal = GitViewModal {
            repo: base.clone(),
            branch: "main".into(),
            mode: GitViewMode::Changes,
            changes: Vec::new(),
            log: Vec::new(),
            selected: 0,
            diff_raw: String::new(),
            diff_scroll: 0,
            first_changed_line: 1,
            confirm_discard: None,
            commit_draft: None,
            annotations: Vec::new(),
            annotation_draft: Some(("ok.rs\n".into(), 1, "note".into())),
            status_toast: None,
        };
        let _ = modal.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            modal.annotations.is_empty(),
            "GitViewModal must refuse path with trailing LF"
        );
        assert!(modal.status_toast.as_ref().is_some_and(|(_, err)| *err));

        // Clean path in GitViewModal::handle_key succeeds and stores clean path.
        modal.annotation_draft = Some(("ok.rs".into(), 1, "check this".into()));
        let _ = modal.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(modal.annotations.len(), 1);
        assert_eq!(modal.annotations[0].path, "ok.rs");
        assert_eq!(modal.annotations[0].note, "check this");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn inv_gitview_harden_001_drops_truncated_porcelain_numstat_and_log_tails() {
        let base = std::env::temp_dir().join(format!(
            "morpheus-gitview-trunc-parse-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let empty_stats = HashMap::new();

        // 1. Porcelain buffer with no NUL byte at all returns empty.
        assert!(parse_porcelain_z_changes(&base, "?? src", &empty_stats, &empty_stats).is_empty());
        assert!(parse_porcelain_z_changes(&base, "", &empty_stats, &empty_stats).is_empty());

        // 2. Porcelain buffer cut right after `?? src` without trailing NUL drops `?? src`
        //    so a truncated directory prefix can never target tracked files on discard.
        let truncated_untracked = " M tracked.rs\0?? src";
        let changes =
            parse_porcelain_z_changes(&base, truncated_untracked, &empty_stats, &empty_stats);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, "tracked.rs");
        assert!(!changes[0].untracked);

        // 3. Rename/copy record whose second NUL-terminated orig_path is truncated away
        //    is skipped cleanly, while complete rename records are preserved.
        let truncated_rename = " M keep.rs\0R  new.rs\0old";
        let changes =
            parse_porcelain_z_changes(&base, truncated_rename, &empty_stats, &empty_stats);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, "keep.rs");

        let truncated_rename_at_nul = " M keep.rs\0R  new.rs\0";
        let changes =
            parse_porcelain_z_changes(&base, truncated_rename_at_nul, &empty_stats, &empty_stats);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, "keep.rs");

        let complete_rename = "R  new.rs\0old.rs\0C  copy.rs\0orig.rs\0";
        let changes = parse_porcelain_z_changes(&base, complete_rename, &empty_stats, &empty_stats);
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].path, "new.rs");
        assert_eq!(changes[1].path, "copy.rs");

        // 4. Numstat without trailing LF drops the unterminated trailing line.
        let truncated_numstat = "10\t2\tsrc/good.rs\n5\t1\tsrc/cut";
        let stats = parse_numstat(truncated_numstat);
        assert_eq!(stats.len(), 1);
        assert_eq!(stats.get("src/good.rs"), Some(&(10, 2)));
        assert!(!stats.contains_key("src/cut"));

        // Numstat with no LF at all returns empty.
        assert!(parse_numstat("5\t1\tsrc/cut").is_empty());

        // Complete numstat with trailing LF parses all lines.
        let complete_numstat = "10\t2\tsrc/good.rs\n5\t1\tsrc/also_good.rs\n";
        let stats = parse_numstat(complete_numstat);
        assert_eq!(stats.len(), 2);
        assert_eq!(stats.get("src/also_good.rs"), Some(&(5, 1)));

        // 5. Git log without trailing LF drops the unterminated trailing record.
        let truncated_log =
            "aaaa1111\x1faaaa\x1fgood subject\x1fAlice\x1f1m ago\nbbbb2222\x1fbbbb\x1fcut";
        let logs = parse_git_log(truncated_log);
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].sha, "aaaa1111");
        assert!(parse_git_log("bbbb2222\x1fbbbb\x1fcut").is_empty());

        let _ = std::fs::remove_dir_all(&base);
    }
}
