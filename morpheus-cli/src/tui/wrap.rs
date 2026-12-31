//! Deterministic visual-row layout for transcript lines.
//!
//! Ratatui's [`Paragraph`](ratatui::widgets::Paragraph) with
//! `Wrap { trim: false }` paints a line through a private `WordWrapper`. The
//! transcript needs more than its row *count*: mouse selection must know which
//! graphemes landed on each visual row, which whitespace the wrapper dropped at
//! a soft break, and where a hard line ends. Reading those back out of the
//! painted buffer loses tabs, trailing blanks and alignment padding, which is
//! how copies used to glue words together or grow silent spaces.
//!
//! [`visual_rows`] is a faithful port of the same algorithm (trim: false),
//! returning byte ranges into the concatenated line text. The row boundaries
//! and the dropped gaps therefore reconstruct the source text exactly:
//! `row[0] + gap[1] + row[1] + gap[2] + …` is the original line.
//!
//! Ported from ratatui 0.29 `src/widgets/reflow.rs` (MIT), which keeps the
//! module private; parity is asserted in the tests below against
//! `Paragraph::line_count` and against real `TestBackend` frames.

use ratatui::text::{Line, Span};
use std::collections::VecDeque;
use unicode_segmentation::UnicodeSegmentation;

/// One painted visual row, as a byte range into the concatenated line text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct VisualRow {
    pub start: usize,
    pub end: usize,
}

/// Width of one grapheme exactly as Ratatui scores it for buffer cells.
fn symbol_width(symbol: &str) -> u16 {
    Span::raw(symbol).width() as u16
}

/// Ratatui treats zero-width spaces as whitespace, keeps non-breaking spaces
/// out of the whitespace class, and lets every other all-whitespace cluster
/// wrap. Mirror that exactly so row boundaries match the painter.
fn is_wrap_whitespace(symbol: &str) -> bool {
    symbol == "\u{200B}" || (symbol.chars().all(char::is_whitespace) && symbol != "\u{00A0}")
}

/// The visual rows `Paragraph::wrap(Wrap { trim: false })` produces for a line,
/// paired with the exact concatenated text those byte ranges index into.
///
/// Matches Ratatui's `Span::styled_graphemes` by filtering embedded `"\n"`
/// graphemes so byte offsets in every [`VisualRow`] are guaranteed to be valid
/// char boundaries inside the returned `String` even if a producer ever embeds
/// newlines inside a `Span` (where `Line::to_string()` would otherwise strip
/// them via `str::lines()` and shift every byte offset).
pub(super) fn visual_rows_with_text(line: &Line<'_>, width: u16) -> (String, Vec<VisualRow>) {
    if width == 0 {
        return (String::new(), Vec::new());
    }
    let max = u32::from(width);
    let mut text = String::with_capacity(line.spans.iter().map(|s| s.content.len()).sum());
    let mut symbols: Vec<(&str, u32, bool)> = Vec::new();
    let mut offsets: Vec<(usize, usize)> = Vec::new();
    let mut cursor = 0usize;
    for span in &line.spans {
        for symbol in span.content.graphemes(true).filter(|g| *g != "\n") {
            let start = cursor;
            cursor += symbol.len();
            text.push_str(symbol);
            symbols.push((
                symbol,
                u32::from(symbol_width(symbol)),
                is_wrap_whitespace(symbol),
            ));
            offsets.push((start, cursor));
        }
    }

    let mut rows: Vec<Vec<usize>> = Vec::new();
    let mut pending_line: Vec<usize> = Vec::new();
    let mut line_width: u32 = 0;
    let mut pending_word: Vec<usize> = Vec::new();
    let mut word_width: u32 = 0;
    // `whitespace_width` is the summed width of `pending_whitespace`.
    let mut pending_whitespace: VecDeque<usize> = VecDeque::new();
    let mut whitespace_width: u32 = 0;
    let mut non_whitespace_previous = false;

    for index in 0..symbols.len() {
        let (_, symbol_width, is_whitespace) = symbols[index];
        // A glyph wider than the whole line cannot be painted at all.
        if symbol_width > max {
            continue;
        }
        let word_found = non_whitespace_previous && is_whitespace;
        let untrimmed_overflow =
            pending_line.is_empty() && word_width + whitespace_width + symbol_width > max;
        if word_found || untrimmed_overflow {
            pending_line.extend(pending_whitespace.drain(..));
            line_width += whitespace_width;
            pending_line.append(&mut pending_word);
            line_width += word_width;
            whitespace_width = 0;
            word_width = 0;
        }

        let line_full = line_width >= max;
        let pending_word_overflow =
            symbol_width > 0 && line_width + whitespace_width + word_width >= max;
        if line_full || pending_word_overflow {
            let mut remaining_width = max.saturating_sub(line_width);
            rows.push(std::mem::take(&mut pending_line));
            line_width = 0;
            // Whitespace at the break is consumed by the row that just ended.
            while let Some(&front) = pending_whitespace.front() {
                let width = symbols[front].1;
                if width > remaining_width {
                    break;
                }
                whitespace_width -= width;
                remaining_width -= width;
                pending_whitespace.pop_front();
            }
            if is_whitespace && pending_whitespace.is_empty() {
                continue;
            }
        }

        if is_whitespace {
            whitespace_width += symbol_width;
            pending_whitespace.push_back(index);
        } else {
            word_width += symbol_width;
            pending_word.push(index);
        }
        non_whitespace_previous = !is_whitespace;
    }

    // A whitespace-only line paints a blank row and then its whitespace row.
    if pending_line.is_empty() && pending_word.is_empty() && !pending_whitespace.is_empty() {
        rows.push(Vec::new());
    }
    pending_line.extend(pending_whitespace.drain(..));
    pending_line.append(&mut pending_word);
    if !pending_line.is_empty() {
        rows.push(pending_line);
    }
    if rows.is_empty() {
        rows.push(Vec::new());
    }

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        match (row.first(), row.last()) {
            (Some(&first), Some(&last)) => out.push(VisualRow {
                start: offsets[first].0,
                end: offsets[last].1,
            }),
            // The blank row of a whitespace-only line sits where the next row
            // starts; an entirely empty line owns the whole (empty) text.
            _ => {
                let at = out.last().map_or(0, |previous: &VisualRow| previous.end);
                out.push(VisualRow { start: at, end: at });
            }
        }
    }
    (text, out)
}

/// The visual rows `Paragraph::wrap(Wrap { trim: false })` produces for a line.
///
/// Returns one entry per painted row (an empty line still owns one row). Gaps
/// between consecutive rows are the whitespace the wrapper dropped and can be
/// recovered from the text returned by [`visual_rows_with_text`].
pub(super) fn visual_rows(line: &Line<'_>, width: u16) -> Vec<VisualRow> {
    visual_rows_with_text(line, width).1
}

/// Row count matching `Paragraph::wrap(Wrap { trim: false }).line_count(width)`.
pub(super) fn row_count(line: &Line<'_>, width: u16) -> usize {
    visual_rows(line, width).len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, widgets::Paragraph, widgets::Wrap, Terminal};

    fn cases() -> Vec<String> {
        let mut cases = vec![
            String::new(),
            " ".to_string(),
            "   ".to_string(),
            "          ".to_string(),
            "short".to_string(),
            "abcdefghij".to_string(),
            "abcdefghijk".to_string(),
            "hello world again".to_string(),
            "hello world".to_string(),
            "aaaa bbbb ccccc".to_string(),
            "aaaa aaaa aaaa aaaa".to_string(),
            "test test test test test".to_string(),
            "  hello  ".to_string(),
            "a\tb".to_string(),
            "Run cargo test --workspace https://example.org/long-path/file.rs and continue"
                .to_string(),
            "cargo run -p morpheus-cli -- \\\n  --tab nightly".to_string(),
            "fn main() {\n    let x = 1;\n}".to_string(),
            "中文测试 中文测试 中文测试".to_string(),
            "emoji 🚀 wrap boundary test".to_string(),
            "👨‍👩‍👧‍👦 family cluster wrapping".to_string(),
            "e\u{0301}\u{0301} combining marks".to_string(),
            "name\tage\tcity".to_string(),
            "  - Terminal mouse capture ([tui.rs](file:///home/user/x/tui.rs#L446-L468), [tui.rs](file:///home/user/x/tui.rs#L7485-L7535)): enabled."
                .to_string(),
        ];
        cases.push("token ".repeat(40));
        cases
    }

    #[test]
    fn row_counts_match_ratatui_line_count() {
        for text in cases() {
            for width in [1u16, 2, 3, 4, 5, 7, 8, 11, 16, 20, 31, 40, 80, 200] {
                let line = Line::from(text.clone());
                let expected = Paragraph::new(vec![line.clone()])
                    .wrap(Wrap { trim: false })
                    .line_count(width);
                assert_eq!(
                    row_count(&line, width),
                    expected,
                    "row count mismatch for {text:?} at width {width}"
                );
            }
        }
    }

    fn painted_rows(text: &str, width: u16, count: usize) -> Vec<String> {
        let backend = TestBackend::new(width.max(1), count.max(1) as u16);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                frame.render_widget(
                    Paragraph::new(vec![Line::from(text)]).wrap(Wrap { trim: false }),
                    area,
                );
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut rows = Vec::new();
        for y in 0..count as u16 {
            let mut row = String::new();
            let mut x = 0u16;
            while x < width {
                let symbol = buffer[(x, y)].symbol();
                row.push_str(symbol);
                // A wide glyph owns its trailing reset cell.
                x += Span::raw(symbol).width().max(1) as u16;
            }
            rows.push(row.trim_end_matches(' ').to_string());
        }
        rows
    }

    #[test]
    fn visual_rows_match_painted_rows_and_reconstruct_the_source() {
        for text in cases() {
            // Hard newlines are separate `Line`s in the transcript; a single
            // painted line never contains one, so exercise the first segment.
            let text = text.lines().next().unwrap_or_default();
            for width in [3u16, 5, 8, 11, 16, 20, 40, 80] {
                let line = Line::from(text);
                let rows = visual_rows(&line, width);
                let row_widths: Vec<usize> = rows
                    .iter()
                    .map(|row| {
                        text[row.start..row.end]
                            .graphemes(true)
                            .map(|g| Span::raw(g).width())
                            .sum()
                    })
                    .collect();
                // A word wider than the pane is kept whole by the wrapper (so
                // copies never lose it) but the painter truncates it; only
                // compare against the buffer when it can represent every row.
                let representable = row_widths
                    .iter()
                    .all(|columns| *columns <= usize::from(width));
                if representable {
                    let painted = painted_rows(text, width, rows.len());
                    for (index, row) in rows.iter().enumerate() {
                        assert_eq!(
                            text[row.start..row.end].trim_end_matches(' '),
                            painted[index],
                            "row {index} mismatch for {text:?} at width {width}: {painted:?}"
                        );
                    }
                }
                // Every byte is either painted or a gap between rows. Only
                // trailing blanks can be dropped (the wrapper skips the space
                // that lands exactly on the width); never real content.
                let mut rebuilt = String::new();
                for (index, row) in rows.iter().enumerate() {
                    if index > 0 {
                        rebuilt.push_str(&text[rows[index - 1].end..row.start]);
                    }
                    rebuilt.push_str(&text[row.start..row.end]);
                }
                assert!(
                    text.starts_with(&rebuilt) && text[rebuilt.len()..].chars().all(|ch| ch == ' '),
                    "gaps + rows must reconstruct {text:?} at width {width}, got {rebuilt:?}"
                );
            }
        }
    }

    #[test]
    fn wide_glyphs_and_combining_marks_keep_columns_aligned() {
        let line = Line::from("a中👩‍💻b");
        let rows = visual_rows(&line, 30);
        assert_eq!(rows.len(), 1);
        let text = line.to_string();
        assert_eq!(&text[rows[0].start..rows[0].end], "a中👩‍💻b");
        for width in 2..=10 {
            let rows = visual_rows(&line, width);
            assert!(!rows.is_empty());
            let mut rebuilt = String::new();
            for (index, row) in rows.iter().enumerate() {
                if index > 0 {
                    rebuilt.push_str(&text[rows[index - 1].end..row.start]);
                }
                rebuilt.push_str(&text[row.start..row.end]);
            }
            assert_eq!(rebuilt, text, "width {width}");
        }
    }

    #[test]
    fn embedded_newlines_match_ratatui_and_stay_in_bounds() {
        let samples = [
            Line::from("aaaa\nbbbb"),
            Line::from("foo\nbar\nbaz\nqux"),
            Line::from("foo\r\nbar\r\nbaz"),
            Line::from(vec![
                Span::raw("▎   "),
                Span::raw("goal  "),
                Span::raw("Audit files.\n\n1. Check status:\n- verify clean"),
            ]),
        ];
        for line in &samples {
            for width in [1u16, 3, 5, 8, 16, 40, 80] {
                let (text, rows) = visual_rows_with_text(line, width);
                let expected = Paragraph::new(vec![line.clone()])
                    .wrap(Wrap { trim: false })
                    .line_count(width);
                assert_eq!(
                    rows.len(),
                    expected,
                    "row count mismatch for {line:?} at width {width}"
                );
                let mut prev_end = 0usize;
                for row in &rows {
                    assert!(row.start <= row.end && row.end <= text.len());
                    assert!(prev_end <= row.start);
                    assert!(text.get(row.start..row.end).is_some());
                    assert!(text.get(prev_end..row.start).is_some());
                    prev_end = row.end;
                }
            }
        }
    }
}
