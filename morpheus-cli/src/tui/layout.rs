//! Grapheme-aware visual line layout for the multiline composer and wrapped
//! transcript row counting.

use super::wrapped_single_line_count;
use ratatui::text::Line;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VisualLine {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) text: String,
    pub(super) cols: usize,
    pub(super) soft_wrapped: bool,
}

pub(super) fn char_display_width(ch: char) -> usize {
    if ch == '\t' {
        return 4;
    }
    let cp = ch as u32;
    // Combining marks and zero-width joiners/variation selectors.
    if (0x0300..=0x036F).contains(&cp)
        || (0x1AB0..=0x1AFF).contains(&cp)
        || (0x1DC0..=0x1DFF).contains(&cp)
        || (0x20D0..=0x20FF).contains(&cp)
        || (0xFE00..=0xFE0F).contains(&cp)
        || (0xFE20..=0xFE2F).contains(&cp)
        || cp == 0x200D
    {
        return 0;
    }
    // Wide East Asian, Fullwidth, and common Emoji codepoints.
    if (0x1100..=0x115F).contains(&cp)
        || (0x2E80..=0x303E).contains(&cp)
        || (0x3041..=0x33FF).contains(&cp)
        || (0x3400..=0x4DBF).contains(&cp)
        || (0x4E00..=0xA4CF).contains(&cp)
        || (0xAC00..=0xD7A3).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0xFE10..=0xFE19).contains(&cp)
        || (0xFE30..=0xFE6F).contains(&cp)
        || (0xFF00..=0xFF60).contains(&cp)
        || (0xFFE0..=0xFFE6).contains(&cp)
        || (0x1F300..=0x1FAFF).contains(&cp)
        || (0x20000..=0x2FFFD).contains(&cp)
    {
        return 2;
    }
    1
}

/// Terminal width of one extended grapheme cluster. Emoji ZWJ sequences,
/// flags, keycaps, and skin-tone variants render as a single 2-column glyph
/// even though they contain several codepoints.
pub(super) fn grapheme_display_width(grapheme: &str) -> usize {
    if grapheme == "\t" {
        return 4;
    }
    let mut width = 0usize;
    let mut has_zwj = false;
    let mut wide_codepoints = 0usize;
    let mut has_keycap = false;
    for ch in grapheme.chars() {
        match ch {
            '\u{200D}' => {
                has_zwj = true;
                continue;
            }
            '\u{FE0F}' | '\u{20E3}' => {
                if ch == '\u{20E3}' {
                    has_keycap = true;
                }
                continue;
            }
            _ => {}
        }
        let w = char_display_width(ch);
        if w == 2 {
            wide_codepoints += 1;
        }
        width = width.saturating_add(w);
    }
    if has_keycap {
        return 2.max(width);
    }
    if has_zwj || wide_codepoints > 1 {
        // A joined/combined emoji cluster is drawn as one wide glyph.
        return 2;
    }
    width
}

pub(super) fn str_display_width(s: &str) -> usize {
    s.graphemes(true).map(grapheme_display_width).sum()
}

pub(super) fn display_col_to_byte(s: &str, target_col: usize) -> usize {
    let mut cols = 0usize;
    for (idx, grapheme) in s.grapheme_indices(true) {
        if cols >= target_col {
            return idx;
        }
        let w = grapheme_display_width(grapheme);
        cols += w;
        if cols > target_col {
            return idx;
        }
    }
    s.len()
}

/// Word-aware visual line layout shared by composer height sizing, rendering,
/// cursor placement, and Up/Down movement. Every line's display width is
/// strictly `<= width` (except a single 2-col glyph when `width == 1`), so
/// `cursor_to_visual` is always in bounds with zero boundary jitter.
pub(super) fn layout_input(input: &str, width: usize) -> Vec<VisualLine> {
    let w = width.max(1);
    let mut out = Vec::new();
    let mut seg_start = 0usize;

    for hard_line in input.split('\n') {
        let seg_end = seg_start + hard_line.len();
        if hard_line.is_empty() {
            out.push(VisualLine {
                start: seg_start,
                end: seg_start,
                text: String::new(),
                cols: 0,
                soft_wrapped: false,
            });
            seg_start = seg_end + 1;
            continue;
        }

        let mut line_start = seg_start;
        let mut cur_cols = 0usize;
        let mut last_break: Option<usize> = None;

        for (rel_idx, grapheme) in hard_line.grapheme_indices(true) {
            let abs_idx = seg_start + rel_idx;
            let ch_w = grapheme_display_width(grapheme);

            if cur_cols + ch_w > w && cur_cols > 0 {
                if !grapheme.chars().all(char::is_whitespace) {
                    if let Some(break_byte) = last_break {
                        if break_byte > line_start && break_byte <= abs_idx {
                            let slice = &input[line_start..break_byte];
                            out.push(VisualLine {
                                start: line_start,
                                end: break_byte,
                                text: slice.replace('\t', "    "),
                                cols: str_display_width(slice),
                                soft_wrapped: true,
                            });
                            line_start = break_byte;
                            cur_cols = str_display_width(&input[line_start..abs_idx]);
                            last_break = None;
                        } else {
                            let slice = &input[line_start..abs_idx];
                            out.push(VisualLine {
                                start: line_start,
                                end: abs_idx,
                                text: slice.replace('\t', "    "),
                                cols: str_display_width(slice),
                                soft_wrapped: true,
                            });
                            line_start = abs_idx;
                            cur_cols = 0;
                            last_break = None;
                        }
                    } else {
                        let slice = &input[line_start..abs_idx];
                        out.push(VisualLine {
                            start: line_start,
                            end: abs_idx,
                            text: slice.replace('\t', "    "),
                            cols: str_display_width(slice),
                            soft_wrapped: true,
                        });
                        line_start = abs_idx;
                        cur_cols = 0;
                        last_break = None;
                    }
                } else if grapheme == " " {
                    // Absorb the single word-separator space at the wrap
                    // boundary into the ending visual line's byte span so the
                    // next line starts flush at column 0 instead of with a
                    // stray leading space, while keeping `text`/`cols` <= `w`.
                    let slice = &input[line_start..abs_idx];
                    let next_start = abs_idx + grapheme.len();
                    out.push(VisualLine {
                        start: line_start,
                        end: next_start,
                        text: slice.replace('\t', "    "),
                        cols: str_display_width(slice),
                        soft_wrapped: true,
                    });
                    line_start = next_start;
                    cur_cols = 0;
                    last_break = None;
                    continue;
                } else {
                    let slice = &input[line_start..abs_idx];
                    out.push(VisualLine {
                        start: line_start,
                        end: abs_idx,
                        text: slice.replace('\t', "    "),
                        cols: str_display_width(slice),
                        soft_wrapped: true,
                    });
                    line_start = abs_idx;
                    cur_cols = 0;
                    last_break = None;
                }
            }

            cur_cols += ch_w;
            if grapheme.chars().all(char::is_whitespace) {
                last_break = Some(abs_idx + grapheme.len());
            }
        }

        let slice = &input[line_start..seg_end];
        out.push(VisualLine {
            start: line_start,
            end: seg_end,
            text: slice.replace('\t', "    "),
            cols: str_display_width(slice),
            soft_wrapped: false,
        });
        seg_start = seg_end + 1;
    }

    if out.is_empty() {
        out.push(VisualLine {
            start: 0,
            end: 0,
            text: String::new(),
            cols: 0,
            soft_wrapped: false,
        });
    }
    out
}

/// Map a UTF-8 byte offset in `input` to `(visual_row, visual_col)` using the
/// exact [`VisualLine`] layout returned by [`layout_input`].
pub(super) fn cursor_to_visual(
    lines: &[VisualLine],
    input: &str,
    cursor_byte: usize,
) -> (usize, usize) {
    let mut safe = cursor_byte.min(input.len());
    while safe > 0 && !input.is_char_boundary(safe) {
        safe -= 1;
    }
    for (row, line) in lines.iter().enumerate() {
        let on_line = if line.soft_wrapped {
            safe >= line.start && safe < line.end
        } else {
            safe >= line.start && safe <= line.end
        };
        if on_line {
            let col = str_display_width(&input[line.start..safe]);
            return (row, col);
        }
    }
    let last_row = lines.len().saturating_sub(1);
    let last_col = lines.last().map(|l| l.cols).unwrap_or(0);
    (last_row, last_col)
}

/// Map `(target_row, target_col)` back to the closest valid UTF-8 byte offset
/// in `input`.
pub(super) fn visual_to_cursor(
    lines: &[VisualLine],
    input: &str,
    target_row: usize,
    target_col: usize,
) -> usize {
    let Some(line) = lines.get(target_row) else {
        return input.len();
    };
    let slice = &input[line.start..line.end];
    let mut cols = 0usize;
    let mut last_valid = line.start;
    for (rel_idx, grapheme) in slice.grapheme_indices(true) {
        let abs_idx = line.start + rel_idx;
        if cols >= target_col {
            return abs_idx;
        }
        let ch_w = grapheme_display_width(grapheme);
        cols += ch_w;
        last_valid = abs_idx;
        if cols > target_col {
            return abs_idx;
        }
    }
    if line.soft_wrapped && line.end > line.start {
        // Stay on `target_row` instead of spilling onto `target_row + 1`.
        last_valid
    } else {
        line.end
    }
}

/// Measure the exact wrapped row count matching
/// `Paragraph::wrap(Wrap { trim: false }).line_count(width)` with zero `String`
/// allocations and an O(1) ASCII fast path for non-wrapping lines.
pub(super) fn wrapped_line_count(lines: &[Line<'_>], width: u16) -> usize {
    if lines.is_empty() {
        return 0;
    }
    if width == 0 {
        return lines.len();
    }
    lines
        .iter()
        .map(|line| wrapped_single_line_count(line, width))
        .sum()
}
