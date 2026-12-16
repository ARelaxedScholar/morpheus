//! Display-only Markdown. Keep source text intact for replay, copy and export.
use super::{Line, Modifier, Span, Style, TuiPalette};
use unicode_segmentation::UnicodeSegmentation;

type Row = Line<'static>;
type Piece = Span<'static>;

pub(super) struct Markdown<'a> {
    pub palette: &'a TuiPalette,
    pub width: u16,
    pub details: bool,
}

impl Markdown<'_> {
    pub fn render(&self, lines: &mut Vec<Row>, text: &str) {
        let mut code = false;
        let mut mermaid_buf: Option<Vec<&str>> = None;
        for raw in text.lines() {
            let trimmed = raw.trim_start();
            if let Some(buf) = mermaid_buf.as_mut() {
                if trimmed.starts_with("```") {
                    let src = buf.join("\n");
                    mermaid_buf = None;
                    let p = self.palette;
                    if !self.details {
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
                            continue;
                        }
                    }
                    // Fallback to standard fenced code block when details mode is on
                    // or diagram syntax is unsupported.
                    let mut fallback_code = false;
                    self.line(lines, &mut fallback_code, "```mermaid");
                    for mline in src.lines() {
                        self.line(lines, &mut fallback_code, mline);
                    }
                    self.line(lines, &mut fallback_code, "```");
                    continue;
                }
                buf.push(raw);
                continue;
            }
            if !code {
                if let Some(rest) = trimmed.strip_prefix("```") {
                    if rest.trim().eq_ignore_ascii_case("mermaid") {
                        mermaid_buf = Some(Vec::new());
                        continue;
                    }
                }
            }
            self.line(lines, &mut code, raw);
        }
        // Unclosed streaming mermaid fence: render as normal code until closing ``` arrives.
        if let Some(buf) = mermaid_buf {
            let mut fallback_code = false;
            self.line(lines, &mut fallback_code, "```mermaid");
            for mline in buf {
                self.line(lines, &mut fallback_code, mline);
            }
        }
    }

    pub fn line(&self, lines: &mut Vec<Row>, code: &mut bool, raw: &str) {
        let start = lines.len();
        self.line_inner(lines, code, raw);
        super::normalize_display_lines(&mut lines[start..]);
    }

    fn line_inner(&self, lines: &mut Vec<Row>, code: &mut bool, raw: &str) {
        // Expand tabulation before any width math: a raw `\t` scores 0 columns
        // in `unicode-width` but jumps a tab stop in a terminal, which shifted
        // every column after it and broke list wrapping and selection.
        let raw = super::expand_tabs(raw);
        let raw = raw.trim_end_matches([' ', '\r']);
        let p = self.palette;
        let trimmed = raw.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            *code = !*code;
            if *code {
                let lang = rest.trim();
                let label = if lang.is_empty() { "code" } else { lang };
                lines.push(Line::styled(
                    format!("  ▎ {label}"),
                    Style::default().fg(p.muted).bg(p.surface_alt),
                ));
            }
            return;
        }
        if *code {
            lines.push(Line::from(vec![
                Span::styled("  ▎ ", Style::default().fg(p.accent).bg(p.surface_alt)),
                Span::styled(
                    raw.to_owned(),
                    Style::default().fg(p.code_fg).bg(p.surface_alt),
                ),
            ]));
            return;
        }
        if trimmed.is_empty() {
            if lines.last().is_none_or(|line| !line.spans.is_empty()) {
                lines.push(Line::default());
            }
            return;
        }
        let hashes = trimmed.bytes().take_while(|b| *b == b'#').count();
        let heading = (1..=6).contains(&hashes) && trimmed[hashes..].starts_with(' ');
        let mut base = Style::default().fg(p.text);
        let mut prefix = "  ".to_string();
        let mut list = false;
        let body = if heading {
            base = base.fg(p.accent).add_modifier(Modifier::BOLD);
            trimmed[hashes..].trim_start()
        } else if let Some((marker, body)) = list_item(trimmed) {
            list = true;
            let indent = (raw.len() - trimmed.len()).min(16);
            prefix.push_str(&" ".repeat(indent));
            prefix.push_str(marker);
            prefix.push(' ');
            body
        } else {
            raw
        };
        let mut spans = vec![Span::styled(prefix, Style::default().fg(p.accent_alt))];
        self.inline(&mut spans, body, base);
        if list {
            wrap_item(lines, spans, self.width as usize)
        } else {
            lines.push(Line::from(spans));
        }
    }

    fn inline(&self, out: &mut Vec<Piece>, mut text: &str, base: Style) {
        let p = self.palette;
        let mut bold = false;

        let mut pos = 0;
        while let Some(off) = text[pos..].find(['`', '*', '[']) {
            let i = pos + off;
            let rest = &text[i..];
            let style = if bold {
                base.add_modifier(Modifier::BOLD)
            } else {
                base
            };
            let mut consumed = 0;
            let mut piece = None;
            if let Some(after) = rest.strip_prefix('`') {
                if let Some(end) = after.find('`') {
                    consumed = end + 2;
                    piece = Some(Span::styled(
                        after[..end].to_owned(),
                        style.fg(p.code_fg).bg(p.surface_alt),
                    ));
                }
            } else if rest.starts_with("**") && (bold || rest[2..].contains("**")) {
                bold = !bold;
                consumed = 2;
            } else if let Some((label, target, len)) = link(rest) {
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
                    piece = Some(Span::styled(display, style.fg(p.code_fg)));
                    consumed = len;
                }
            }
            if consumed == 0 {
                pos = i + 1;
                continue;
            }
            if i > 0 {
                out.push(Span::styled(text[..i].to_owned(), style));
            }
            if let Some(piece) = piece {
                out.push(piece);
            }
            text = &rest[consumed..];
            pos = 0;
        }
        if !text.is_empty() {
            out.push(Span::styled(
                text.to_owned(),
                if bold {
                    base.add_modifier(Modifier::BOLD)
                } else {
                    base
                },
            ));
        }
    }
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
    let dest = body[end..].strip_prefix("](")?;
    if !dest.starts_with("file:///") {
        return None;
    }
    let mut depth = 0;
    for (i, b) in dest.bytes().enumerate() {
        match b {
            b'(' => depth += 1,
            b')' if depth == 0 => return Some((&body[..end], &dest[..i], end + i + 4)),
            b')' => depth -= 1,
            b'[' => return None,
            _ => {}
        }
    }
    None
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
