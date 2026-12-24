//! Welcome screen & first-run Absorption Receipt renderer.
//!
//! Renders the 4D pentachoron emblem (spinning at 60 FPS while in frame)
//! followed by a live, cached, read-only Absorption Receipt computed once at
//! TUI startup without modifying any user or workspace configs.

use super::emblem::render_3d_morpheus_emblem;
use super::{normalize_display_lines, wrapped_line_count};
use crate::tui_theme::TuiPalette;
use morpheus_runtime::{all_harness_specs, ProjectInstruction};
use ratatui::layout::Alignment;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::ffi::OsStr;
use std::path::Path;

/// Canonical display order for harnesses detected on `PATH`.
const HARNESS_DISPLAY_ORDER: &[&str] = &[
    "claude", "codex", "agy", "opencode", "pi", "ollama", "gemini", "aider",
];

/// Read-only startup snapshot of everything Morpheus absorbed from the local
/// machine and workspace without editing any configs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct AbsorptionReceipt {
    /// Elapsed wall-clock time (in milliseconds) for the startup absorption pass.
    pub elapsed_ms: u64,
    /// Harnesses detected on `PATH` / ready (e.g. `claude`, `codex`, `agy`, `ollama`).
    pub harnesses: Vec<String>,
    /// Total discovered rules (workspace + global).
    pub rules_total: usize,
    /// Workspace and ancestor rules count.
    pub rules_workspace: usize,
    /// Global user rules count.
    pub rules_global: usize,
    /// Concise representative rule labels (e.g. `AGENTS.md`, `CLAUDE.md`, `global`).
    pub rule_labels: Vec<String>,
    /// Total discovered cross-harness skills count.
    pub skills_count: usize,
    /// Total discovered MCP servers count.
    pub mcp_servers_count: usize,
    /// Cached / discovered searchable sessions count once available without blocking.
    pub sessions_count: Option<usize>,
}

impl AbsorptionReceipt {
    /// Build a receipt from already-discovered read-only startup data.
    pub(super) fn from_discovered(
        elapsed_ms: u64,
        harnesses: Vec<String>,
        instructions: &[ProjectInstruction],
        skills_count: usize,
        mcp_servers_count: usize,
        sessions_count: Option<usize>,
    ) -> Self {
        let mut rules_workspace = 0usize;
        let mut rules_global = 0usize;
        let mut rule_labels: Vec<String> = Vec::new();

        for instr in instructions {
            if instr.is_global {
                rules_global += 1;
            } else {
                rules_workspace += 1;
                if rule_labels.len() < 2 {
                    let basename = Path::new(&instr.relative_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or(&instr.relative_path);
                    if !basename.is_empty() && !rule_labels.iter().any(|l| l == basename) {
                        rule_labels.push(basename.to_string());
                    }
                }
            }
        }
        if rules_global > 0 && !rule_labels.iter().any(|l| l == "global") {
            rule_labels.push("global".to_string());
        }

        Self {
            elapsed_ms,
            harnesses,
            rules_total: instructions.len(),
            rules_workspace,
            rules_global,
            rule_labels,
            skills_count,
            mcp_servers_count,
            sessions_count,
        }
    }
}

/// Detect coding harnesses (and local Ollama) available on `PATH` without
/// spawning any subprocesses or touching any config files.
pub(super) fn detect_ready_harnesses() -> Vec<String> {
    let path_var = std::env::var_os("PATH");
    let ollama_host_set = std::env::var("OLLAMA_HOST")
        .ok()
        .is_some_and(|v| !v.trim().is_empty());
    detect_ready_harnesses_in_path(path_var.as_deref(), ollama_host_set)
}

/// Hermetic `PATH` scanner for ready harnesses.
pub(super) fn detect_ready_harnesses_in_path(
    path_var: Option<&OsStr>,
    ollama_host_set: bool,
) -> Vec<String> {
    let path_dirs: Vec<std::path::PathBuf> = path_var
        .map(|raw| std::env::split_paths(raw).collect())
        .unwrap_or_default();

    let mut found: Vec<String> = Vec::new();
    for spec in all_harness_specs() {
        if spec.name == "hashmal-py" || spec.name == "morpheus" {
            continue;
        }
        let Some(cli) = spec.cli else {
            continue;
        };
        if executable_in_dirs(cli.program, &path_dirs) && !found.iter().any(|h| h == spec.name) {
            found.push(spec.name.to_string());
        }
    }

    if (ollama_host_set || executable_in_dirs("ollama", &path_dirs))
        && !found.iter().any(|h| h == "ollama")
    {
        found.push("ollama".to_string());
    }

    found.sort_by(|a, b| {
        let pos_a = HARNESS_DISPLAY_ORDER
            .iter()
            .position(|&name| name == a)
            .unwrap_or(usize::MAX);
        let pos_b = HARNESS_DISPLAY_ORDER
            .iter()
            .position(|&name| name == b)
            .unwrap_or(usize::MAX);
        pos_a.cmp(&pos_b).then_with(|| a.cmp(b))
    });
    found
}

fn executable_in_dirs(program: &str, dirs: &[std::path::PathBuf]) -> bool {
    let p = Path::new(program);
    if p.components().count() > 1 {
        return is_executable_file(p);
    }
    for dir in dirs {
        if is_executable_file(&dir.join(program)) {
            return true;
        }
        #[cfg(windows)]
        {
            for ext in ["exe", "cmd", "bat"] {
                if is_executable_file(&dir.join(format!("{program}.{ext}"))) {
                    return true;
                }
            }
        }
    }
    false
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Rows the pentachoron emblem occupies inside a viewport of `height` rows.
/// Mirrors the row clamp in [`render_3d_morpheus_emblem`] so the scroll code
/// can tell whether the emblem is in frame without running the 4D projection.
pub(super) fn welcome_emblem_rows(height: u16) -> usize {
    (height.saturating_sub(11) as usize)
        .clamp(14, 28)
        .min(height as usize)
}

fn format_rules_summary(receipt: &AbsorptionReceipt, compact: bool) -> String {
    let noun = if receipt.rules_total == 1 {
        "rule"
    } else {
        "rules"
    };
    if receipt.rules_total == 0 || receipt.rule_labels.is_empty() || compact {
        format!("{} {noun}", receipt.rules_total)
    } else {
        format!(
            "{} {noun} ({})",
            receipt.rules_total,
            receipt.rule_labels.join(", ")
        )
    }
}

fn format_count(n: usize, singular: &str, plural: &str) -> String {
    if n == 1 {
        format!("1 {singular}")
    } else {
        format!("{n} {plural}")
    }
}

fn join_styled_segments(segments: &[(&str, Style)], p: &TuiPalette) -> Line<'static> {
    let mut spans = Vec::with_capacity(segments.len() * 2);
    for (idx, (text, style)) in segments.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(" · ", Style::default().fg(p.muted)));
        }
        spans.push(Span::styled((*text).to_string(), *style));
    }
    Line::from(spans)
}

fn render_quickstart_line(items: &[(&str, &str)], p: &TuiPalette) -> Line<'static> {
    let mut spans = Vec::with_capacity(items.len() * 3);
    for (idx, (key, desc)) in items.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled(" · ", Style::default().fg(p.muted)));
        }
        spans.push(Span::styled(
            (*key).to_string(),
            Style::default().fg(p.accent),
        ));
        spans.push(Span::styled(
            format!(" {desc}"),
            Style::default().fg(p.muted),
        ));
    }
    Line::from(spans)
}

/// Static part of the title page below the pentachoron: wordmark, live
/// read-only Absorption Receipt, and plain-English quickstart footer.
/// Adapts gracefully to narrow terminals so lines do not shear or wrap mid-token.
pub(super) fn welcome_tail_with_receipt(
    receipt: &AbsorptionReceipt,
    width: u16,
    p: &TuiPalette,
) -> Vec<Line<'static>> {
    let mut tail: Vec<Line<'static>> = Vec::new();
    tail.push(Line::default());

    const WORDMARK: &[&str] = &[
        "█▄ ▄█  ▄▀▀▄  █▀▀▄  █▀▀▄  █  █  █▀▀▀  █  █  ▄▀▀▀",
        "█ ▀ █  █  █  █▄▄▀  █▄▄▀  █▄▄█  █▀▀   █  █   ▀▀▄",
        "▀   ▀   ▀▀   ▀  ▀  ▀     ▀  ▀  ▀▀▀▀   ▀▀   ▀▀▀ ",
    ];
    if width >= 52 {
        for row in WORDMARK {
            tail.push(Line::from(Span::styled(
                (*row).to_string(),
                Style::default().fg(p.text).add_modifier(Modifier::BOLD),
            )));
        }
    } else {
        tail.push(Line::from(vec![
            Span::styled(
                "◆ ",
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "M O R P H E U S",
                Style::default().fg(p.text).add_modifier(Modifier::BOLD),
            ),
        ]));
    }

    tail.push(Line::default());

    // Line 1: Absorption Receipt header.
    let headline = format!("Absorbed from your machine in {} ms", receipt.elapsed_ms);
    let assurance = "(read-only, zero configs modified)";
    if width >= 74 {
        tail.push(Line::from(vec![
            Span::styled(
                "✓ ",
                Style::default().fg(p.success).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                headline,
                Style::default().fg(p.text).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" {assurance}"), Style::default().fg(p.muted)),
        ]));
    } else {
        tail.push(Line::from(vec![
            Span::styled(
                "✓ ",
                Style::default().fg(p.success).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                headline,
                Style::default().fg(p.text).add_modifier(Modifier::BOLD),
            ),
        ]));
        tail.push(Line::from(Span::styled(
            assurance.to_string(),
            Style::default().fg(p.muted),
        )));
    }

    // Line 2: Harnesses detected on PATH / ready.
    if receipt.harnesses.is_empty() {
        tail.push(Line::from(vec![
            Span::styled("ready  ", Style::default().fg(p.muted)),
            Span::styled("built-in morpheus", Style::default().fg(p.accent_alt)),
        ]));
    } else {
        let joined = receipt.harnesses.join(" · ");
        if width >= 56 && joined.len() + 7 <= width as usize {
            let mut spans = vec![Span::styled("ready  ", Style::default().fg(p.muted))];
            for (idx, h) in receipt.harnesses.iter().enumerate() {
                if idx > 0 {
                    spans.push(Span::styled(" · ", Style::default().fg(p.muted)));
                }
                spans.push(Span::styled(
                    h.clone(),
                    Style::default()
                        .fg(p.accent_alt)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            tail.push(Line::from(spans));
        } else {
            // Chunk harnesses into balanced lines that stay within narrow widths.
            let budget = (width as usize).saturating_sub(4).max(16);
            let mut row_items: Vec<&str> = Vec::new();
            let mut row_len = 0usize;
            for h in &receipt.harnesses {
                let extra = if row_items.is_empty() {
                    h.len()
                } else {
                    3 + h.len()
                };
                if !row_items.is_empty() && row_len + extra > budget {
                    let styled: Vec<(&str, Style)> = row_items
                        .iter()
                        .map(|s| {
                            (
                                *s,
                                Style::default()
                                    .fg(p.accent_alt)
                                    .add_modifier(Modifier::BOLD),
                            )
                        })
                        .collect();
                    tail.push(join_styled_segments(&styled, p));
                    row_items.clear();
                    row_len = 0;
                }
                row_len += if row_items.is_empty() {
                    h.len()
                } else {
                    3 + h.len()
                };
                row_items.push(h.as_str());
            }
            if !row_items.is_empty() {
                let styled: Vec<(&str, Style)> = row_items
                    .iter()
                    .map(|s| {
                        (
                            *s,
                            Style::default()
                                .fg(p.accent_alt)
                                .add_modifier(Modifier::BOLD),
                        )
                    })
                    .collect();
                tail.push(join_styled_segments(&styled, p));
            }
        }
    }

    // Line 3: Workspace summary (rules, skills, MCP servers, optional cached sessions).
    let rules_str = format_rules_summary(receipt, width < 52);
    let skills_str = format_count(receipt.skills_count, "skill", "skills");
    let mcp_str = format_count(receipt.mcp_servers_count, "MCP server", "MCP servers");
    let sessions_str = receipt
        .sessions_count
        .map(|s| format_count(s, "session", "sessions"));

    let mut summary_parts: Vec<String> = vec![rules_str, skills_str, mcp_str];
    if let Some(s) = sessions_str {
        summary_parts.push(s);
    }
    let full_summary_len: usize = summary_parts.iter().map(|s| s.len()).sum::<usize>()
        + summary_parts.len().saturating_sub(1) * 3;
    let dim_style = Style::default().fg(p.text_dim);

    if width >= 72 && full_summary_len <= width as usize {
        let segs: Vec<(&str, Style)> = summary_parts
            .iter()
            .map(|s| (s.as_str(), dim_style))
            .collect();
        tail.push(join_styled_segments(&segs, p));
    } else {
        let mid = summary_parts.len().div_ceil(2);
        let first: Vec<(&str, Style)> = summary_parts[..mid]
            .iter()
            .map(|s| (s.as_str(), dim_style))
            .collect();
        tail.push(join_styled_segments(&first, p));
        if mid < summary_parts.len() {
            let second: Vec<(&str, Style)> = summary_parts[mid..]
                .iter()
                .map(|s| (s.as_str(), dim_style))
                .collect();
            tail.push(join_styled_segments(&second, p));
        }
    }

    tail.push(Line::default());

    // Plain-English quickstart footer.
    const QUICKSTART: &[(&str, &str)] = &[
        ("Ctrl+P", "hotswap mid-thread"),
        ("/skills", "browse"),
        ("/resume", "search all tools"),
        ("/undo", "safe git rollback"),
    ];
    if width >= 96 {
        tail.push(render_quickstart_line(QUICKSTART, p));
    } else if width >= 52 {
        tail.push(render_quickstart_line(&QUICKSTART[..2], p));
        tail.push(render_quickstart_line(&QUICKSTART[2..], p));
    } else {
        for item in QUICKSTART {
            tail.push(render_quickstart_line(std::slice::from_ref(item), p));
        }
    }

    tail
}

/// The welcome title page: the pentachoron emblem, wordmark, live Absorption
/// Receipt, and plain-English quickstart hints. Rendered at the top of the
/// transcript stream so it scrolls up with the conversation.
pub(super) fn welcome_lines_with_receipt(
    receipt: &AbsorptionReceipt,
    elapsed_secs: f64,
    width: u16,
    height: u16,
    p: &TuiPalette,
) -> Vec<Line<'static>> {
    welcome_lines_culled_with_receipt(receipt, elapsed_secs, width, height, p, true)
}

/// Build the title page, optionally skipping the 4D projection while keeping
/// its exact row budget so scroll math stays unchanged once the emblem scrolls
/// above the fold.
pub(super) fn welcome_lines_culled_with_receipt(
    receipt: &AbsorptionReceipt,
    elapsed_secs: f64,
    width: u16,
    height: u16,
    p: &TuiPalette,
    show_emblem: bool,
) -> Vec<Line<'static>> {
    let mut welcome: Vec<Line<'static>> = if show_emblem {
        render_3d_morpheus_emblem(elapsed_secs, width, height, p)
    } else {
        vec![Line::default(); welcome_emblem_rows(height)]
    };
    let mut tail = welcome_tail_with_receipt(receipt, width, p);
    normalize_display_lines(&mut tail);
    welcome.extend(tail);
    for line in &mut welcome {
        line.alignment = Some(Alignment::Center);
    }
    welcome
}

/// Wrapped height of the whole title page (emblem + receipt + turn separator).
/// Independent of animation time so it can be cached while scrolled out of frame.
pub(super) fn welcome_block_rows_with_receipt(
    receipt: &AbsorptionReceipt,
    width: u16,
    height: u16,
    p: &TuiPalette,
) -> usize {
    let mut hero = welcome_lines_culled_with_receipt(receipt, 0.0, width, height, p, false);
    hero.push(Line::default());
    wrapped_line_count(&hero, width)
}

#[cfg(test)]
pub(super) fn welcome_lines(
    _role: &str,
    elapsed_secs: f64,
    width: u16,
    height: u16,
    p: &TuiPalette,
) -> Vec<Line<'static>> {
    welcome_lines_with_receipt(
        &AbsorptionReceipt::default(),
        elapsed_secs,
        width,
        height,
        p,
    )
}

#[cfg(test)]
pub(super) fn welcome_lines_culled(
    _role: &str,
    elapsed_secs: f64,
    width: u16,
    height: u16,
    p: &TuiPalette,
    show_emblem: bool,
) -> Vec<Line<'static>> {
    welcome_lines_culled_with_receipt(
        &AbsorptionReceipt::default(),
        elapsed_secs,
        width,
        height,
        p,
        show_emblem,
    )
}

#[cfg(test)]
pub(super) fn welcome_block_rows(_role: &str, width: u16, height: u16, p: &TuiPalette) -> usize {
    welcome_block_rows_with_receipt(&AbsorptionReceipt::default(), width, height, p)
}
