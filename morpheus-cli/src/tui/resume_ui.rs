//! Responsive split-pane `/resume` session picker renderer.
//!
//! Keeps presentation logic isolated from `tui/mod.rs` while sharing
//! `ResumePicker`, `SessionIndex`, `UiHitMap`, and `TuiPalette`.

use super::{
    set_cursor_in_bounds, str_display_width, ResumePicker, ResumeScope, SessionIndex, TuiPalette,
    UiHitMap, RESUME_SOURCES, SPINNER_FRAMES,
};
use crate::commands;
use morpheus_runtime::{strip_morpheus_wrappers, ResumableSession, SessionSource};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph},
    Frame,
};
use std::path::Path;

/// Compact relative age badge (`now`, `5m`, `3h`, `2d`, `3w`).
pub(super) fn format_relative_age(updated_unix_ms: u64, now_ms: u64) -> String {
    if updated_unix_ms == 0 {
        return String::new();
    }
    let delta_secs = now_ms.saturating_sub(updated_unix_ms) / 1_000;
    if delta_secs < 60 {
        "now".to_string()
    } else if delta_secs < 3_600 {
        format!("{}m", delta_secs / 60)
    } else if delta_secs < 86_400 {
        format!("{}h", delta_secs / 3_600)
    } else if delta_secs < 14 * 86_400 {
        format!("{}d", delta_secs / 86_400)
    } else {
        format!("{}w", delta_secs / (7 * 86_400))
    }
}

/// Clean right-truncation with `…` (respecting display columns, never middle-elision).
pub(super) fn truncate_right(input: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let cleaned = input.replace(['\n', '\r', '\t'], " ");
    let trimmed = cleaned.trim();
    if str_display_width(trimmed) <= max_cols {
        return trimmed.to_string();
    }
    if max_cols == 1 {
        return "…".to_string();
    }
    let budget = max_cols - 1;
    let mut out = String::new();
    let mut cols = 0usize;
    for ch in trimmed.chars() {
        let w = str_display_width(&ch.to_string());
        if cols + w > budget {
            break;
        }
        out.push(ch);
        cols += w;
    }
    let trimmed_end = out.trim_end();
    format!("{trimmed_end}…")
}

/// Shorten a workspace path for display (replace `$HOME` with `~`).
fn shorten_workspace_path(ws: &str) -> String {
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() && ws.starts_with(&home) {
            let rest = ws.strip_prefix(&home).unwrap_or("");
            if rest.is_empty() {
                return "~".to_string();
            }
            if rest.starts_with('/') {
                return format!("~{rest}");
            }
        }
    }
    ws.to_string()
}

/// Basename of a workspace path for compact row badges.
fn repo_basename(ws: &str) -> Option<&str> {
    Path::new(ws).file_name().and_then(|n| n.to_str())
}

/// Compact color-coded harness tag color.
fn source_color(source: &SessionSource, is_child: bool, p: &TuiPalette) -> Color {
    if is_child {
        return p.muted;
    }
    match source {
        SessionSource::MorpheusTab => p.accent,
        SessionSource::Agy => p.accent,
        SessionSource::Claude => p.warning,
        SessionSource::Codex => p.accent_alt,
        SessionSource::Omp | SessionSource::Pi => p.success,
        SessionSource::Reasonix => p.code_fg,
        SessionSource::Qwen => p.code_fg,
    }
}

/// Word-wrap plain text into at most `max_lines` lines fitting `max_cols`.
fn wrap_text_lines(text: &str, max_cols: usize, max_lines: usize) -> Vec<String> {
    if max_cols == 0 || max_lines == 0 {
        return Vec::new();
    }
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut cur_w = 0usize;
    let words: Vec<&str> = collapsed.split(' ').collect();
    for (idx, word) in words.iter().enumerate() {
        let word_w = str_display_width(word);
        if cur_w == 0 {
            if word_w <= max_cols {
                current.push_str(word);
                cur_w = word_w;
            } else {
                current = truncate_right(word, max_cols);
                cur_w = str_display_width(&current);
            }
        } else if cur_w + 1 + word_w <= max_cols {
            current.push(' ');
            current.push_str(word);
            cur_w += 1 + word_w;
        } else {
            if lines.len() + 1 >= max_lines {
                let remaining = words[idx..].join(" ");
                let combined = format!("{current} {remaining}");
                lines.push(truncate_right(&combined, max_cols));
                return lines;
            }
            lines.push(std::mem::take(&mut current));
            if word_w <= max_cols {
                current.push_str(word);
                cur_w = word_w;
            } else {
                current = truncate_right(word, max_cols);
                cur_w = str_display_width(&current);
            }
        }
    }
    if !current.is_empty() && lines.len() < max_lines {
        lines.push(current);
    }
    lines
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_resume_picker(
    frame: &mut Frame,
    area: Rect,
    picker: &mut ResumePicker,
    index: &SessionIndex,
    current_tab: &str,
    spin_tick: usize,
    p: &TuiPalette,
    hit: &mut UiHitMap,
) {
    let modal_w = area.width.saturating_sub(4).clamp(56, 152).min(area.width);
    let modal_h = area.height.saturating_sub(4).clamp(14, 38).min(area.height);
    let x = area.x + (area.width.saturating_sub(modal_w)) / 2;
    let y = area.y + (area.height.saturating_sub(modal_h)) / 2;
    let modal = Rect {
        x,
        y,
        width: modal_w,
        height: modal_h,
    };
    hit.modal_rect = Some(modal);

    frame.render_widget(Clear, modal);
    frame.render_widget(
        Block::default().style(Style::default().bg(p.surface)),
        modal,
    );

    let inner = Rect {
        x: modal.x + 2,
        y: modal.y + 1,
        width: modal.width.saturating_sub(4),
        height: modal.height.saturating_sub(2),
    };
    if inner.width == 0 || inner.height < 4 {
        return;
    }

    let has_footer = inner.height >= 6;
    let constraints = if has_footer {
        vec![
            Constraint::Length(1), // header + scope pill + harness pills
            Constraint::Length(1), // search input
            Constraint::Length(1), // thin status/divider line
            Constraint::Min(1),    // body (list or split list+preview)
            Constraint::Length(1), // footer legend
        ]
    } else {
        vec![
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ]
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);

    // Ensure filtered indices and cached scope/harness stats are fresh.
    picker.filtered_indices_cached(&index.sessions, index.version);
    let source_counts = picker.source_counts;
    let hidden_children = picker.hidden_children;

    // Row 0: Header — title, clickable scope pill, optional muted badge, source filter pills.
    let title_str = "◆ resume ";
    let scope_pill_text = match picker.scope {
        ResumeScope::ThisRepo if !picker.auto_broadened_empty_repo => {
            format!(" [this repo ({})] ", picker.repo_match_count)
        }
        ResumeScope::AllRepos => {
            format!(" [all repos ({})] ", picker.total_scope_count)
        }
        ResumeScope::ThisRepo => {
            format!(" [all repos ({})] ", picker.total_scope_count)
        }
    };
    let scope_is_repo = picker.scope == ResumeScope::ThisRepo && !picker.effective_all_repos;

    let mut cur_x = chunks[0].x;
    let max_x = chunks[0].x.saturating_add(chunks[0].width);
    let mut header_spans: Vec<Span<'static>> = Vec::new();

    header_spans.push(Span::styled(
        title_str,
        Style::default()
            .fg(p.accent)
            .bg(p.surface)
            .add_modifier(Modifier::BOLD),
    ));
    cur_x = cur_x.saturating_add(str_display_width(title_str) as u16);

    let scope_w = str_display_width(&scope_pill_text) as u16;
    if cur_x.saturating_add(scope_w) <= max_x {
        hit.modal_scope_pill = Some(Rect {
            x: cur_x,
            y: chunks[0].y,
            width: scope_w,
            height: 1,
        });
        header_spans.push(Span::styled(
            scope_pill_text,
            if scope_is_repo {
                Style::default()
                    .fg(p.bg)
                    .bg(p.accent_alt)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
                    .fg(p.text)
                    .bg(p.surface_alt)
                    .add_modifier(Modifier::BOLD)
            },
        ));
        cur_x = cur_x.saturating_add(scope_w);
    }

    // Muted contextual badge right after scope pill.
    let status_badge = if index.scanning {
        Some(" scanning… ".to_string())
    } else if picker.auto_broadened_empty_repo {
        Some(" 0 in this repo · showing all ".to_string())
    } else if picker.deep_incomplete {
        Some(" partial search ".to_string())
    } else if hidden_children > 0 {
        Some(format!(" {hidden_children} sub hidden "))
    } else {
        None
    };
    if let Some(badge) = status_badge {
        let bw = str_display_width(&badge) as u16;
        if cur_x.saturating_add(bw) <= max_x {
            header_spans.push(Span::styled(
                badge,
                Style::default().fg(p.muted).bg(p.surface),
            ));
            cur_x = cur_x.saturating_add(bw);
        }
    }

    // Spacing before harness pills.
    if cur_x.saturating_add(1) < max_x {
        header_spans.push(Span::styled(" ", Style::default().bg(p.surface)));
        cur_x = cur_x.saturating_add(1);
    }

    let all_str = if picker.source_filter.is_none() {
        " ALL "
    } else {
        " all "
    };
    let all_w = str_display_width(all_str) as u16;
    if cur_x.saturating_add(all_w) <= max_x {
        hit.modal_filter_pills.push((
            Rect {
                x: cur_x,
                y: chunks[0].y,
                width: all_w,
                height: 1,
            },
            None,
        ));
        header_spans.push(Span::styled(
            all_str,
            if picker.source_filter.is_none() {
                Style::default()
                    .fg(p.bg)
                    .bg(p.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(p.muted).bg(p.surface)
            },
        ));
        cur_x = cur_x.saturating_add(all_w);
    }

    for (idx, (_, label)) in RESUME_SOURCES.iter().enumerate() {
        let active = picker.source_filter == Some(idx);
        let count = source_counts.get(idx).copied().unwrap_or(0);
        if !active && count == 0 {
            continue;
        }
        let pill_text = format!(" {label} ");
        let pw = str_display_width(&pill_text) as u16;
        if cur_x.saturating_add(1).saturating_add(pw) > max_x {
            break;
        }
        cur_x = cur_x.saturating_add(1);
        hit.modal_filter_pills.push((
            Rect {
                x: cur_x,
                y: chunks[0].y,
                width: pw,
                height: 1,
            },
            Some(idx),
        ));
        cur_x = cur_x.saturating_add(pw);
        header_spans.push(Span::styled(" ", Style::default().bg(p.surface)));
        header_spans.push(Span::styled(
            pill_text,
            if active {
                Style::default()
                    .fg(p.bg)
                    .bg(p.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(p.text_dim).bg(p.surface)
            },
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(header_spans)), chunks[0]);

    // Row 1: Search bar
    hit.modal_search_inner = Some(chunks[1]);
    let search_line = Line::from(vec![
        Span::styled("▎ ", Style::default().fg(p.accent).bg(p.surface_alt)),
        if picker.query.is_empty() {
            Span::styled(
                truncate_right(
                    "search titles, prompts & transcripts (e.g. auth, repo:foo, harness:claude)",
                    chunks[1].width.saturating_sub(2) as usize,
                ),
                Style::default().fg(p.muted).bg(p.surface_alt),
            )
        } else {
            Span::styled(
                picker.query.clone(),
                Style::default().fg(p.text).bg(p.surface_alt),
            )
        },
    ]);
    frame.render_widget(
        Paragraph::new(search_line).style(Style::default().bg(p.surface_alt)),
        chunks[1],
    );

    // Row 2: Thin status/divider line
    let deep_running = picker.deep_search_running();
    let match_count = picker.cached_indices.len();
    let status_text = if deep_running {
        let spin = SPINNER_FRAMES[spin_tick % SPINNER_FRAMES.len()];
        format!("{spin} searching transcripts… ({match_count} matches)")
    } else if !picker.query.trim().is_empty() {
        format!("{match_count} matching session(s)")
    } else {
        format!("{match_count} session(s)")
    };
    let rule_w = chunks[2].width as usize;
    let status_w = str_display_width(&status_text);
    let rule_line = if rule_w > status_w + 3 {
        let dashes = "─".repeat(rule_w.saturating_sub(status_w + 1));
        Line::from(vec![
            Span::styled(status_text, Style::default().fg(p.muted).bg(p.surface)),
            Span::styled(
                format!(" {dashes}"),
                Style::default().fg(p.muted).bg(p.surface),
            ),
        ])
    } else {
        Line::from(Span::styled(
            truncate_right(&status_text, rule_w),
            Style::default().fg(p.muted).bg(p.surface),
        ))
    };
    frame.render_widget(Paragraph::new(rule_line), chunks[2]);

    // Row 3: Body (responsive split-pane on wide terminals >= 96, single-pane + bottom preview card on narrow)
    let body_area = chunks[3];
    let wide_split = inner.width >= 96;
    let (list_area, preview_area, compact_preview) = if wide_split {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(56),
                Constraint::Length(1),
                Constraint::Min(20),
            ])
            .split(body_area);
        // Draw crisp 1-col vertical divider.
        let divider_lines: Vec<Line<'static>> = (0..cols[1].height)
            .map(|_| {
                Line::from(Span::styled(
                    "│",
                    Style::default().fg(p.muted).bg(p.surface),
                ))
            })
            .collect();
        frame.render_widget(Paragraph::new(divider_lines), cols[1]);
        (cols[0], Some(cols[2]), false)
    } else if body_area.height >= 7 {
        let rows_split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(3),
                Constraint::Length(1),
                Constraint::Length(3),
            ])
            .split(body_area);
        let hrule = "─".repeat(rows_split[1].width as usize);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                hrule,
                Style::default().fg(p.muted).bg(p.surface),
            ))),
            rows_split[1],
        );
        (rows_split[0], Some(rows_split[2]), true)
    } else {
        (body_area, None, false)
    };

    // Determine 2-line vs 1-line row layout.
    let row_height: usize = if list_area.height >= 8 { 2 } else { 1 };
    let max_visible_items = (list_area.height as usize / row_height).max(1);
    let selected = picker.selected;
    let scroll_offset = if selected >= max_visible_items {
        selected + 1 - max_visible_items
    } else {
        0
    };
    hit.modal_list_area = Some(list_area);
    hit.modal_scroll_offset = scroll_offset;
    hit.modal_row_height = row_height as u16;

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let item_indices = &picker.cached_indices;
    let mut rows: Vec<Line<'static>> = Vec::new();
    if item_indices.is_empty() && index.scanning {
        let spin = SPINNER_FRAMES[spin_tick % SPINNER_FRAMES.len()];
        rows.push(Line::from(Span::styled(
            format!("  {spin} scanning Morpheus tabs & foreign sessions..."),
            Style::default().fg(p.accent).bg(p.surface),
        )));
    } else if item_indices.is_empty() && deep_running {
        let spin = SPINNER_FRAMES[spin_tick % SPINNER_FRAMES.len()];
        rows.push(Line::from(Span::styled(
            format!("  {spin} reading conversation contents..."),
            Style::default().fg(p.accent).bg(p.surface),
        )));
    } else if item_indices.is_empty() {
        let empty_msg = if picker.scope == ResumeScope::ThisRepo && picker.scope_explicit {
            "  no sessions in this repo · press Ctrl+R for all repos"
        } else {
            "  no matching sessions found"
        };
        rows.push(Line::from(Span::styled(
            truncate_right(empty_msg, list_area.width as usize),
            Style::default().fg(p.muted).bg(p.surface),
        )));
    } else {
        let list_w = list_area.width as usize;
        for (rel_idx, &sess_idx) in item_indices
            .iter()
            .skip(scroll_offset)
            .take(max_visible_items)
            .enumerate()
        {
            let Some(item) = index.sessions.get(sess_idx) else {
                continue;
            };
            let abs_idx = scroll_offset + rel_idx;
            let is_sel = abs_idx == selected;
            let is_cur = item.source == SessionSource::MorpheusTab && item.id == current_tab;
            let row_bg = if is_sel { p.surface_alt } else { p.surface };
            let prefix = if is_sel {
                "▸ "
            } else if is_cur {
                "● "
            } else {
                "  "
            };
            let src_color = source_color(&item.source, item.is_child, p);
            let short_prefix = match item.source {
                SessionSource::Qwen => "qwen",
                _ => item.source.prefix(),
            };
            let harness_tag = format!("{short_prefix:<8}");

            // Right-aligned metadata: ✓ (if verified_marks > 0), turns (e.g. 14t), relative age
            let mut right_parts: Vec<String> = Vec::new();
            if item.verified_marks > 0 {
                right_parts.push("✓".to_string());
            }
            if item.turns > 0 {
                right_parts.push(format!("{}t", item.turns));
            }
            let age = format_relative_age(item.updated_unix_ms, now_ms);
            if !age.is_empty() {
                right_parts.push(age);
            }
            let right_meta = if right_parts.is_empty() {
                String::new()
            } else {
                format!(" {}", right_parts.join(" "))
            };
            let right_w = str_display_width(&right_meta);

            let left_fixed = 2 + str_display_width(&harness_tag) + 1;
            let title_budget = list_w.saturating_sub(left_fixed + right_w + 1);
            let raw_title = if !item.title.trim().is_empty() {
                item.title.as_str()
            } else if !item.opening_prompt.trim().is_empty() {
                item.opening_prompt.as_str()
            } else {
                item.id.as_str()
            };
            let title_text = truncate_right(raw_title, title_budget);
            let title_w = str_display_width(&title_text);
            let pad_w = list_w.saturating_sub(left_fixed + title_w + right_w);

            let mut line1_spans = vec![
                Span::styled(
                    prefix,
                    Style::default()
                        .fg(if is_sel || is_cur { p.accent } else { p.muted })
                        .bg(row_bg),
                ),
                Span::styled(
                    harness_tag,
                    Style::default()
                        .fg(src_color)
                        .bg(row_bg)
                        .add_modifier(if is_sel {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
                Span::styled(" ", Style::default().bg(row_bg)),
                Span::styled(
                    title_text,
                    Style::default()
                        .fg(if is_sel {
                            p.text
                        } else if item.is_child {
                            p.muted
                        } else {
                            p.text_dim
                        })
                        .bg(row_bg)
                        .add_modifier(if is_sel {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
            ];
            if pad_w > 0 {
                line1_spans.push(Span::styled(" ".repeat(pad_w), Style::default().bg(row_bg)));
            }
            if !right_meta.is_empty() {
                line1_spans.push(Span::styled(
                    right_meta,
                    Style::default()
                        .fg(if item.verified_marks > 0 {
                            p.success
                        } else {
                            p.muted
                        })
                        .bg(row_bg),
                ));
            }
            rows.push(Line::from(line1_spans));

            // Line 2 (dimmed, indented) when row_height == 2.
            if row_height >= 2 {
                let snippet_opt = picker
                    .deep_input_current()
                    .then(|| picker.deep_snippets.get(&item.path))
                    .flatten()
                    .map(|(_, s)| s.as_str())
                    .filter(|s| !s.trim().is_empty());

                let id_badge = if item.is_child {
                    format!("[sub] {}", item.full_label())
                } else {
                    item.full_label()
                };
                let short_id = truncate_right(&id_badge, 32);
                let sub_budget = list_w.saturating_sub(3);

                let sub_line = if let Some(snippet) = snippet_opt {
                    let combined = format!("{short_id} · ↳ {snippet}");
                    let s = truncate_right(&combined, sub_budget);
                    let pad2 = list_w.saturating_sub(3 + str_display_width(&s));
                    let mut spans2 = vec![
                        Span::styled("   ", Style::default().bg(row_bg)),
                        Span::styled(
                            s,
                            Style::default()
                                .fg(if is_sel { p.accent_alt } else { p.muted })
                                .bg(row_bg),
                        ),
                    ];
                    if pad2 > 0 {
                        spans2.push(Span::styled(" ".repeat(pad2), Style::default().bg(row_bg)));
                    }
                    Line::from(spans2)
                } else {
                    let mut parts: Vec<String> = vec![short_id];
                    if let Some(ws) = item.workspace.as_deref() {
                        let show_repo_badge =
                            picker.effective_all_repos || !picker.session_in_workspace(item);
                        if show_repo_badge {
                            if let Some(base) = repo_basename(ws) {
                                parts.push(format!("[{base}]"));
                            }
                        }
                    }
                    if item.is_child {
                        if let Some(lineage) = item.lineage.as_deref() {
                            parts.push(commands::lineage_label(lineage));
                        }
                    } else if !item.latest_prompt.trim().is_empty()
                        && item.latest_prompt.trim() != item.title.trim()
                    {
                        parts.push(item.latest_prompt.trim().to_string());
                    }
                    let joined = truncate_right(&parts.join(" · "), sub_budget);
                    let pad2 = list_w.saturating_sub(3 + str_display_width(&joined));
                    let mut spans2 = vec![
                        Span::styled("   ", Style::default().bg(row_bg)),
                        Span::styled(joined, Style::default().fg(p.muted).bg(row_bg)),
                    ];
                    if pad2 > 0 {
                        spans2.push(Span::styled(" ".repeat(pad2), Style::default().bg(row_bg)));
                    }
                    Line::from(spans2)
                };
                rows.push(sub_line);
            }
        }
    }
    frame.render_widget(Paragraph::new(rows), list_area);

    // Render Preview Pane or compact 3-line bottom preview card.
    if let Some(pv_area) = preview_area {
        let highlighted = picker
            .cached_indices
            .get(selected)
            .and_then(|&idx| index.sessions.get(idx));
        if compact_preview {
            draw_compact_preview(frame, pv_area, highlighted, picker, now_ms, p);
        } else {
            draw_wide_preview_pane(frame, pv_area, highlighted, picker, now_ms, p);
        }
    }

    // Row 4: Footer legend
    if has_footer {
        let legend =
            "↑↓/PgUp/PgDn move · Enter resume · Ctrl+R repo/all · Tab harness · Ctrl+T subs · Esc close";
        let footer = Line::from(Span::styled(
            truncate_right(legend, chunks[4].width as usize),
            Style::default().fg(p.muted).bg(p.surface),
        ));
        frame.render_widget(Paragraph::new(footer), chunks[4]);
    }

    let safe_cursor = picker.cursor.min(picker.query.len());
    let cursor_cols = str_display_width(&picker.query[..safe_cursor]) as u16;
    let cx = chunks[1].x.saturating_add(2).saturating_add(cursor_cols);
    set_cursor_in_bounds(frame, chunks[1], cx, chunks[1].y);
}

fn draw_wide_preview_pane(
    frame: &mut Frame,
    area: Rect,
    session: Option<&ResumableSession>,
    picker: &ResumePicker,
    now_ms: u64,
    p: &TuiPalette,
) {
    if area.width < 4 || area.height == 0 {
        return;
    }
    let pad_area = Rect {
        x: area.x.saturating_add(1),
        y: area.y,
        width: area.width.saturating_sub(1),
        height: area.height,
    };
    let w = pad_area.width as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let Some(sess) = session else {
        lines.push(Line::from(Span::styled(
            "Select a session to preview",
            Style::default().fg(p.muted).bg(p.surface),
        )));
        frame.render_widget(Paragraph::new(lines), pad_area);
        return;
    };

    // Header: full label
    let src_color = source_color(&sess.source, sess.is_child, p);
    lines.push(Line::from(Span::styled(
        truncate_right(&sess.full_label(), w),
        Style::default()
            .fg(src_color)
            .bg(p.surface)
            .add_modifier(Modifier::BOLD),
    )));

    // Workspace path
    if let Some(ws) = sess.workspace.as_deref() {
        let short_ws = shorten_workspace_path(ws);
        lines.push(Line::from(Span::styled(
            truncate_right(&short_ws, w),
            Style::default().fg(p.muted).bg(p.surface),
        )));
    }

    // Metadata strip: age · turns · verified marks
    let mut meta = Vec::new();
    let age = format_relative_age(sess.updated_unix_ms, now_ms);
    if !age.is_empty() {
        meta.push(age);
    }
    if sess.turns > 0 {
        meta.push(format!("{} turns", sess.turns));
    }
    if sess.verified_marks > 0 {
        meta.push(format!("✓ {} marks", sess.verified_marks));
    }
    if sess.is_child {
        if let Some(lineage) = sess.lineage.as_deref() {
            meta.push(format!("sub · {}", commands::lineage_label(lineage)));
        } else {
            meta.push("sub-agent".to_string());
        }
    }
    if !meta.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate_right(&meta.join(" · "), w),
            Style::default().fg(p.text_dim).bg(p.surface),
        )));
    }

    lines.push(Line::from(Span::styled(
        "─".repeat(w.min(48)),
        Style::default().fg(p.muted).bg(p.surface),
    )));

    // Active FTS5 match snippet (if present)
    if picker.deep_input_current() {
        if let Some((_, snippet)) = picker.deep_snippets.get(&sess.path) {
            if !snippet.trim().is_empty() {
                lines.push(Line::from(Span::styled(
                    "match",
                    Style::default()
                        .fg(p.accent)
                        .bg(p.surface)
                        .add_modifier(Modifier::BOLD),
                )));
                for wl in wrap_text_lines(snippet, w, 3) {
                    lines.push(Line::from(Span::styled(
                        wl,
                        Style::default().fg(p.text).bg(p.surface),
                    )));
                }
                lines.push(Line::from(Span::styled("", Style::default().bg(p.surface))));
            }
        }
    }

    // Cached off-thread preview (falls back seamlessly to ResumableSession metadata).
    // Keep `sess.opening_prompt` (already stripped of Morpheus wrappers from the
    // true opening turn) instead of letting the 12-message tail preview overwrite it.
    let cached = picker.cached_preview(sess);
    let opening_owned = if !sess.opening_prompt.trim().is_empty() {
        Some(sess.opening_prompt.clone())
    } else if let Some(u) = cached
        .and_then(|c| c.opening_user.as_deref())
        .map(strip_morpheus_wrappers)
        .filter(|s| !s.trim().is_empty())
    {
        Some(u)
    } else if !sess.title.trim().is_empty() {
        Some(sess.title.clone())
    } else {
        None
    };
    let opening = opening_owned.as_deref();

    if let Some(ask) = opening {
        lines.push(Line::from(Span::styled(
            "opening ask",
            Style::default()
                .fg(p.accent_alt)
                .bg(p.surface)
                .add_modifier(Modifier::BOLD),
        )));
        for wl in wrap_text_lines(ask, w, 4) {
            lines.push(Line::from(Span::styled(
                wl,
                Style::default().fg(p.text).bg(p.surface),
            )));
        }
    }

    let latest_u_owned = cached
        .and_then(|c| c.latest_user.as_deref())
        .map(strip_morpheus_wrappers)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| (!sess.latest_prompt.trim().is_empty()).then(|| sess.latest_prompt.clone()));
    let latest_u = latest_u_owned.as_deref();
    let show_latest_u = latest_u.is_some_and(|lu| opening.is_none_or(|op| lu.trim() != op.trim()));

    if show_latest_u {
        if let Some(lu) = latest_u {
            lines.push(Line::from(Span::styled("", Style::default().bg(p.surface))));
            lines.push(Line::from(Span::styled(
                "latest user",
                Style::default()
                    .fg(p.accent_alt)
                    .bg(p.surface)
                    .add_modifier(Modifier::BOLD),
            )));
            for wl in wrap_text_lines(lu, w, 4) {
                lines.push(Line::from(Span::styled(
                    wl,
                    Style::default().fg(p.text).bg(p.surface),
                )));
            }
        }
    }

    if let Some(la) = cached
        .and_then(|c| c.latest_assistant.as_deref())
        .filter(|s| !s.trim().is_empty())
    {
        let remaining = (pad_area.height as usize).saturating_sub(lines.len() + 2);
        if remaining > 0 {
            lines.push(Line::from(Span::styled("", Style::default().bg(p.surface))));
            lines.push(Line::from(Span::styled(
                "latest assistant",
                Style::default()
                    .fg(p.success)
                    .bg(p.surface)
                    .add_modifier(Modifier::BOLD),
            )));
            for wl in wrap_text_lines(la, w, remaining.min(6)) {
                lines.push(Line::from(Span::styled(
                    wl,
                    Style::default().fg(p.text_dim).bg(p.surface),
                )));
            }
        }
    }

    lines.truncate(pad_area.height as usize);
    frame.render_widget(Paragraph::new(lines), pad_area);
}

fn draw_compact_preview(
    frame: &mut Frame,
    area: Rect,
    session: Option<&ResumableSession>,
    picker: &ResumePicker,
    now_ms: u64,
    p: &TuiPalette,
) {
    if area.width < 4 || area.height == 0 {
        return;
    }
    let w = area.width as usize;
    let Some(sess) = session else {
        return;
    };
    let mut lines: Vec<Line<'static>> = Vec::new();
    let age = format_relative_age(sess.updated_unix_ms, now_ms);
    let ws = sess
        .workspace
        .as_deref()
        .map(shorten_workspace_path)
        .unwrap_or_default();
    let mut header = sess.full_label();
    if !ws.is_empty() {
        header.push_str(&format!(" · {ws}"));
    }
    if !age.is_empty() {
        header.push_str(&format!(" · {age}"));
    }
    lines.push(Line::from(Span::styled(
        truncate_right(&header, w),
        Style::default()
            .fg(source_color(&sess.source, sess.is_child, p))
            .bg(p.surface)
            .add_modifier(Modifier::BOLD),
    )));

    let cached = picker.cached_preview(sess);
    let line2_text = if picker.deep_input_current() {
        picker
            .deep_snippets
            .get(&sess.path)
            .map(|(_, s)| format!("match: {s}"))
    } else {
        None
    }
    .or_else(|| {
        (!sess.opening_prompt.trim().is_empty()).then(|| format!("ask: {}", sess.opening_prompt))
    })
    .or_else(|| {
        cached
            .and_then(|c| c.opening_user.as_deref())
            .map(strip_morpheus_wrappers)
            .filter(|s| !s.trim().is_empty())
            .map(|s| format!("ask: {s}"))
    })
    .unwrap_or_else(|| sess.title.clone());
    lines.push(Line::from(Span::styled(
        truncate_right(&line2_text, w),
        Style::default().fg(p.text).bg(p.surface),
    )));

    if let Some(la) = cached
        .and_then(|c| c.latest_assistant.as_deref())
        .filter(|s| !s.trim().is_empty())
    {
        lines.push(Line::from(Span::styled(
            truncate_right(&format!("reply: {la}"), w),
            Style::default().fg(p.text_dim).bg(p.surface),
        )));
    } else if !sess.latest_prompt.trim().is_empty()
        && sess.latest_prompt.trim() != sess.opening_prompt.trim()
    {
        lines.push(Line::from(Span::styled(
            truncate_right(&format!("latest: {}", sess.latest_prompt), w),
            Style::default().fg(p.text_dim).bg(p.surface),
        )));
    }

    lines.truncate(area.height as usize);
    frame.render_widget(Paragraph::new(lines), area);
}
