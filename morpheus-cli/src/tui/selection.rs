//! Mouse selection uses transcript rows, not screen positions. Capture only
//! during a drag. Retain rows swept out of the viewport until release.
use super::{borrow_line, wrapped_single_line_count};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Color,
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
    Frame,
};
use std::collections::BTreeMap;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Default)]
struct Row {
    text: String,
    gutter: usize,
    // The delimiter before this visual row. A soft wrap can split a word.
    before: String,
}

// (absolute row, viewport-relative column), in reading order.
type Point = (usize, usize);

pub(super) struct TextSelection {
    anchor: Point,
    head: Point,
    rows: BTreeMap<usize, Row>,
    pub dragging: bool,
    pub edge: i8,
    pub width: u16,
}

fn point(rect: Rect, top: usize, col: u16, row: u16) -> Point {
    (
        top + usize::from(
            row.saturating_sub(rect.y)
                .min(rect.height.saturating_sub(1)),
        ),
        usize::from(col.saturating_sub(rect.x).min(rect.width.saturating_sub(1))),
    )
}

impl TextSelection {
    pub fn new(rect: Rect, top: usize, col: u16, row: u16) -> Self {
        let anchor = point(rect, top, col, row);
        Self {
            anchor,
            head: anchor,
            rows: BTreeMap::new(),
            dragging: true,
            edge: 0,
            width: rect.width,
        }
    }
    pub fn drag(&mut self, rect: Rect, top: usize, col: u16, row: u16) {
        self.head = point(rect, top, col, row);
        self.edge = if row < rect.y {
            -1
        } else if row >= rect.bottom() {
            1
        } else {
            0
        };
    }
    pub fn scroll(&mut self, old: usize, new: usize) {
        self.head.0 = self.head.0.saturating_sub(old) + new;
    }
    pub fn finish(&mut self) -> String {
        self.dragging = false;
        self.edge = 0;
        let text = self.extract();
        self.rows.clear();
        text
    }
    fn extract(&self) -> String {
        if self.anchor == self.head {
            return String::new();
        }
        let (a, b) = (self.anchor.min(self.head), self.anchor.max(self.head));
        let mut out = String::new();
        let last = self.rows.last_key_value().map_or(0, |(idx, _)| *idx);
        for index in a.0..=b.0.min(last) {
            let Some(row) = self.rows.get(&index) else {
                return String::new();
            };
            if index > a.0 {
                out.push_str(&row.before);
            }
            let left = if index == a.0 { a.1 } else { 0 }.max(row.gutter);
            let right = if index == b.0 { b.1 } else { usize::MAX };
            let mut x = 0;
            for g in row.text.graphemes(true) {
                let next = x + Span::raw(g).width();
                if x > right {
                    break;
                }
                if next > left {
                    out.push_str(g);
                }
                x = next;
            }
        }
        out.trim_matches('\n').to_owned()
    }
    fn capture(&mut self, buf: &Buffer, rect: Rect, top: usize, skip: usize, lines: &[Line<'_>]) {
        if !self.dragging || rect.is_empty() {
            return;
        }
        let mut offset = 0;
        for line in lines {
            if offset >= skip + rect.height as usize {
                break;
            }
            let count = wrapped_single_line_count(line, rect.width);
            let first = skip.saturating_sub(offset);
            if first >= count {
                offset += count;
                continue;
            }
            let prefix = line.spans.first().map(|s| s.content.as_ref()).unwrap_or("");
            let user = prefix == "▎ "
                && line.spans.get(1).is_some_and(|s| {
                    matches!(s.content.as_ref(), "you" | "you  " | "     " | "      ")
                });
            let continuation = prefix.len() >= 4
                && prefix.bytes().all(|c| c == b' ')
                && line.spans.get(1).is_some_and(|s| s.content.is_empty());
            let gutter = if user {
                line.spans
                    .iter()
                    .take(line.spans.len() - 1)
                    .map(Span::width)
                    .sum()
            } else if continuation || matches!(prefix, "  ▎ " | "▎ " | "  ") {
                Span::raw(prefix).width()
            } else if prefix.starts_with("  ") && prefix.ends_with(' ') && line.spans.len() > 1 {
                2
            } else {
                0
            };
            let source = if count > 1 {
                line.to_string()
            } else {
                String::new()
            };
            let mut remaining = source.as_str();
            for part in first..count {
                let r = offset + part - skip;
                if r >= rect.height as usize {
                    return;
                }
                let y = rect.y + r as u16;
                let mut text = String::with_capacity(rect.width as usize);
                let mut col = rect.x;
                while col < rect.right() {
                    let symbol = buf[(col, y)].symbol();
                    text.push_str(symbol);
                    col += Span::raw(symbol).width().max(1) as u16;
                }
                text.truncate(text.trim_end_matches(' ').len());
                let before = if part == 0 {
                    if continuation {
                        if line.spans.get(2).is_some_and(|s| s.content.is_empty()) {
                            ""
                        } else {
                            " "
                        }
                    } else {
                        "\n"
                    }
                } else {
                    ""
                };
                let mut before = before.to_string();
                if count > 1 && !text.is_empty() {
                    if let Some(at) = remaining.find(&text) {
                        if part > first && remaining[..at].chars().all(char::is_whitespace) {
                            before = remaining[..at].to_string();
                        }
                        remaining = &remaining[at + text.len()..];
                        if part == 0 {
                            // A narrow pane can wrap immediately after a gutter.
                            let missing = gutter.saturating_sub(Span::raw(text.as_str()).width());
                            let spaces = remaining
                                .bytes()
                                .take(missing)
                                .take_while(|b| *b == b' ')
                                .count();
                            remaining = &remaining[spaces..];
                        }
                    }
                }
                if part == first && first > 0 {
                    if let Some(previous) = self.rows.get(&(top + r)) {
                        before.clone_from(&previous.before);
                    }
                }
                self.rows.insert(
                    top + r,
                    Row {
                        text,
                        gutter: if part == 0 { gutter } else { 0 },
                        before,
                    },
                );
            }
            offset += count;
        }
    }
    pub fn highlight(&self, buf: &mut Buffer, rect: Rect, top: usize, bg: Color, fg: Color) {
        if self.anchor == self.head {
            return;
        }
        let (a, b) = (self.anchor.min(self.head), self.anchor.max(self.head));
        for y in rect.y..rect.bottom() {
            let index = top + (y - rect.y) as usize;
            if index < a.0 || index > b.0 {
                continue;
            }
            let mut x = rect.x;
            while x < rect.right() {
                let width = Span::raw(buf[(x, y)].symbol()).width().max(1) as u16;
                let start = (x - rect.x) as usize;
                if (index, start + width as usize - 1) >= a && (index, start) <= b {
                    for c in x..(x + width).min(rect.right()) {
                        buf[(c, y)].set_bg(bg).set_fg(fg);
                    }
                }
                x += width;
            }
        }
    }
}

pub(super) fn paint_transcript(
    frame: &mut Frame,
    lines: Vec<Line<'_>>,
    rect: Rect,
    top: usize,
    skip: u16,
    selection: &mut Option<TextSelection>,
) {
    if selection.as_ref().is_some_and(|s| s.width != rect.width) {
        *selection = None;
    }
    if let Some(sel) = selection.as_mut().filter(|s| s.dragging) {
        let painted = lines.iter().map(borrow_line).collect::<Vec<_>>();
        frame.render_widget(
            Paragraph::new(painted)
                .wrap(Wrap { trim: false })
                .scroll((skip, 0)),
            rect,
        );
        sel.capture(frame.buffer_mut(), rect, top, skip as usize, &lines);
    } else {
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .scroll((skip, 0)),
            rect,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{Markdown, TuiPalette};
    use ratatui::{backend::TestBackend, Terminal};
    fn select(lines: Vec<Line<'static>>, width: u16, from: (u16, u16), to: (u16, u16)) -> String {
        let rect = Rect::new(0, 0, width, 20);
        let mut terminal = Terminal::new(TestBackend::new(width, 20)).unwrap();
        let mut sel = Some(TextSelection::new(rect, 0, from.0, from.1));
        terminal
            .draw(|f| paint_transcript(f, lines.clone(), rect, 0, 0, &mut sel))
            .unwrap();
        let mut sel = sel.unwrap();
        sel.drag(rect, 0, to.0, to.1);
        sel.finish()
    }
    fn markdown(s: &str, w: u16) -> Vec<Line<'static>> {
        let mut lines = vec![];
        Markdown {
            palette: &TuiPalette::morpheus(),
            details: false,
            width: w,
        }
        .render(&mut lines, s);
        lines
    }
    #[test]
    fn reverse_selection_preserves_code_indentation_and_hard_breaks() {
        let src = "fn main() {\n    println!(\"a very long message here\");\n\n    done();\n}";
        for w in [17, 24, 60] {
            let rows = markdown(&format!("```rust\n{src}\n```"), w);
            assert_eq!(select(rows, w, (w - 1, 19), (0, 1)), src, "width {w}");
        }
    }
    #[test]
    fn wide_emoji_and_partial_endpoints_are_whole() {
        let rows = markdown("a中👩‍💻b\nsecond", 30);
        assert_eq!(select(rows.clone(), 30, (4, 0), (6, 0)), "中👩‍💻");
        assert_eq!(select(rows, 30, (3, 1), (4, 0)), "中👩‍💻b\nse");
    }
    #[test]
    fn lists_and_long_urls_reassemble() {
        let s = "1. Test the very long argument /src/aaaaaaaaaaaaaaa/bbbbbbbbbbb.ts\n2. Done";
        let rows = markdown(s, 16);
        assert_eq!(select(rows, 16, (0, 0), (15, 19)), s);
        let s = "Run cargo test --workspace https://example.org/long-path/file.rs and continue";
        for w in [15, 20, 40] {
            assert_eq!(select(markdown(s, w), w, (0, 0), (w - 1, 19)), s);
        }
    }
    #[test]
    fn scrolled_drag_keeps_rows_across_viewports() {
        let rect = Rect::new(0, 0, 20, 3);
        let mut terminal = Terminal::new(TestBackend::new(20, 3)).unwrap();
        let mut sel = Some(TextSelection::new(rect, 70000, 0, 0));
        for top in [70000, 70002, 70004] {
            let lines: Vec<_> = (top..top + 3).map(|n| Line::from(n.to_string())).collect();
            terminal
                .draw(|f| paint_transcript(f, lines.clone(), rect, top, 0, &mut sel))
                .unwrap();
        }
        let mut sel = sel.unwrap();
        sel.drag(rect, 70004, 10, 2);
        assert_eq!(
            sel.finish(),
            "70000\n70001\n70002\n70003\n70004\n70005\n70006"
        );
    }
    #[test]
    fn no_copy_for_click_and_no_gutter_for_user() {
        let rows = vec![
            Line::from(vec!["▎ ".into(), "you  ".into(), "hello".into()]),
            Line::from(vec!["▎ ".into(), "     ".into(), "  world".into()]),
        ];
        assert_eq!(select(rows.clone(), 24, (8, 0), (8, 0)), "");
        assert_eq!(select(rows, 24, (0, 0), (23, 1)), "hello\n  world");
    }
}
