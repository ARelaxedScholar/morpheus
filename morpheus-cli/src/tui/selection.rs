//! Mouse selection uses transcript rows, not screen positions. Capture only
//! during a drag. Retain rows swept out of the viewport until release.
//!
//! Copy text is reconstructed from the transcript `Line`s and the shared
//! visual-row wrapper ([`super::wrap`]) — never from painted cells. Reading the
//! buffer lost tabs (zero width), trailing blanks and centred-alignment padding,
//! and a `find`-based reassembly could glue repeated words together. Here each
//! visual row carries its source slice, the whitespace the wrapper dropped at a
//! soft break, and its own chrome width, so a drag reproduces exactly the text
//! the operator read.
use super::wrap;
use super::{borrow_line, wrapped_single_line_count};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
    Frame,
};
use std::collections::BTreeMap;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Default)]
struct Row {
    /// Source text painted on this visual row (tab-free, trailing blanks
    /// already trimmed by the producer). `gutter` columns at its start are
    /// chrome and skipped on extraction.
    text: String,
    /// Chrome columns at the start of this visual row that must not be copied.
    gutter: usize,
    /// What separates this row from the previous one: a soft-wrap gap (`" "`),
    /// a hard newline (`"\n"`), or nothing (`""`) when a wrap split a token.
    before: String,
}

// (absolute row, viewport-relative column), in reading order.
type Point = (usize, usize);

pub(super) struct TextSelection {
    anchor: Point,
    head: Point,
    rows: BTreeMap<usize, Row>,
    /// Left chrome column count per captured visual row, kept across `finish()`
    /// so post-release highlight bounds match the exact selectable text.
    gutters: BTreeMap<usize, usize>,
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

/// Glyphs that mark the transcript's left chrome (accent bars and rules).
const BAR_GLYPHS: &[char] = &['▎', '│', '┃', '║', '═', '─', '━'];
/// Short words that live inside the chrome, not in the copyable text.
const LABEL_WORDS: &[&str] = &["you", "◈", "⚡", "◆", "◇"];

/// Columns of leading chrome on a logical transcript line.
///
/// The renderer builds every row as `prefix + content`; stripping the prefix is
/// safe as long as it never eats real indentation. A bar (`▎ `, `  ▎ `, `│  `)
/// or a constructed margin (`  `, `    `, wrapped-list indents) is chrome. The
/// user label (`you  `) and its padding are chrome too; text after them keeps
/// its own leading spaces so code/command indentation survives.
fn line_chrome(line: &Line<'_>) -> usize {
    let Some(first) = line.spans.first().map(|span| span.content.as_ref()) else {
        return 0;
    };
    let lead = first.bytes().take_while(|byte| *byte == b' ').count();
    let rest = &first[lead..];
    if rest
        .chars()
        .next()
        .is_some_and(|ch| BAR_GLYPHS.contains(&ch))
    {
        // Consume the bar/rule run and the spaces that follow it.
        let mut cols = lead;
        let mut tail = rest;
        while let Some(ch) = tail.chars().next() {
            if BAR_GLYPHS.contains(&ch) || ch == ' ' {
                cols += 1;
                tail = &tail[ch.len_utf8()..];
            } else {
                break;
            }
        }
        // A short label directly after a leading bar (`▎ you  `) is chrome.
        // Only for a bar in the first cell: `  ▎ ` prefixes code blocks whose
        // content may legitimately be the word `you`.
        let mut spans = line.spans.iter().skip(1);
        if lead == 0 && tail.is_empty() {
            if let Some(span) = spans.next() {
                let content = span.content.as_ref();
                if LABEL_WORDS.contains(&content.trim()) && !content.trim().is_empty() {
                    cols += Span::raw(content).width();
                    // Exactly one padding or handoff badge may follow the
                    // label; anything else is real content.
                    if let Some(badge) = spans.next() {
                        let badge = badge.content.as_ref();
                        let padding = !badge.is_empty()
                            && badge.len() <= 6
                            && badge.chars().all(|ch| ch == ' ');
                        if padding || matches!(badge.trim(), "◈" | "⚡") {
                            cols += Span::raw(badge).width();
                        }
                    }
                } else if !content.is_empty()
                    && content.len() <= 6
                    && content.chars().all(|ch| ch == ' ')
                {
                    // Continuation rows of a user message: `▎      `.
                    cols += Span::raw(content).width();
                }
            }
        }
        return cols;
    }
    // No bar: a constructed margin. Only the first span is a prefix, so real
    // leading spaces in the content span are preserved.
    if lead >= 2 {
        lead
    } else {
        0
    }
}

/// Separator carried by a pre-wrapped list, blockquote, or code continuation row.
///
/// `wrap_item`, `wrap_quote`, and `wrap_code_line` emit non-painting empty spans
/// right after the chrome prefix:
/// - 1 empty span -> `" "` (1 space)
/// - 2 empty spans -> `""` (mid-token, 0 spaces)
/// - `n + 1` empty spans (`n >= 2`) -> `n` spaces (preserves multi-space runs
///   and leading indentation across soft-wrapped code chunks)
fn continuation_separator(line: &Line<'_>) -> Option<String> {
    let spans = &line.spans;
    let first = spans.first()?.content.as_ref();
    let is_prefix = !first.is_empty()
        && (first.bytes().all(|byte| byte == b' ')
            || first.chars().all(|ch| ch == ' ' || ch == '▎'));
    if !is_prefix {
        return None;
    }
    let empty_count = spans
        .iter()
        .skip(1)
        .take_while(|span| span.content.is_empty())
        .count();
    match empty_count {
        0 => None,
        1 => Some(" ".to_owned()),
        2 => Some(String::new()),
        n => Some(" ".repeat(n - 1)),
    }
}

/// Byte offset of the first grapheme after `columns` display columns.
fn chrome_end(text: &str, columns: usize) -> usize {
    if columns == 0 {
        return 0;
    }
    let mut used = 0usize;
    for (index, grapheme) in text.grapheme_indices(true) {
        if used >= columns {
            return index;
        }
        used += Span::raw(grapheme).width();
    }
    text.len()
}

fn columns_between(text: &str, start: usize, end: usize) -> usize {
    if start >= end {
        return 0;
    }
    text.get(start..end)
        .unwrap_or_default()
        .graphemes(true)
        .map(|grapheme| Span::raw(grapheme).width())
        .sum()
}

impl TextSelection {
    pub fn new(rect: Rect, top: usize, col: u16, row: u16) -> Self {
        let anchor = point(rect, top, col, row);
        Self {
            anchor,
            head: anchor,
            rows: BTreeMap::new(),
            gutters: BTreeMap::new(),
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
        let (anchor, head) = (self.anchor.min(self.head), self.anchor.max(self.head));
        let Some((&last, _)) = self.rows.last_key_value() else {
            return String::new();
        };
        // A drag may end past the last rendered row (blank viewport space, an
        // empty transcript tail). Clamp to what exists instead of dropping the
        // whole selection.
        let end = head.0.min(last);
        if anchor.0 > end {
            return String::new();
        }
        let mut out = String::new();
        for index in anchor.0..=end {
            if index > anchor.0 {
                // Missing rows (never painted, e.g. skipped between scroll
                // steps) read as blank lines rather than failing the copy.
                let before = self
                    .rows
                    .get(&index)
                    .map_or("\n", |row| row.before.as_str());
                if !out.is_empty() || before != "\n" {
                    out.push_str(before);
                }
            }
            let Some(row) = self.rows.get(&index) else {
                continue;
            };
            let left = if index == anchor.0 { anchor.1 } else { 0 };
            let right = if index == head.0 { head.1 } else { usize::MAX };
            let mut x = 0usize;
            for grapheme in row.text.graphemes(true) {
                let next = x + Span::raw(grapheme).width();
                if x < row.gutter {
                    x = next;
                    continue;
                }
                if x > right {
                    break;
                }
                if next > left {
                    out.push_str(grapheme);
                }
                x = next;
            }
        }
        out.trim_matches('\n').to_owned()
    }
    fn capture(&mut self, rect: Rect, top: usize, skip: usize, lines: &[Line<'_>]) {
        if !self.dragging || rect.is_empty() {
            return;
        }
        let height = rect.height as usize;
        let mut offset = 0usize;
        for line in lines {
            if offset >= skip + height {
                break;
            }
            let count = wrapped_single_line_count(line, rect.width).max(1);
            let first = skip.saturating_sub(offset);
            if first >= count {
                offset += count;
                continue;
            }
            let (display, rows) = wrap::visual_rows_with_text(line, rect.width);
            debug_assert!(
                !display.contains('\t'),
                "transcript rows must be tab-free before capture: {display:?}"
            );
            let chrome_end = chrome_end(&display, line_chrome(line));
            let separator = continuation_separator(line).unwrap_or_else(|| "\n".to_owned());
            for part in first..count {
                let relative = offset + part - skip;
                if relative >= height {
                    return;
                }
                let Some(row) = rows.get(part).copied() else {
                    break;
                };
                let mut text = display
                    .get(row.start..row.end)
                    .unwrap_or_default()
                    .to_owned();
                if part + 1 == count {
                    // Last defence against a producer that still pads a row.
                    text.truncate(text.trim_end_matches([' ', '\t']).len());
                }
                let gutter = if chrome_end > row.start {
                    columns_between(&display, row.start, row.end.min(chrome_end))
                } else {
                    0
                };
                let before = if part == 0 {
                    separator.to_owned()
                } else {
                    // A narrow pane can wrap inside the gutter itself: the
                    // dropped whitespace after `▎` is chrome, not content.
                    let gap_start = rows[part - 1].end.max(chrome_end.min(row.start));
                    display
                        .get(gap_start..row.start)
                        .unwrap_or_default()
                        .to_owned()
                };
                self.gutters.insert(top + relative, gutter);
                self.rows.insert(
                    top + relative,
                    Row {
                        text,
                        gutter,
                        before,
                    },
                );
            }
            offset += count;
        }
    }
    pub fn highlight(&self, buf: &mut Buffer, rect: Rect, top: usize, bg: Option<Color>) {
        if self.anchor == self.head {
            return;
        }
        let rect = rect.intersection(buf.area);
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        let (a, b) = (self.anchor.min(self.head), self.anchor.max(self.head));
        let width = usize::from(rect.width);
        for y in rect.y..rect.bottom() {
            let index = top + (y - rect.y) as usize;
            if index < a.0 || index > b.0 {
                continue;
            }
            let gutter = self.gutters.get(&index).copied().unwrap_or(0).min(width);
            // Clamp highlight to actual text content so trailing empty cells
            // and blank lines do not turn into full-width solid bars.
            let mut content_end: Option<usize> = None;
            let mut col = gutter;
            while col < width {
                let x = rect.x + col as u16;
                let sym = buf[(x, y)].symbol();
                let cell_w = Span::raw(sym).width().max(1);
                if !sym.trim().is_empty() {
                    content_end = Some((col + cell_w - 1).min(width - 1));
                }
                col += cell_w;
            }
            let Some(last_content) = content_end else {
                continue;
            };
            let row_left = if index == a.0 {
                a.1.max(gutter)
            } else {
                gutter
            };
            let row_right = if index == b.0 {
                b.1.min(last_content)
            } else {
                last_content
            };
            if row_left > row_right {
                continue;
            }
            let mut x = rect.x;
            while x < rect.right() {
                let cell_w = Span::raw(buf[(x, y)].symbol()).width().max(1) as u16;
                let start = (x - rect.x) as usize;
                let end = start + cell_w as usize - 1;
                if end >= row_left && start <= row_right {
                    for c in x..(x + cell_w).min(rect.right()) {
                        let cell = &mut buf[(c, y)];
                        if let Some(bg_color) = bg {
                            cell.set_bg(bg_color);
                        } else {
                            cell.set_style(Style::default().add_modifier(Modifier::REVERSED));
                        }
                    }
                }
                x += cell_w;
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
        sel.capture(rect, top, skip as usize, &lines);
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

    fn select_with_height(
        lines: Vec<Line<'static>>,
        width: u16,
        height: u16,
        from: (u16, u16),
        to: (u16, u16),
    ) -> String {
        let rect = Rect::new(0, 0, width, height);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut sel = Some(TextSelection::new(rect, 0, from.0, from.1));
        terminal
            .draw(|f| paint_transcript(f, lines.clone(), rect, 0, 0, &mut sel))
            .unwrap();
        let mut sel = sel.unwrap();
        sel.drag(rect, 0, to.0, to.1);
        sel.finish()
    }
    fn select(lines: Vec<Line<'static>>, width: u16, from: (u16, u16), to: (u16, u16)) -> String {
        select_with_height(lines, width, 20, from, to)
    }
    fn total_rows(lines: &[Line<'static>], width: u16) -> u16 {
        lines
            .iter()
            .map(|line| wrapped_single_line_count(line, width))
            .sum::<usize>()
            .max(1) as u16
    }
    /// Drag from the first to the last painted row of a whole transcript.
    fn select_all(lines: Vec<Line<'static>>, width: u16) -> String {
        let height = total_rows(&lines, width);
        select_with_height(lines, width, height, (0, 0), (width - 1, height - 1))
    }
    fn screen(lines: &[Line<'_>], width: u16) -> String {
        let backend = TestBackend::new(width, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                let rect = Rect::new(0, 0, width, 20);
                f.render_widget(
                    Paragraph::new(lines.to_vec()).wrap(Wrap { trim: false }),
                    rect,
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..20 {
            for x in 0..width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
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
    fn assert_paste_ready(text: &str) {
        assert!(!text.contains('\t'), "raw tab in copy: {text:?}");
        assert!(!text.contains('▎'), "chrome bar in copy: {text:?}");
        assert!(!text.contains('│'), "chrome bar in copy: {text:?}");
        for line in text.lines() {
            assert_eq!(
                line.trim_end_matches(' '),
                line,
                "silent trailing space in copy: {text:?}"
            );
        }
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
    fn scrolled_drag_over_real_entries_drops_chrome_across_viewports() {
        use crate::tui::{
            compose_transcript_view, render_entry, wrapped_line_count, EntryKind, HistoryViewMode,
        };

        let p = TuiPalette::morpheus();
        let width = 22u16;
        let viewport_h = 3usize;
        let texts = [
            "first entry with a /very/long/wrapped/path/file.rs tail",
            "third entry\twith a tab",
            "fifth\nsixth",
        ];
        let mut entries = Vec::new();
        let mut heights = Vec::new();
        for text in texts {
            let mut rendered = Vec::new();
            render_entry(
                &mut rendered,
                &EntryKind::User {
                    text: text.into(),
                    expanded: None,
                },
                &p,
                false,
                HistoryViewMode::Full,
                width,
            );
            let height = wrapped_line_count(&rendered, width).saturating_add(1);
            heights.push((width, height));
            entries.push(rendered);
        }
        let history_rows: usize = heights.iter().map(|(_, height)| height).sum();
        let max_scroll = history_rows.saturating_sub(viewport_h);
        assert!(max_scroll > 3, "the transcript must span viewports");

        let rect = Rect::new(0, 0, width, viewport_h as u16);
        let mut terminal = Terminal::new(TestBackend::new(width, viewport_h as u16)).unwrap();
        let mut sel = Some(TextSelection::new(rect, 0, 0, 0));
        for view_start in 0..=max_scroll {
            let (lines, skipped) = compose_transcript_view(
                &[],
                0,
                &entries,
                &heights,
                history_rows,
                Vec::new(),
                view_start,
                viewport_h,
            );
            let skip = (view_start - skipped) as u16;
            terminal
                .draw(|f| paint_transcript(f, lines, rect, view_start, skip, &mut sel))
                .unwrap();
        }
        let mut sel = sel.unwrap();
        sel.drag(rect, max_scroll, width - 1, (viewport_h - 1) as u16);
        let copied = sel.finish();
        assert_eq!(
            copied,
            "first entry with a /very/long/wrapped/path/file.rs tail\n\n\
             third entry  with a tab\n\nfifth\nsixth",
            "scrolled drag must keep every row and strip the `▎ you` chrome"
        );
        assert_paste_ready(&copied);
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

    #[test]
    fn tabs_expand_to_stops_so_no_control_byte_reaches_a_cell() {
        let makefile = "all:\tbuild test\n\tcargo test --workspace\n";
        let rows = markdown(&format!("```make\n{makefile}```"), 80);
        let painted = screen(&rows, 80);
        assert!(!painted.contains('\t'), "raw tab painted: {painted:?}");
        let copied = select_all(rows, 80);
        assert_eq!(
            copied,
            "make\nall:    build test\n    cargo test --workspace"
        );
        assert_paste_ready(&copied);
    }

    #[test]
    fn tabbed_code_and_tsv_reassemble_across_narrow_widths() {
        let go = "func main() {\n\tif true {\n\t\tfmt.Println(\"hi\")\n\t}\n}";
        for width in [18, 24, 40, 100] {
            let rows = markdown(&format!("```go\n{go}\n```"), width);
            assert!(!screen(&rows, width).contains('\t'), "width {width}");
            let expected =
                "go\nfunc main() {\n    if true {\n        fmt.Println(\"hi\")\n    }\n}";
            assert_eq!(select_all(rows, width), expected, "width {width}");
        }
        let tsv = "name\tage\tcity\nana\t31\tlisbon\nbo\t42\toslo";
        for width in [16, 28, 60] {
            let rows = markdown(&format!("```text\n{tsv}\n```"), width);
            // Tab stops are four columns apart, so each tab expands to the
            // number of spaces that lands exactly on the next stop.
            let expanded: Vec<String> = tsv
                .lines()
                .map(|line| crate::tui::expand_tabs(line).into_owned())
                .collect();
            let expected = format!("text\n{}", expanded.join("\n"));
            assert_eq!(select_all(rows, width), expected, "width {width}");
        }
    }

    #[test]
    fn padded_code_blocks_never_capture_trailing_blanks() {
        let src = "let a = 1;   \nlet b = 2;\t\n";
        let rows = markdown(&format!("```rust\n{src}```"), 60);
        let copied = select_all(rows, 60);
        assert_eq!(copied, "rust\nlet a = 1;\nlet b = 2;");
        assert_paste_ready(&copied);
    }

    #[test]
    fn multi_line_shell_command_reassembles_at_every_width() {
        let command = concat!(
            "cargo run -p morpheus-cli -- \\\n",
            "  --tab nightly \\\n",
            "  --provider https://api.example.org/v1/very/long/path/segments/chat/completions \\\n",
            "  --model deepseek-flash\n",
            "make -C crates/core test \\\n",
            "  TESTS='a b c'"
        );
        for width in [24, 32, 48, 120] {
            let rows = markdown(&format!("```sh\n{command}\n```"), width);
            let copied = select_all(rows, width);
            let body = copied.strip_prefix("sh\n").expect("code fence label");
            assert_eq!(body, command, "width {width}");
            assert_paste_ready(&copied);
        }
    }

    #[test]
    fn repeated_tokens_soft_wrap_without_gluing_or_duplicating() {
        let line = "test test test test test test test test";
        for width in [12, 17, 23, 40] {
            let rows = markdown(line, width);
            assert_eq!(select_all(rows, width), line, "width {width}");
        }
        let tokens = "aaaa aaaa aaaa aaaa aaaa aaaa aaaa";
        for width in [10, 15, 21] {
            assert_eq!(select_all(markdown(tokens, width), width), tokens);
        }
    }

    #[test]
    fn selection_starting_in_the_gutter_and_past_the_line_end() {
        let rows = vec![
            Line::from(vec!["▎ ".into(), "you  ".into(), "cargo fmt".into()]),
            Line::from(vec!["▎ ".into(), "     ".into(), "  --check".into()]),
        ];
        // Start inside the gutters, end beyond the last glyph of the last row.
        assert_eq!(select(rows, 24, (1, 0), (23, 1)), "cargo fmt\n  --check");
    }

    #[test]
    fn blank_lines_and_blank_rows_keep_their_place() {
        let src = "one\n\ntwo\n\n\nthree";
        for width in [10, 40] {
            let rows = markdown(&format!("```text\n{src}\n```"), width);
            let copied = select_all(rows, width);
            assert_eq!(copied, format!("text\n{src}"), "width {width}");
        }
    }

    #[test]
    fn drag_past_the_transcript_end_copies_the_tail_instead_of_nothing() {
        let rows = markdown("first\nsecond", 40);
        // Rows 2..19 are empty viewport space: the copy must keep the last row.
        assert_eq!(select(rows, 40, (0, 0), (39, 19)), "first\nsecond");
        // Starting inside that empty space selects nothing.
        assert_eq!(select(markdown("first", 40), 40, (0, 12), (39, 19)), "");
    }

    #[test]
    fn user_and_system_chrome_is_stripped_but_content_indent_survives() {
        let p = TuiPalette::morpheus();
        let mut user = vec![];
        crate::tui::render_entry(
            &mut user,
            &crate::tui::EntryKind::User {
                text: "echo hi\n  indented".into(),
                expanded: None,
            },
            &p,
            false,
            crate::tui::HistoryViewMode::Full,
            80,
        );
        assert_eq!(select_all(user, 80), "echo hi\n  indented");

        let mut system = vec![];
        crate::tui::render_entry(
            &mut system,
            &crate::tui::EntryKind::System {
                title: "notice".into(),
                body: "plain\ttabbed".into(),
                tone: crate::tui::SystemTone::Accent,
            },
            &p,
            false,
            crate::tui::HistoryViewMode::Full,
            80,
        );
        let copied = select_all(system, 80);
        // Tab stops are absolute columns: after `▎ plain` the tab lands on the
        // next four-column stop, so the visible (and copied) gap is one space.
        assert_eq!(copied, "notice\nplain tabbed");
        assert_paste_ready(&copied);
    }

    #[test]
    fn highlight_hugs_selectable_text_and_preserves_foreground() {
        let p = TuiPalette::morpheus();
        let sel_bg = p.selection_bg().expect("rgb theme produces tinted bg");
        let lines = vec![
            Line::from(vec![
                Span::styled("▎ ", Style::default().fg(p.accent)),
                Span::styled("you  ", Style::default().fg(p.muted)),
                Span::styled("hello", Style::default().fg(p.code_fg)),
            ]),
            Line::default(),
            Line::from(vec![
                Span::raw("  "),
                Span::styled("world", Style::default().fg(p.text)),
            ]),
        ];
        let rect = Rect::new(0, 0, 24, 4);
        let mut terminal = Terminal::new(TestBackend::new(24, 4)).unwrap();
        let mut sel = Some(TextSelection::new(rect, 0, 0, 0));
        terminal
            .draw(|f| paint_transcript(f, lines.clone(), rect, 0, 0, &mut sel))
            .unwrap();
        let mut sel = sel.unwrap();
        sel.drag(rect, 0, 23, 2);
        let copied = sel.finish();
        assert_eq!(copied, "hello\n\nworld");

        // Re-render and highlight after release: gutters are kept, foregrounds survive.
        terminal
            .draw(|f| {
                f.render_widget(
                    Paragraph::new(lines.clone()).wrap(Wrap { trim: false }),
                    rect,
                );
                sel.highlight(f.buffer_mut(), rect, 0, Some(sel_bg));
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        // Row 0: `▎ you  ` (cols 0..7) is chrome, `hello` (cols 7..12) is highlighted,
        // trailing blanks (cols 12..24) are NOT highlighted.
        for x in 0..7 {
            assert_ne!(buf[(x, 0)].bg, sel_bg, "chrome col {x} must not highlight");
        }
        for x in 7..12 {
            assert_eq!(buf[(x, 0)].bg, sel_bg, "text col {x} must highlight");
            assert_eq!(
                buf[(x, 0)].fg,
                p.code_fg,
                "selection must preserve syntax fg at col {x}"
            );
        }
        for x in 12..24 {
            assert_ne!(
                buf[(x, 0)].bg,
                sel_bg,
                "trailing blank col {x} must not highlight"
            );
        }
        // Row 1: blank line must not paint a full-width bar.
        for x in 0..24 {
            assert_ne!(
                buf[(x, 1)].bg,
                sel_bg,
                "blank row col {x} must not highlight"
            );
        }
        // Row 2: `  ` (cols 0..2) margin skipped, `world` (cols 2..7) highlighted,
        // cols 7..24 not highlighted.
        for x in 0..2 {
            assert_ne!(buf[(x, 2)].bg, sel_bg, "margin col {x} must not highlight");
        }
        for x in 2..7 {
            assert_eq!(buf[(x, 2)].bg, sel_bg, "text col {x} must highlight");
        }
        for x in 7..24 {
            assert_ne!(
                buf[(x, 2)].bg,
                sel_bg,
                "trailing blank col {x} must not highlight"
            );
        }

        // Transparent theme falls back to REVERSED modifier without painting a solid bg.
        assert_eq!(TuiPalette::transparent().selection_bg(), None);
        terminal
            .draw(|f| {
                f.render_widget(
                    Paragraph::new(lines.clone()).wrap(Wrap { trim: false }),
                    rect,
                );
                sel.highlight(f.buffer_mut(), rect, 0, None);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        assert!(buf[(7, 0)].modifier.contains(Modifier::REVERSED));
        assert!(!buf[(0, 0)].modifier.contains(Modifier::REVERSED));
        assert!(!buf[(15, 0)].modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn blockquote_alert_display_math_and_task_list_selection_strips_chrome_bars() {
        let doc = concat!(
            "> [!WARNING]\n",
            "> Watch `latency` under $\\alpha \\ge 0.90$.\n\n",
            ">>> nested quote\n\n",
            "- [x] Ship responsive tables\n",
            "- [ ] Benchmark cold path across narrow viewports\n\n",
            "$$\n",
            "f(x) = x^2 + 1\n",
            "$$"
        );
        for width in [28u16, 48, 90] {
            let rows = markdown(doc, width);
            let copied = select_all(rows, width);
            assert_paste_ready(&copied);
            assert!(copied.contains("▲ Warning"), "width {width}: {copied}");
            assert!(copied.contains("α ≥ 0.90"), "width {width}: {copied}");
            assert!(copied.contains("nested quote"), "width {width}: {copied}");
            assert!(
                copied.contains("✓ Ship responsive tables"),
                "width {width}: {copied}"
            );
            assert!(
                copied.contains("☐ Benchmark cold path across narrow viewports"),
                "width {width}: {copied}"
            );
            assert!(copied.contains("f(x) = x² + 1"), "width {width}: {copied}");
        }
    }

    #[test]
    fn embedded_newlines_in_spans_never_panic_on_selection() {
        let lines = vec![
            Line::from(vec![
                Span::raw("▎   "),
                Span::raw("goal  "),
                Span::raw(
                    "Audit the compatibility changes and verify all gates. Do not edit any files.\n\n1. Inspect git status and git diff in both repos:\n- verify clean",
                ),
            ]),
            Line::from(vec![
                Span::raw("▎ "),
                Span::raw("detail line 1\r\ndetail line 2\r\ndetail line 3"),
            ]),
        ];
        for width in [12u16, 28, 60, 120] {
            let copied = select_all(lines.clone(), width);
            assert!(
                copied.contains("Audit the compatibility"),
                "width {width}: {copied}"
            );
            assert!(copied.contains("verify clean"), "width {width}: {copied}");
            assert!(copied.contains("detail line 3"), "width {width}: {copied}");
        }
    }

    #[test]
    fn handoff_badge_chrome_counts_display_columns_not_utf8_bytes() {
        let p = TuiPalette::morpheus();
        let mut lines = Vec::new();
        crate::tui::render_entry(
            &mut lines,
            &crate::tui::EntryKind::ReplayedUser {
                text: "hello world\nsecond line".into(),
                in_handoff: true,
            },
            &p,
            false,
            crate::tui::HistoryViewMode::Full,
            80,
        );
        assert_eq!(select_all(lines, 80), "hello world\nsecond line");
    }

    #[test]
    fn soft_wrapped_code_preserves_exact_interior_indent_and_tab_spaces() {
        // (a) Interior multiple spaces crossing a soft-wrap boundary.
        let py = markdown("```python\nx = \"hello    world\"\n```", 18);
        assert_eq!(select_all(py, 18), "python\nx = \"hello    world\"");

        // (b) Leading indentation filling an entire soft-wrapped row.
        let rs = markdown("```rust\n        foo();\n```", 12);
        assert_eq!(select_all(rs, 12), "rust\n        foo();");

        // (c) Tab-expanded spaces landing on a soft-wrap boundary.
        let tsv = markdown("```text\nana\t31\tlisbon\n```", 12);
        assert_eq!(select_all(tsv, 12), "text\nana 31  lisbon");

        // Multibyte characters + multiple spaces at narrow widths never panic.
        let mb = markdown("```text\nαβγ    δεζ\n```", 11);
        assert_eq!(select_all(mb, 11), "text\nαβγ    δεζ");
    }

    #[test]
    fn soft_wrapped_whitespace_only_code_continuations_preserve_spaces_without_newlines() {
        // (a) Multi-row leading indentation spanning whitespace-only continuation chunk.
        let rs = markdown("```rust\n                foo();\n```", 12);
        assert_eq!(select_all(rs, 12), "rust\n                foo();");

        // (b) Interior whitespace-only continuation chunk between tokens.
        let spaces = markdown("```text\nabcdefgh        z\n```", 12);
        assert_eq!(select_all(spaces, 12), "text\nabcdefgh        z");

        // (c) Tab-expanded whitespace-only continuation chunk between tokens.
        let tabs = markdown("```text\nabcdefgh\t\tz\n```", 12);
        assert_eq!(select_all(tabs, 12), "text\nabcdefgh        z");

        // Consecutive deeply-indented lines preserve both indentation and the real newline between them.
        let multi = markdown(
            "```rust\n                foo();\n                bar();\n```",
            12,
        );
        assert_eq!(
            select_all(multi, 12),
            "rust\n                foo();\n                bar();"
        );

        // Genuine empty line inside a code block still produces a newline.
        let blank = markdown("```rust\nlet a = 1;\n\nlet b = 2;\n```", 12);
        assert_eq!(select_all(blank, 12), "rust\nlet a = 1;\n\nlet b = 2;");
    }
}
