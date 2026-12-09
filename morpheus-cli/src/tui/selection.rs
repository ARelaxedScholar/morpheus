//! In-TUI mouse drag-to-select and auto-copy over the rendered transcript buffer.
//!
//! Operates directly on the rendered Ratatui `Buffer` inside the transcript
//! viewport so highlight coordinates and extracted text match wrapped lines,
//! markdown, code blocks, diffs, and wide characters 1-to-1 without requiring
//! the user to hold Shift or disable mouse wheel scrolling.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;

/// Active or completed mouse text selection in terminal cell coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TextSelection {
    pub anchor: (u16, u16),
    pub head: (u16, u16),
    pub dragging: bool,
}

impl TextSelection {
    pub(super) fn ordered(self) -> ((u16, u16), (u16, u16)) {
        if (self.anchor.1, self.anchor.0) <= (self.head.1, self.head.0) {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }
}

/// Clamp `(col, row)` into `rect` (requires non-empty `rect`).
pub(super) fn clamp_to_rect(col: u16, row: u16, rect: Rect) -> (u16, u16) {
    let max_x = rect.x.saturating_add(rect.width.saturating_sub(1));
    let max_y = rect.y.saturating_add(rect.height.saturating_sub(1));
    (col.clamp(rect.x, max_x), row.clamp(rect.y, max_y))
}

/// Snapshot the rendered symbols inside `rect` as `height` rows of `width` cells.
pub(super) fn capture_rect_cells(buf: &Buffer, rect: Rect) -> Vec<Vec<String>> {
    let mut rows = Vec::with_capacity(rect.height as usize);
    for r in rect.y..rect.y.saturating_add(rect.height) {
        let mut row = Vec::with_capacity(rect.width as usize);
        for c in rect.x..rect.x.saturating_add(rect.width) {
            let sym = buf
                .cell((c, r))
                .map(|cell| cell.symbol().to_string())
                .unwrap_or_default();
            row.push(sym);
        }
        rows.push(row);
    }
    rows
}

/// Apply crisp selection highlighting directly to the rendered Ratatui buffer.
pub(super) fn apply_selection_highlight(
    buf: &mut Buffer,
    rect: Rect,
    sel: TextSelection,
    bg: Color,
    fg: Color,
) {
    if rect.width == 0 || rect.height == 0 || sel.anchor == sel.head {
        return;
    }
    let ((sc, sr), (ec, er)) = sel.ordered();
    let r_start = sr.max(rect.y);
    let r_end = er.min(rect.y.saturating_add(rect.height.saturating_sub(1)));
    let max_x = rect.x.saturating_add(rect.width.saturating_sub(1));

    for r in r_start..=r_end {
        let c_start = if r == sr { sc.max(rect.x) } else { rect.x };
        let c_end = if r == er { ec.min(max_x) } else { max_x };
        if c_start > c_end {
            continue;
        }
        for c in c_start..=c_end {
            if let Some(cell) = buf.cell_mut((c, r)) {
                cell.set_bg(bg).set_fg(fg);
            }
        }
    }
}

/// Extract clean text from the captured transcript cells for `sel`.
///
/// Automatically trims trailing viewport padding spaces on each line, skips
/// empty wide-char continuation cells, and strips Morpheus's decorative `"▎ "`
/// left accent bar when a selection begins at the gutter.
pub(super) fn extract_selection_text(
    cells: &[Vec<String>],
    rect: Rect,
    sel: TextSelection,
) -> String {
    if cells.is_empty() || rect.width == 0 || rect.height == 0 || sel.anchor == sel.head {
        return String::new();
    }
    let ((sc, sr), (ec, er)) = sel.ordered();
    let max_row_idx = cells.len().saturating_sub(1);
    let r0 = sr.saturating_sub(rect.y) as usize;
    let r1 = (er.saturating_sub(rect.y) as usize).min(max_row_idx);
    if r0 > max_row_idx {
        return String::new();
    }

    let mut out_lines = Vec::with_capacity(r1.saturating_sub(r0) + 1);
    for (offset, row) in cells[r0..=r1].iter().enumerate() {
        let abs_r = rect.y.saturating_add((r0 + offset) as u16);
        let width = row.len();
        if width == 0 {
            out_lines.push(String::new());
            continue;
        }
        let c0 = if abs_r == sr {
            (sc.saturating_sub(rect.x) as usize).min(width.saturating_sub(1))
        } else {
            0
        };
        let c1 = if abs_r == er {
            (ec.saturating_sub(rect.x) as usize).min(width.saturating_sub(1))
        } else {
            width.saturating_sub(1)
        };
        if c0 > c1 {
            out_lines.push(String::new());
            continue;
        }

        // Skip Morpheus's decorative `▎ ` left gutter when selecting from the left edge.
        let mut effective_c0 = c0;
        if effective_c0 == 0 && row.first().map(String::as_str) == Some("▎") {
            effective_c0 = if row.get(1).map(String::as_str) == Some(" ") {
                2.min(c1 + 1)
            } else {
                1.min(c1 + 1)
            };
        }

        let mut line = String::new();
        for cell in &row[effective_c0..=c1] {
            if !cell.is_empty() {
                line.push_str(cell);
            }
        }
        out_lines.push(line.trim_end().to_string());
    }

    // Trim completely blank leading/trailing lines caused by dragging into padding.
    while out_lines.first().is_some_and(String::is_empty) {
        out_lines.remove(0);
    }
    while out_lines.last().is_some_and(String::is_empty) {
        out_lines.pop();
    }
    out_lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows_from(lines: &[&str]) -> Vec<Vec<String>> {
        let width = lines.iter().map(|l| l.chars().count()).max().unwrap_or(0);
        lines
            .iter()
            .map(|l| {
                let mut v: Vec<String> = l.chars().map(|c| c.to_string()).collect();
                v.resize(width, " ".to_string());
                v
            })
            .collect()
    }

    #[test]
    fn extracts_single_and_multiline_forward_and_backward_and_strips_gutter() {
        let cells = rows_from(&[
            "▎ fn main() {",
            "▎     println!(\"hi\");",
            "▎ }",
        ]);
        let rect = Rect::new(2, 5, 22, 3);

        // Single-line forward drag inside line 0 ("fn main")
        let sel1 = TextSelection {
            anchor: (4, 5),
            head: (10, 5),
            dragging: false,
        };
        assert_eq!(extract_selection_text(&cells, rect, sel1), "fn main");

        // Backward multi-line drag across all 3 lines strips `▎ ` gutter cleanly
        let sel2 = TextSelection {
            anchor: (5, 7),
            head: (2, 5),
            dragging: false,
        };
        assert_eq!(
            extract_selection_text(&cells, rect, sel2),
            "fn main() {\n    println!(\"hi\");\n}"
        );
    }

    #[test]
    fn skips_wide_char_continuation_cells() {
        let cells = vec![vec![
            "a".into(),
            "中".into(),
            String::new(),
            "b".into(),
            " ".into(),
        ]];
        let rect = Rect::new(0, 0, 5, 1);
        let sel = TextSelection {
            anchor: (0, 0),
            head: (4, 0),
            dragging: false,
        };
        assert_eq!(extract_selection_text(&cells, rect, sel), "a中b");
    }
}
