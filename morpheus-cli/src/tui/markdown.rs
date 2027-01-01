//! Display-only Markdown. Keep source text intact for replay, copy and export.
//!
//! Zero-dependency native renderer supporting GFM pipe tables, inline & display
//! LaTeX math, Mermaid diagrams, GitHub alerts, nested blockquotes, task lists,
//! horizontal rules, heading hierarchy, multi-backtick code spans, italics,
//! bold, strikethrough, and incremental streaming (`MarkdownStreamState`).

use super::{Line, Modifier, Span, Style, TuiPalette};
use ratatui::style::Color;
use unicode_segmentation::UnicodeSegmentation;

type Row = Line<'static>;
type Piece = Span<'static>;

const MAX_SPECIAL_BLOCK_BYTES: usize = 16 * 1024;
const MAX_DISPLAY_MATH_LINES: usize = 64;
const MAX_TABLE_BLOCK_LINES: usize = 260;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpecialFenceKind {
    Mermaid,
    Math,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisplayMathCloser {
    DoubleDollar,
    Bracket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AlertKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl AlertKind {
    fn parse_tag(s: &str) -> Option<(Self, &str)> {
        let rest = s.strip_prefix("[!")?;
        let close = rest.find(']')?;
        let tag = &rest[..close];
        let kind = if tag.eq_ignore_ascii_case("NOTE") {
            Self::Note
        } else if tag.eq_ignore_ascii_case("TIP") {
            Self::Tip
        } else if tag.eq_ignore_ascii_case("IMPORTANT") {
            Self::Important
        } else if tag.eq_ignore_ascii_case("WARNING") {
            Self::Warning
        } else if tag.eq_ignore_ascii_case("CAUTION") {
            Self::Caution
        } else {
            return None;
        };
        Some((kind, rest[close + 1..].trim_start()))
    }

    fn badge(self) -> &'static str {
        match self {
            Self::Note => "◆ Note",
            Self::Tip => "✦ Tip",
            Self::Important => "◈ Important",
            Self::Warning => "▲ Warning",
            Self::Caution => "⊘ Caution",
        }
    }

    fn color(self, p: &TuiPalette) -> Color {
        match self {
            Self::Note => p.accent,
            Self::Tip => p.success,
            Self::Important => p.accent_alt,
            Self::Warning => p.warning,
            Self::Caution => p.error,
        }
    }
}

#[derive(Debug, Clone, Default)]
enum PendingBlock {
    #[default]
    None,
    SpecialFence {
        kind: SpecialFenceKind,
        fence_ch: char,
        fence_len: usize,
        open_fence: String,
        lines: Vec<String>,
        bytes: usize,
    },
    DisplayMath {
        closer: DisplayMathCloser,
        open_raw: String,
        first_expr: String,
        lines: Vec<String>,
        bytes: usize,
    },
    TableCandidate {
        header_raw: String,
    },
    Table {
        raw_lines: Vec<String>,
    },
}

/// Incremental streaming state shared by `Markdown::render` and
/// `update_live_markdown_cache`, guaranteeing exact parity between live
/// streaming chunks and finished entries at every byte and terminal width.
#[derive(Debug, Clone, Default)]
pub(super) struct MarkdownStreamState {
    fence: Option<(char, usize)>,
    active_alert: Option<AlertKind>,
    last_was_blank: bool,
    pending: PendingBlock,
}

pub(super) struct Markdown<'a> {
    pub palette: &'a TuiPalette,
    pub width: u16,
    pub details: bool,
}

impl Markdown<'_> {
    pub fn render(&self, lines: &mut Vec<Row>, text: &str) {
        let mut state = MarkdownStreamState {
            last_was_blank: lines.last().is_some_and(|l| l.spans.is_empty()),
            ..MarkdownStreamState::default()
        };
        let mut cursor = 0usize;
        while let Some(nl_rel) = text[cursor..].find('\n') {
            let end = cursor + nl_rel;
            let raw = text[cursor..end].trim_end_matches('\r');
            self.push_stream_line(&mut state, lines, raw);
            cursor = end + 1;
        }
        let tail = text[cursor..].trim_end_matches('\r');
        self.finish_stream(&state, lines, (!tail.is_empty()).then_some(tail));
    }

    pub fn push_stream_line(
        &self,
        state: &mut MarkdownStreamState,
        lines: &mut Vec<Row>,
        raw: &str,
    ) {
        // Resolve any active multi-line block first.
        match std::mem::take(&mut state.pending) {
            PendingBlock::None => {}
            PendingBlock::SpecialFence {
                kind,
                fence_ch,
                fence_len,
                open_fence,
                lines: mut buf,
                mut bytes,
            } => {
                let trimmed = raw.trim_start();
                if is_fence_close(trimmed, fence_ch, fence_len) {
                    self.emit_special_fence(
                        lines,
                        state,
                        kind,
                        fence_ch,
                        fence_len,
                        &open_fence,
                        &buf,
                    );
                    return;
                }
                bytes += raw.len() + 1;
                if bytes > MAX_SPECIAL_BLOCK_BYTES {
                    // Oversized special fence: flush cleanly into a regular code fence
                    // and continue streaming remaining lines without buffering.
                    self.line_with_state(lines, state, &open_fence);
                    for bline in &buf {
                        self.line_with_state(lines, state, bline);
                    }
                    self.line_with_state(lines, state, raw);
                    return;
                }
                buf.push(raw.to_string());
                state.pending = PendingBlock::SpecialFence {
                    kind,
                    fence_ch,
                    fence_len,
                    open_fence,
                    lines: buf,
                    bytes,
                };
                return;
            }
            PendingBlock::DisplayMath {
                closer,
                open_raw,
                first_expr,
                lines: mut buf,
                mut bytes,
            } => {
                if let Some(before_close) = strip_display_math_close(raw, closer) {
                    if !before_close.trim().is_empty() {
                        buf.push(before_close.to_string());
                    }
                    let mut all = Vec::with_capacity(buf.len() + 1);
                    if !first_expr.trim().is_empty() {
                        all.push(first_expr.as_str());
                    }
                    for s in &buf {
                        all.push(s.as_str());
                    }
                    let src = all.join("\n");
                    self.emit_display_math(lines, state, &src, &open_raw, &buf, Some(raw));
                    return;
                }
                bytes += raw.len() + 1;
                if buf.len() >= MAX_DISPLAY_MATH_LINES || bytes > MAX_SPECIAL_BLOCK_BYTES {
                    // Unclosed stray `$$` guard: release buffered lines as ordinary text.
                    self.line_with_state(lines, state, &open_raw);
                    for bline in &buf {
                        self.line_with_state(lines, state, bline);
                    }
                    // Fall through to process `raw` normally.
                } else {
                    buf.push(raw.to_string());
                    state.pending = PendingBlock::DisplayMath {
                        closer,
                        open_raw,
                        first_expr,
                        lines: buf,
                        bytes,
                    };
                    return;
                }
            }
            PendingBlock::TableCandidate { header_raw } => {
                let expanded_raw = super::expand_tabs(raw);
                if super::table::is_table_start(&header_raw, &expanded_raw) {
                    state.active_alert = None;
                    state.pending = PendingBlock::Table {
                        raw_lines: vec![header_raw, expanded_raw.into_owned()],
                    };
                    return;
                }
                // Not a table header: emit the held line and fall through for `raw`.
                self.line_with_state(lines, state, &header_raw);
            }
            PendingBlock::Table { mut raw_lines } => {
                let expanded_raw = super::expand_tabs(raw);
                if raw_lines.len() < MAX_TABLE_BLOCK_LINES
                    && super::table::has_unescaped_pipe(&expanded_raw)
                {
                    raw_lines.push(expanded_raw.into_owned());
                    state.pending = PendingBlock::Table { raw_lines };
                    return;
                }
                self.emit_table(lines, state, &raw_lines);
                // Fall through to process `raw` (blank line or next block).
            }
        }

        // Not inside a pending block. Check if `raw` opens a multi-line block.
        if state.fence.is_none() {
            let expanded = super::expand_tabs(raw);
            let trimmed = expanded.trim_start();

            // 1. Special fenced blocks: ```mermaid, ```math, ```latex, ```tex (or ~~~)
            if let Some((fence_ch, fence_len, lang)) = parse_fence_open(trimmed) {
                let special = if lang.eq_ignore_ascii_case("mermaid") {
                    Some(SpecialFenceKind::Mermaid)
                } else if lang.eq_ignore_ascii_case("math")
                    || lang.eq_ignore_ascii_case("latex")
                    || lang.eq_ignore_ascii_case("tex")
                {
                    Some(SpecialFenceKind::Math)
                } else {
                    None
                };
                if let Some(kind) = special {
                    state.active_alert = None;
                    let open_fence = format!("{}{}", fence_ch.to_string().repeat(fence_len), lang);
                    state.pending = PendingBlock::SpecialFence {
                        kind,
                        fence_ch,
                        fence_len,
                        open_fence,
                        lines: Vec::new(),
                        bytes: 0,
                    };
                    return;
                }
            }

            // 2. Display math `$$ ... $$` or `\[ ... \]` (outside blockquotes/lists).
            if let Some((closer, after_open)) = match_display_math_open(trimmed) {
                state.active_alert = None;
                if let Some(inline_body) = strip_display_math_close(after_open, closer) {
                    if !inline_body.trim().is_empty() {
                        self.emit_display_math(lines, state, inline_body, raw, &[], None);
                        return;
                    }
                    // Empty `$$` on a line by itself opens a multi-line display math block.
                }
                state.pending = PendingBlock::DisplayMath {
                    closer,
                    open_raw: raw.to_string(),
                    first_expr: after_open.to_string(),
                    lines: Vec::new(),
                    bytes: after_open.len(),
                };
                return;
            }

            // 3. Potential GFM pipe table header line.
            if super::table::has_unescaped_pipe(&expanded) {
                state.pending = PendingBlock::TableCandidate {
                    header_raw: expanded.into_owned(),
                };
                return;
            }
        }

        self.line_with_state(lines, state, raw);
    }

    /// Render any unclosed pending block plus optional trailing incomplete line
    /// (without mutating `state`, so `update_live_markdown_cache` can call this
    /// cheaply on every streaming token chunk).
    pub fn finish_stream(
        &self,
        state: &MarkdownStreamState,
        lines: &mut Vec<Row>,
        tail: Option<&str>,
    ) {
        let mut preview = MarkdownStreamState {
            fence: state.fence,
            active_alert: state.active_alert,
            last_was_blank: state.last_was_blank,
            pending: PendingBlock::None,
        };

        match &state.pending {
            PendingBlock::None => {
                if let Some(t) = tail {
                    // Single-line closed display math in the tail (e.g. `$$ E = mc^2 $$`).
                    if preview.fence.is_none() {
                        let expanded = super::expand_tabs(t);
                        let trimmed = expanded.trim_start();
                        if let Some((closer, after_open)) = match_display_math_open(trimmed) {
                            if let Some(body) = strip_display_math_close(after_open, closer) {
                                if !body.trim().is_empty() {
                                    self.emit_display_math(lines, &mut preview, body, t, &[], None);
                                    return;
                                }
                            }
                        }
                    }
                    self.line_with_state(lines, &mut preview, t);
                }
            }
            PendingBlock::SpecialFence {
                kind,
                fence_ch,
                fence_len,
                open_fence,
                lines: buf,
                ..
            } => {
                if let Some(t) = tail {
                    if is_fence_close(t.trim_start(), *fence_ch, *fence_len) {
                        self.emit_special_fence(
                            lines,
                            &mut preview,
                            *kind,
                            *fence_ch,
                            *fence_len,
                            open_fence,
                            buf,
                        );
                        return;
                    }
                }
                // Unclosed streaming special fence: render live math preview for ```math,
                // or code preview for ```mermaid until closing ``` arrives.
                if *kind == SpecialFenceKind::Math && !self.details {
                    let mut all: Vec<&str> = buf.iter().map(String::as_str).collect();
                    if let Some(t) = tail {
                        all.push(t);
                    }
                    let src = all.join("\n");
                    if !src.trim().is_empty() {
                        self.emit_display_math(lines, &mut preview, &src, open_fence, buf, tail);
                        return;
                    }
                }
                let mut fallback = MarkdownStreamState {
                    last_was_blank: preview.last_was_blank,
                    ..MarkdownStreamState::default()
                };
                self.line_with_state(lines, &mut fallback, open_fence);
                for bline in buf {
                    self.line_with_state(lines, &mut fallback, bline);
                }
                if let Some(t) = tail {
                    self.line_with_state(lines, &mut fallback, t);
                }
            }
            PendingBlock::DisplayMath {
                closer,
                open_raw,
                first_expr,
                lines: buf,
                ..
            } => {
                let mut all: Vec<&str> = Vec::with_capacity(buf.len() + 2);
                if !first_expr.trim().is_empty() {
                    all.push(first_expr.as_str());
                }
                for s in buf {
                    all.push(s.as_str());
                }
                if let Some(t) = tail {
                    if let Some(before_close) = strip_display_math_close(t, *closer) {
                        if !before_close.trim().is_empty() {
                            all.push(before_close);
                        }
                    } else {
                        all.push(t);
                    }
                }
                let src = all.join("\n");
                if !src.trim().is_empty() && !self.details {
                    self.emit_display_math(lines, &mut preview, &src, open_raw, buf, tail);
                } else {
                    self.line_with_state(lines, &mut preview, open_raw);
                    for bline in buf {
                        self.line_with_state(lines, &mut preview, bline);
                    }
                    if let Some(t) = tail {
                        self.line_with_state(lines, &mut preview, t);
                    }
                }
            }
            PendingBlock::TableCandidate { header_raw } => {
                if let Some(t) = tail {
                    let expanded_t = super::expand_tabs(t);
                    if super::table::is_table_start(header_raw, &expanded_t) {
                        let raw_refs = [header_raw.as_str(), expanded_t.as_ref()];
                        self.emit_table_refs(lines, &mut preview, &raw_refs);
                        return;
                    }
                    self.line_with_state(lines, &mut preview, header_raw);
                    if super::table::is_partial_delimiter_prefix(header_raw, &expanded_t) {
                        // Keep partial streaming `|---` literal rather than flashing a horizontal rule.
                        let start = lines.len();
                        lines.push(Line::from(vec![
                            Span::raw("  "),
                            Span::styled(
                                expanded_t.trim_end_matches([' ', '\r']).to_string(),
                                Style::default().fg(self.palette.muted),
                            ),
                        ]));
                        super::normalize_display_lines(&mut lines[start..]);
                    } else {
                        self.line_with_state(lines, &mut preview, t);
                    }
                } else {
                    self.line_with_state(lines, &mut preview, header_raw);
                }
            }
            PendingBlock::Table { raw_lines } => {
                if let Some(t) = tail {
                    let expanded_t = super::expand_tabs(t);
                    if super::table::has_unescaped_pipe(&expanded_t)
                        || expanded_t.trim_start().starts_with('|')
                    {
                        let mut refs: Vec<&str> = raw_lines.iter().map(String::as_str).collect();
                        refs.push(expanded_t.as_ref());
                        self.emit_table_refs(lines, &mut preview, &refs);
                        return;
                    }
                    self.emit_table(lines, &mut preview, raw_lines);
                    self.line_with_state(lines, &mut preview, t);
                } else {
                    self.emit_table(lines, &mut preview, raw_lines);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_special_fence(
        &self,
        lines: &mut Vec<Row>,
        state: &mut MarkdownStreamState,
        kind: SpecialFenceKind,
        fence_ch: char,
        fence_len: usize,
        open_fence: &str,
        buf: &[String],
    ) {
        let src = buf.join("\n");
        let p = self.palette;
        if !self.details {
            match kind {
                SpecialFenceKind::Mermaid => {
                    if let Some(rendered) =
                        super::mermaid::render_mermaid_block(&src, self.width, p)
                    {
                        let start = lines.len();
                        lines.push(Line::styled(
                            "  ▎ mermaid (diagram · Ctrl+O source)",
                            Style::default().fg(p.muted).bg(p.surface_alt),
                        ));
                        lines.extend(rendered);
                        super::normalize_display_lines(&mut lines[start..]);
                        state.last_was_blank = false;
                        return;
                    }
                }
                SpecialFenceKind::Math => {
                    if let Some(rendered) = super::math::render_display_math(&src, self.width, p) {
                        let start = lines.len();
                        lines.extend(rendered);
                        super::normalize_display_lines(&mut lines[start..]);
                        state.last_was_blank = false;
                        return;
                    }
                }
            }
        }
        let mut fallback = MarkdownStreamState {
            last_was_blank: state.last_was_blank,
            ..MarkdownStreamState::default()
        };
        self.line_with_state(lines, &mut fallback, open_fence);
        for mline in buf {
            self.line_with_state(lines, &mut fallback, mline);
        }
        let close_fence = fence_ch.to_string().repeat(fence_len);
        self.line_with_state(lines, &mut fallback, &close_fence);
        state.last_was_blank = fallback.last_was_blank;
    }

    fn emit_display_math(
        &self,
        lines: &mut Vec<Row>,
        state: &mut MarkdownStreamState,
        src: &str,
        open_raw: &str,
        buf: &[String],
        close_raw: Option<&str>,
    ) {
        let p = self.palette;
        if !self.details {
            if let Some(rendered) = super::math::render_display_math(src, self.width, p) {
                let start = lines.len();
                lines.extend(rendered);
                super::normalize_display_lines(&mut lines[start..]);
                state.last_was_blank = false;
                return;
            }
        }
        // Details mode (`Ctrl+O`) or empty fallback: show raw LaTeX source cleanly framed.
        let start = lines.len();
        lines.push(Line::styled(
            "  ▎ math",
            Style::default().fg(p.muted).bg(p.surface_alt),
        ));
        lines.push(Line::from(vec![
            Span::styled("  ▎ ", Style::default().fg(p.accent_alt).bg(p.surface_alt)),
            Span::styled(
                super::expand_tabs(open_raw).into_owned(),
                Style::default().fg(p.code_fg).bg(p.surface_alt),
            ),
        ]));
        for bline in buf {
            lines.push(Line::from(vec![
                Span::styled("  ▎ ", Style::default().fg(p.accent_alt).bg(p.surface_alt)),
                Span::styled(
                    super::expand_tabs(bline).into_owned(),
                    Style::default().fg(p.code_fg).bg(p.surface_alt),
                ),
            ]));
        }
        if let Some(close) = close_raw {
            lines.push(Line::from(vec![
                Span::styled("  ▎ ", Style::default().fg(p.accent_alt).bg(p.surface_alt)),
                Span::styled(
                    super::expand_tabs(close).into_owned(),
                    Style::default().fg(p.code_fg).bg(p.surface_alt),
                ),
            ]));
        }
        super::normalize_display_lines(&mut lines[start..]);
        state.last_was_blank = false;
    }

    fn emit_table(
        &self,
        lines: &mut Vec<Row>,
        state: &mut MarkdownStreamState,
        raw_lines: &[String],
    ) {
        let refs: Vec<&str> = raw_lines.iter().map(String::as_str).collect();
        self.emit_table_refs(lines, state, &refs);
    }

    fn emit_table_refs(
        &self,
        lines: &mut Vec<Row>,
        state: &mut MarkdownStreamState,
        raw_lines: &[&str],
    ) {
        if let Some(rendered) =
            super::table::render_table(raw_lines, self.width, self.palette, |cell, base| {
                let mut spans = Vec::new();
                self.inline(&mut spans, cell, base);
                spans
            })
        {
            let start = lines.len();
            lines.extend(rendered);
            super::normalize_display_lines(&mut lines[start..]);
            state.last_was_blank = false;
            return;
        }
        for raw in raw_lines {
            self.line_with_state(lines, state, raw);
        }
    }

    #[cfg(test)]
    pub fn line(&self, lines: &mut Vec<Row>, code: &mut bool, raw: &str) {
        let mut state = MarkdownStreamState {
            fence: (*code).then_some(('`', 3)),
            active_alert: None,
            last_was_blank: lines.last().is_some_and(|l| l.spans.is_empty()),
            pending: PendingBlock::None,
        };
        self.line_with_state(lines, &mut state, raw);
        *code = state.fence.is_some();
    }

    fn line_with_state(&self, lines: &mut Vec<Row>, state: &mut MarkdownStreamState, raw: &str) {
        let start = lines.len();
        self.line_inner(lines, state, raw);
        super::normalize_display_lines(&mut lines[start..]);
    }

    fn line_inner(&self, lines: &mut Vec<Row>, state: &mut MarkdownStreamState, raw: &str) {
        // Expand tabulation before any width math: a raw `\t` scores 0 columns
        // in `unicode-width` but jumps a tab stop in a terminal, which shifted
        // every column after it and broke list wrapping and selection.
        let raw = super::expand_tabs(raw);
        let raw = raw.trim_end_matches([' ', '\r']);
        let p = self.palette;
        let trimmed = raw.trim_start();
        if let Some((open_ch, open_len)) = state.fence {
            if is_fence_close(trimmed, open_ch, open_len) {
                state.active_alert = None;
                state.fence = None;
                return;
            }
            wrap_code_line(lines, raw, self.width as usize, p);
            state.last_was_blank = false;
            return;
        }
        if let Some((ch, len, lang)) = parse_fence_open(trimmed) {
            state.active_alert = None;
            state.fence = Some((ch, len));
            let label = if lang.is_empty() { "code" } else { lang };
            lines.push(Line::styled(
                format!("  ▎ {label}"),
                Style::default().fg(p.muted).bg(p.surface_alt),
            ));
            state.last_was_blank = false;
            return;
        }
        if trimmed.is_empty() {
            state.active_alert = None;
            if !state.last_was_blank {
                lines.push(Line::default());
                state.last_was_blank = true;
            }
            return;
        }

        // Blockquotes & GitHub Alerts (`> ...`, `>> ...`, `> [!NOTE]`).
        if let Some((depth, quote_body)) = parse_blockquote(trimmed) {
            state.last_was_blank = false;
            if depth == 1 {
                if let Some((kind, after_tag)) = AlertKind::parse_tag(quote_body) {
                    state.active_alert = Some(kind);
                    let color = kind.color(p);
                    let bar_prefix = "  ▎ ".to_string();
                    let mut spans = vec![
                        Span::styled(bar_prefix.clone(), Style::default().fg(color)),
                        Span::styled(
                            kind.badge(),
                            Style::default().fg(color).add_modifier(Modifier::BOLD),
                        ),
                    ];
                    if !after_tag.is_empty() {
                        spans.push(Span::styled("  ", Style::default().fg(color)));
                        self.inline(&mut spans, after_tag, Style::default().fg(p.text));
                    }
                    wrap_quote(
                        lines,
                        spans,
                        &bar_prefix,
                        Style::default().fg(color),
                        self.width as usize,
                    );
                    return;
                }
            }
            let bar_color = state.active_alert.map(|a| a.color(p)).unwrap_or(p.muted);
            let bar_prefix = format!("  {}", "▎ ".repeat(depth));
            let body_style = if state.active_alert.is_some() {
                Style::default().fg(p.text)
            } else {
                Style::default()
                    .fg(p.text_dim)
                    .add_modifier(Modifier::ITALIC)
            };
            if quote_body.is_empty() {
                lines.push(Line::from(vec![Span::styled(
                    bar_prefix,
                    Style::default().fg(bar_color),
                )]));
            } else {
                let mut spans = vec![Span::styled(
                    bar_prefix.clone(),
                    Style::default().fg(bar_color),
                )];
                self.inline(&mut spans, quote_body, body_style);
                wrap_quote(
                    lines,
                    spans,
                    &bar_prefix,
                    Style::default().fg(bar_color),
                    self.width as usize,
                );
            }
            return;
        }
        state.active_alert = None;
        state.last_was_blank = false;

        // Horizontal rules (`---`, `***`, `___`, `- - -`) at <= 3 leading spaces.
        let leading_spaces = raw.len() - trimmed.len();
        if leading_spaces <= 3 && is_horizontal_rule(trimmed) {
            let rule_w = usize::from(self.width).saturating_sub(4).clamp(8, 72);
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled("─".repeat(rule_w), Style::default().fg(p.muted)),
            ]));
            return;
        }

        let hashes = trimmed.bytes().take_while(|b| *b == b'#').count();
        let heading = (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ');
        let mut base = Style::default().fg(p.text);
        let mut prefix = "  ".to_string();
        let mut prefix_style = Style::default().fg(p.accent_alt);
        let mut list = false;
        let body = if heading {
            base = match hashes {
                1 => base
                    .fg(p.accent)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                2 => base.fg(p.accent).add_modifier(Modifier::BOLD),
                3 => base.fg(p.accent_alt).add_modifier(Modifier::BOLD),
                4 => base.fg(p.text).add_modifier(Modifier::BOLD),
                _ => base.fg(p.text_dim).add_modifier(Modifier::BOLD),
            };
            trimmed[hashes..].trim_start()
        } else if let Some((marker, body)) = list_item(trimmed) {
            list = true;
            let indent = leading_spaces.min(16);
            prefix.push_str(&" ".repeat(indent));
            if let Some((checked, task_body)) = parse_task_checkbox(body) {
                let box_glyph = if checked { "✓" } else { "☐" };
                prefix_style = Style::default().fg(if checked { p.success } else { p.muted });
                if marker == "•" {
                    prefix.push_str(box_glyph);
                } else {
                    prefix.push_str(marker);
                    prefix.push(' ');
                    prefix.push_str(box_glyph);
                }
                prefix.push(' ');
                if checked {
                    base = Style::default().fg(p.text_dim);
                }
                task_body
            } else {
                prefix.push_str(marker);
                prefix.push(' ');
                body
            }
        } else {
            raw
        };
        let mut spans = vec![Span::styled(prefix, prefix_style)];
        self.inline(&mut spans, body, base);
        if list {
            wrap_item(lines, spans, self.width as usize)
        } else {
            lines.push(Line::from(spans));
        }
    }

    pub(super) fn inline(&self, out: &mut Vec<Piece>, mut text: &str, base: Style) {
        let p = self.palette;
        let mut bold = false;
        let mut italic_star = false;
        let mut italic_under = false;
        let mut strike = false;

        let make_style = |b: bool, it: bool, st: bool| -> Style {
            let mut s = base;
            if b {
                s = s.add_modifier(Modifier::BOLD);
            }
            if it {
                s = s.add_modifier(Modifier::ITALIC);
            }
            if st {
                s = s.fg(p.muted).add_modifier(Modifier::CROSSED_OUT);
            }
            s
        };

        let mut pos = 0usize;
        while let Some(off) = text[pos..].find(['\\', '`', '$', '*', '_', '~', '[']) {
            let i = pos + off;
            let rest = &text[i..];
            let style = make_style(bold, italic_star || italic_under, strike);
            let mut consumed = 0usize;
            let mut pieces: SmallSpans = SmallSpans::None;

            match rest.as_bytes()[0] {
                b'\\' => {
                    if let Some((math_src, len)) = super::math::scan_paren_math(text, i) {
                        let rendered = super::math::render_inline_math(math_src);
                        pieces = SmallSpans::One(Span::styled(rendered, style.fg(p.accent_alt)));
                        consumed = len;
                    } else if rest.as_bytes().get(1).is_some_and(u8::is_ascii_punctuation) {
                        pieces = SmallSpans::One(Span::styled(rest[1..2].to_owned(), style));
                        consumed = 2;
                    }
                }
                b'`' => {
                    let run = rest.bytes().take_while(|&b| b == b'`').count();
                    if let Some(end) = find_exact_backtick_run(&rest[run..], run) {
                        let raw_code = &rest[run..run + end];
                        let code = if raw_code.len() >= 2
                            && raw_code.starts_with(' ')
                            && raw_code.ends_with(' ')
                            && raw_code.bytes().any(|b| b != b' ')
                        {
                            &raw_code[1..raw_code.len() - 1]
                        } else {
                            raw_code
                        };
                        consumed = run + end + run;
                        pieces = SmallSpans::One(Span::styled(
                            code.to_owned(),
                            style.fg(p.code_fg).bg(p.surface_alt),
                        ));
                    } else {
                        // Advance past the entire unmatched backtick run so ` ``foo` ` does not mis-pair.
                        pos = i + run;
                        continue;
                    }
                }
                b'$' => {
                    if let Some((math_src, len)) = super::math::scan_dollar_math(text, i) {
                        let rendered = super::math::render_inline_math(math_src);
                        pieces = SmallSpans::One(Span::styled(rendered, style.fg(p.accent_alt)));
                        consumed = len;
                    }
                }
                b'~' => {
                    if rest.starts_with("~~") && !rest.starts_with("~~~") {
                        let prev_non_space = i > 0 && !text[..i].ends_with(char::is_whitespace);
                        let next_non_space =
                            rest.len() > 2 && !rest[2..].starts_with(char::is_whitespace);
                        if strike && prev_non_space {
                            strike = false;
                            consumed = 2;
                        } else if !strike && next_non_space && has_closing_tilde(&rest[2..]) {
                            strike = true;
                            consumed = 2;
                        }
                    }
                }
                b'*' => {
                    if rest.starts_with("***") && !rest.starts_with("****") {
                        let prev_non_space = i > 0 && !text[..i].ends_with(char::is_whitespace);
                        let next_non_space =
                            rest.len() > 3 && !rest[3..].starts_with(char::is_whitespace);
                        if bold && italic_star && prev_non_space {
                            bold = false;
                            italic_star = false;
                            consumed = 3;
                        } else if next_non_space && rest[3..].contains("***") {
                            bold = !bold;
                            italic_star = !italic_star;
                            consumed = 3;
                        }
                    }
                    if consumed == 0
                        && rest.starts_with("**")
                        && !rest.starts_with("***")
                        && (bold
                            || (!rest[2..].starts_with(char::is_whitespace)
                                && rest[2..].contains("**")))
                    {
                        bold = !bold;
                        consumed = 2;
                    }
                    if consumed == 0 && !rest.starts_with("**") {
                        let prev_non_space = i > 0 && !text[..i].ends_with(char::is_whitespace);
                        let next_ok = rest
                            .get(1..)
                            .and_then(|s| s.chars().next())
                            .is_some_and(|c| !c.is_whitespace() && c != '*');
                        if italic_star && prev_non_space {
                            italic_star = false;
                            consumed = 1;
                        } else if !italic_star && next_ok && has_closing_single_star(&rest[1..]) {
                            italic_star = true;
                            consumed = 1;
                        }
                    }
                }
                b'_' => {
                    if !rest.starts_with("__") {
                        let prev_ch = text[..i].chars().next_back();
                        let next_ch = rest[1..].chars().next();
                        if italic_under {
                            let prev_ok = prev_ch.is_some_and(|c| !c.is_whitespace() && c != '_');
                            let next_boundary =
                                next_ch.is_none_or(|c| !c.is_alphanumeric() && c != '_');
                            if prev_ok && next_boundary {
                                italic_under = false;
                                consumed = 1;
                            }
                        } else {
                            let prev_boundary =
                                prev_ch.is_none_or(|c| !c.is_alphanumeric() && c != '_');
                            let next_ok = next_ch.is_some_and(|c| !c.is_whitespace() && c != '_');
                            if prev_boundary && next_ok && has_closing_word_underscore(&rest[1..]) {
                                italic_under = true;
                                consumed = 1;
                            }
                        }
                    }
                }
                b'[' => {
                    if let Some((label, target, len)) = link(rest) {
                        // Keep web destinations visible. Only compact local file references.
                        if let Some(path) = target
                            .strip_prefix("file://")
                            .filter(|path| path.starts_with('/'))
                        {
                            let label = label
                                .strip_prefix('`')
                                .and_then(|s| s.strip_suffix('`'))
                                .unwrap_or(label);
                            let name = if label.is_empty() || label == path || label == target {
                                path.rsplit('/')
                                    .find(|part| !part.is_empty())
                                    .unwrap_or(path)
                            } else {
                                label
                            };
                            let display = if self.details && name != path {
                                format!("{name}  ·  {path}")
                            } else {
                                name.to_owned()
                            };
                            pieces = SmallSpans::One(Span::styled(display, style.fg(p.code_fg)));
                            consumed = len;
                        } else if target.starts_with("https://") || target.starts_with("http://") {
                            pieces = SmallSpans::Three(
                                Span::styled("[".to_owned(), style.fg(p.muted)),
                                Span::styled(
                                    label.to_owned(),
                                    style.fg(p.accent).add_modifier(Modifier::UNDERLINED),
                                ),
                                Span::styled(format!("]({target})"), style.fg(p.muted)),
                            );
                            consumed = len;
                        }
                    }
                }
                _ => {}
            }

            if consumed == 0 {
                let step = rest.chars().next().map_or(1, char::len_utf8);
                pos = i + step;
                continue;
            }
            if i > 0 {
                out.push(Span::styled(text[..i].to_owned(), style));
            }
            match pieces {
                SmallSpans::None => {}
                SmallSpans::One(a) => out.push(a),
                SmallSpans::Three(a, b, c) => {
                    out.push(a);
                    out.push(b);
                    out.push(c);
                }
            }
            text = &rest[consumed..];
            pos = 0;
        }
        if !text.is_empty() {
            out.push(Span::styled(
                text.to_owned(),
                make_style(bold, italic_star || italic_under, strike),
            ));
        }
    }
}

enum SmallSpans {
    None,
    One(Piece),
    Three(Piece, Piece, Piece),
}

fn parse_fence_open(trimmed: &str) -> Option<(char, usize, &str)> {
    let ch = match trimmed.chars().next()? {
        c @ ('`' | '~') => c,
        _ => return None,
    };
    let len = trimmed.bytes().take_while(|&b| b == ch as u8).count();
    if len < 3 {
        return None;
    }
    let info = trimmed[len..].trim();
    if ch == '`' && info.contains('`') {
        return None;
    }
    Some((ch, len, info))
}

fn is_fence_close(trimmed: &str, open_ch: char, open_len: usize) -> bool {
    let len = trimmed.bytes().take_while(|&b| b == open_ch as u8).count();
    len >= open_len && trimmed[len..].trim().is_empty()
}

fn wrap_code_line(lines: &mut Vec<Row>, raw: &str, width: usize, p: &TuiPalette) {
    let bar = "  ▎ ";
    let bar_w = Span::raw(bar).width();
    let bar_style = Style::default().fg(p.accent).bg(p.surface_alt);
    let code_style = Style::default().fg(p.code_fg).bg(p.surface_alt);
    if raw.is_empty() || width < bar_w + 2 || Span::raw(raw).width() <= width - bar_w {
        let mut row = vec![Span::styled(bar, bar_style)];
        if !raw.is_empty() {
            row.push(Span::styled(raw.to_owned(), code_style));
        }
        lines.push(Line::from(row));
        return;
    }
    let capacity = width - bar_w;
    let mut start = 0usize;
    let mut carried_spaces = 0usize;
    while start < raw.len() {
        let mut used = 0usize;
        let mut end = raw.len();
        for (offset, g) in raw[start..].grapheme_indices(true) {
            let i = start + offset;
            let gw = Span::raw(g).width();
            if used + gw > capacity {
                end = if i == start { i + g.len() } else { i };
                break;
            }
            used += gw;
        }
        let chunk = &raw[start..end];
        let visible = chunk.trim_end_matches(' ');
        let trailing_spaces = chunk.len() - visible.len();
        let mut row = vec![Span::styled(bar, bar_style)];
        let flushed_trailing = start > 0 && visible.is_empty() && end == raw.len();
        if start > 0 {
            // Non-painting empty-span markers tell `selection.rs` how many
            // spaces separate this soft-wrapped chunk from the previous one:
            //   2 empty spans -> "" (0 spaces)
            //   1 empty span  -> " " (1 space)
            //   n+1 empty spans (n >= 2) -> n spaces
            let emitted_spaces = if !visible.is_empty() {
                let s = carried_spaces;
                carried_spaces = 0;
                s
            } else if flushed_trailing {
                // Trailing whitespace-only chunk ending the entire code line:
                // flush all carried + trailing spaces so they are not lost.
                let s = carried_spaces + trailing_spaces;
                carried_spaces = 0;
                s
            } else {
                // Intermediate whitespace-only continuation chunk: keep
                // accumulating spaces for the next chunk and emit the 0-space
                // continuation marker so no spurious `\n` is inserted on copy.
                0
            };
            let markers = match emitted_spaces {
                0 => 2,
                1 => 1,
                n => n + 1,
            };
            for _ in 0..markers {
                row.push(Span::raw(""));
            }
        }
        if !visible.is_empty() {
            row.push(Span::styled(visible.to_owned(), code_style));
        }
        lines.push(Line::from(row));
        if !flushed_trailing {
            carried_spaces += trailing_spaces;
        }
        start = end;
    }
}

fn match_display_math_open(trimmed: &str) -> Option<(DisplayMathCloser, &str)> {
    if let Some(rest) = trimmed.strip_prefix("$$") {
        // Reject `$$$` or currency like `$$100` without whitespace/commands unless closed or empty.
        if rest.starts_with('$') {
            return None;
        }
        return Some((DisplayMathCloser::DoubleDollar, rest));
    }
    if let Some(rest) = trimmed.strip_prefix("\\[") {
        return Some((DisplayMathCloser::Bracket, rest));
    }
    None
}

fn strip_display_math_close(raw: &str, closer: DisplayMathCloser) -> Option<&str> {
    let trimmed = raw.trim_end();
    match closer {
        DisplayMathCloser::DoubleDollar => {
            let before = trimmed.strip_suffix("$$")?;
            if before.ends_with('\\') || before.ends_with('$') {
                return None;
            }
            Some(before)
        }
        DisplayMathCloser::Bracket => trimmed.strip_suffix("\\]"),
    }
}

fn parse_blockquote(trimmed: &str) -> Option<(usize, &str)> {
    if !trimmed.starts_with('>') {
        return None;
    }
    let mut depth = 0usize;
    let mut cur = trimmed;
    while depth < 4 {
        if let Some(after) = cur.strip_prefix('>') {
            depth += 1;
            cur = after.strip_prefix(' ').unwrap_or(after);
            let next_trim = cur.trim_start_matches(' ');
            if next_trim.starts_with('>') {
                cur = next_trim;
            } else {
                break;
            }
        } else {
            break;
        }
    }
    Some((depth, cur))
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let first = match trimmed.as_bytes().first().copied() {
        Some(b @ (b'-' | b'*' | b'_')) => b,
        _ => return false,
    };
    let mut count = 0usize;
    for &b in trimmed.as_bytes() {
        if b == first {
            count += 1;
        } else if b == b' ' {
            continue;
        } else {
            return false;
        }
    }
    count >= 3
}

fn parse_task_checkbox(body: &str) -> Option<(bool, &str)> {
    if let Some(rest) = body.strip_prefix("[ ]") {
        if rest.is_empty() {
            return Some((false, ""));
        }
        if let Some(after) = rest.strip_prefix(' ') {
            return Some((false, after.trim_start()));
        }
    }
    if let Some(rest) = body
        .strip_prefix("[x]")
        .or_else(|| body.strip_prefix("[X]"))
    {
        if rest.is_empty() {
            return Some((true, ""));
        }
        if let Some(after) = rest.strip_prefix(' ') {
            return Some((true, after.trim_start()));
        }
    }
    None
}

fn find_exact_backtick_run(s: &str, target_run: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if run == target_run {
                return Some(i);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

fn has_closing_tilde(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' {
            let step = s
                .get(i + 1..)
                .and_then(|r| r.chars().next())
                .map_or(1, |ch| 1 + ch.len_utf8());
            i += step;
            continue;
        }
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(close) = find_exact_backtick_run(&s[i + run..], run) {
                i += run + close + run;
                continue;
            }
            i += run;
            continue;
        }
        if bytes[i] == b'~'
            && bytes[i + 1] == b'~'
            && bytes.get(i + 2) != Some(&b'~')
            && i > 0
            && !s[..i].ends_with(char::is_whitespace)
        {
            return true;
        }
        i += s[i..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

fn has_closing_single_star(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let step = s
                .get(i + 1..)
                .and_then(|r| r.chars().next())
                .map_or(1, |ch| 1 + ch.len_utf8());
            i += step;
            continue;
        }
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(close) = find_exact_backtick_run(&s[i + run..], run) {
                i += run + close + run;
                continue;
            }
            i += run;
            continue;
        }
        if bytes[i] == b'*' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'*').count();
            if run == 1 && i > 0 && !s[..i].ends_with(char::is_whitespace) {
                return true;
            }
            i += run;
            continue;
        }
        i += s[i..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

fn has_closing_word_underscore(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let step = s
                .get(i + 1..)
                .and_then(|r| r.chars().next())
                .map_or(1, |ch| 1 + ch.len_utf8());
            i += step;
            continue;
        }
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(close) = find_exact_backtick_run(&s[i + run..], run) {
                i += run + close + run;
                continue;
            }
            i += run;
            continue;
        }
        if bytes[i] == b'_' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'_').count();
            if run == 1 && i > 0 && !s[..i].ends_with(char::is_whitespace) {
                let next_boundary = s[i + 1..]
                    .chars()
                    .next()
                    .is_none_or(|c| !c.is_alphanumeric() && c != '_');
                if next_boundary {
                    return true;
                }
            }
            i += run;
            continue;
        }
        i += s[i..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

fn list_item(s: &str) -> Option<(&str, &str)> {
    let (marker, body) = s.split_once(' ')?;
    let marker = match marker {
        "-" | "*" | "+" => "•",
        _ => {
            let n = marker.strip_suffix(['.', ')'])?;
            if n.is_empty() || n.len() > 9 || !n.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            marker
        }
    };
    Some((marker, body.trim_start()))
}

// Balanced parentheses are common in paths. An incomplete streaming token
// stays literal until the closing delimiter arrives.
fn link(s: &str) -> Option<(&str, &str, usize)> {
    let body = s.strip_prefix('[')?;
    let end = body.find(['[', ']'])?;
    if body.as_bytes().get(end) != Some(&b']') {
        return None;
    }
    let dest = body[end..].strip_prefix("](")?;
    let is_local = dest.starts_with("file:///");
    let is_web = dest.starts_with("https://") || dest.starts_with("http://");
    if !is_local && !is_web {
        return None;
    }
    let mut depth = 0;
    for (i, b) in dest.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' if depth == 0 => return Some((&body[..end], &dest[..i], end + i + 4)),
            b')' => depth -= 1,
            b'[' => return None,
            b' ' | b'\t' if is_web => return None,
            _ => {}
        }
    }
    None
}

// Wrap blockquote lines while preserving the left `  ▎ ` bar on every visual row.
fn wrap_quote(
    lines: &mut Vec<Row>,
    spans: Vec<Piece>,
    bar_prefix: &str,
    bar_style: Style,
    width: usize,
) {
    let indent = spans[0].width();
    if width < indent + 4 || spans.iter().map(Span::width).sum::<usize>() <= width {
        lines.push(Line::from(spans));
        return;
    }
    let text: String = spans[1..].iter().map(|s| s.content.as_ref()).collect();
    let capacity = width - indent;
    let mut span_idx = 1usize;
    let mut span_start = 0usize;
    let mut start = 0usize;
    while start < text.len() {
        let mut used = 0usize;
        let mut end = text.len();
        let mut space = None;
        for (offset, g) in text[start..].grapheme_indices(true) {
            let i = start + offset;
            if g == " " && i > start {
                space = Some(i);
            }
            used += Span::raw(g).width();
            if used > capacity {
                end = if i == start {
                    i + g.len()
                } else {
                    space.unwrap_or(i)
                };
                break;
            }
        }
        let mut row = vec![if start == 0 {
            spans[0].clone()
        } else {
            Span::styled(bar_prefix.to_owned(), bar_style)
        }];
        if start > 0 {
            row.push(Span::raw(""));
            if !text[..start].ends_with(' ') {
                row.push(Span::raw(""));
            }
        }
        while span_idx < spans.len() && span_start < end {
            let span = &spans[span_idx];
            let span_end = span_start + span.content.len();
            let left = start.max(span_start);
            let right = end.min(span_end);
            if left < right {
                row.push(Span::styled(text[left..right].to_owned(), span.style));
            }
            if span_end > end {
                break;
            }
            span_start = span_end;
            span_idx += 1;
        }
        lines.push(Line::from(row));
        start = end;
        if text[start..].starts_with(' ') {
            start += 1;
        }
    }
}

// Wrap only overflowing lists. Keep the marker and the first word together,
// and split a long unspaced token at grapheme boundaries.
fn wrap_item(lines: &mut Vec<Row>, spans: Vec<Piece>, width: usize) {
    let indent = spans[0].width();
    if width < indent + 2 || spans.iter().map(Span::width).sum::<usize>() <= width {
        lines.push(Line::from(spans));
        return;
    }
    // Choose breakpoints on the visible text, then slice the styled spans.
    // A style boundary is not a word boundary (e.g. a filename plus a comma).
    let text: String = spans[1..].iter().map(|s| s.content.as_ref()).collect();
    let capacity = width - indent;
    let mut span_idx = 1;
    let mut span_start = 0;
    let mut start = 0;
    while start < text.len() {
        let mut used = 0;
        let mut end = text.len();
        let mut space = None;
        for (offset, g) in text[start..].grapheme_indices(true) {
            let i = start + offset;
            if g == " " && i > start {
                space = Some(i);
            }
            used += Span::raw(g).width();
            if used > capacity {
                end = if i == start {
                    i + g.len()
                } else {
                    space.unwrap_or(i)
                };
                break;
            }
        }
        let mut row = vec![if start == 0 {
            spans[0].clone()
        } else {
            Span::raw(" ".repeat(indent))
        }];
        // Non-painting spans tell selection to undo a hanging indent. A
        // second marker means the wrap split a token without a space.
        if start > 0 {
            row.push(Span::raw(""));
            if !text[..start].ends_with(' ') {
                row.push(Span::raw(""));
            }
        }
        while span_idx < spans.len() && span_start < end {
            let span = &spans[span_idx];
            let span_end = span_start + span.content.len();
            let left = start.max(span_start);
            let right = end.min(span_end);
            if left < right {
                row.push(Span::styled(text[left..right].to_owned(), span.style));
            }
            if span_end > end {
                break;
            }
            span_start = span_end;
            span_idx += 1;
        }
        lines.push(Line::from(row));
        start = end;
        if text[start..].starts_with(' ') {
            start += 1;
        }
    }
}
