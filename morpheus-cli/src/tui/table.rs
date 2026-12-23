//! Zero-dependency responsive GFM pipe table parser and Unicode layout engine.
//!
//! Renders Markdown pipe tables into aligned rounded Unicode boxes (`╭─┬─╮`)
//! with full inline Markdown + math styling inside every cell, water-filling
//! column width allocation, word-wrapped multi-line cells (zero data truncation),
//! smart numeric right-alignment, `<br>` cell breaks, and an automatic stacked
//! record-card fallback on narrow split panes so no table row ever overflows
//! `max_width`.

use crate::tui_theme::TuiPalette;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

const MAX_TABLE_COLS: usize = 32;
const MAX_TABLE_ROWS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ColAlign {
    Auto,
    Left,
    Center,
    Right,
}

/// Quick check whether a non-code raw line could be part of a pipe table.
pub(super) fn has_unescaped_pipe(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('>') || trimmed.starts_with("```") {
        return false;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2.min(bytes.len() - i),
            b'`' => {
                let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                i += run;
                if let Some(close) = find_backtick_run(&bytes[i..], run) {
                    i += close + run;
                }
            }
            b'|' => return true,
            _ => i += 1,
        }
    }
    false
}

/// Validate a GFM table delimiter row (`| --- | :---: | ---: |`) and extract
/// per-column alignments.
pub(super) fn parse_delimiter_row(raw: &str) -> Option<Vec<ColAlign>> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed
            .bytes()
            .all(|b| matches!(b, b'|' | b'-' | b':' | b' ' | b'\t'))
        || !has_unescaped_pipe(trimmed)
    {
        return None;
    }
    let has_outer_pipe = trimmed.starts_with('|') || ends_with_unescaped_pipe(trimmed);
    let cells = split_table_cells(trimmed);
    if cells.is_empty() || (!has_outer_pipe && cells.len() < 2) {
        return None;
    }
    let mut aligns = Vec::with_capacity(cells.len());
    for cell in cells {
        let c = cell.trim();
        if c.is_empty() {
            return None;
        }
        let left_colon = c.starts_with(':');
        let right_colon = c.ends_with(':');
        let core = c
            .strip_prefix(':')
            .unwrap_or(c)
            .strip_suffix(':')
            .unwrap_or(c.strip_prefix(':').unwrap_or(c));
        if core.is_empty() || !core.bytes().all(|b| b == b'-') {
            return None;
        }
        let align = match (left_colon, right_colon) {
            (true, true) => ColAlign::Center,
            (false, true) => ColAlign::Right,
            (true, false) => ColAlign::Left,
            (false, false) => ColAlign::Auto,
        };
        aligns.push(align);
    }
    Some(aligns)
}

/// Check whether `header_raw` followed by `delim_raw` forms a valid GFM pipe table start.
pub(super) fn is_table_start(header_raw: &str, delim_raw: &str) -> bool {
    if !has_unescaped_pipe(header_raw) {
        return false;
    }
    let Some(aligns) = parse_delimiter_row(delim_raw) else {
        return false;
    };
    let header_cells = split_table_cells(header_raw);
    !header_cells.is_empty() && header_cells.len() == aligns.len()
}

/// Check whether `delim_tail` (an incomplete streaming second line without `\n` yet)
/// could still become a valid delimiter row for `header_raw` as more bytes stream in.
pub(super) fn is_partial_delimiter_prefix(header_raw: &str, delim_tail: &str) -> bool {
    let t = delim_tail.trim();
    if t.is_empty() {
        return true;
    }
    if !has_unescaped_pipe(header_raw) {
        return false;
    }
    t.bytes()
        .all(|b| matches!(b, b'|' | b'-' | b':' | b' ' | b'\t'))
        && (t.starts_with('|') || t.starts_with('-') || t.starts_with(':'))
}

fn ends_with_unescaped_pipe(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.last() != Some(&b'|') {
        return false;
    }
    let mut backslashes = 0usize;
    let mut k = bytes.len() - 1;
    while k > 0 && bytes[k - 1] == b'\\' {
        backslashes += 1;
        k -= 1;
    }
    backslashes.is_multiple_of(2)
}

fn find_backtick_run(bytes: &[u8], run: usize) -> Option<usize> {
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let count = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if count == run {
                return Some(i);
            }
            i += count;
        } else {
            i += 1;
        }
    }
    None
}

/// Split a GFM table row into cell strings, respecting backtick code spans and
/// escaped `\|` pipes (while keeping `\|` intact inside `$...$` / `\(...\)` math
/// so norm notation `$\|\theta\|_2$` renders as `‖θ‖₂`).
pub(super) fn split_table_cells(raw: &str) -> Vec<String> {
    let mut s = raw.trim();
    if let Some(after) = s.strip_prefix('|') {
        s = after;
    }
    if ends_with_unescaped_pipe(s) {
        s = &s[..s.len() - 1];
    }

    // Pre-locate inline math byte spans on `s` so `\|` inside math stays `\|`.
    let math_ranges = locate_inline_math_ranges(s);

    let mut cells = Vec::new();
    let mut cur = String::new();
    let bytes = s.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(close) = find_backtick_run(&bytes[i + run..], run) {
                let end = i + run + close + run;
                cur.push_str(&s[i..end]);
                i = end;
                continue;
            }
        }
        if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'|') {
            let in_math = math_ranges.iter().any(|&(a, b)| i >= a && i < b);
            if in_math {
                cur.push_str("\\|");
            } else {
                cur.push('|');
            }
            i += 2;
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let Some(ch) = s[i + 1..].chars().next() else {
                break;
            };
            cur.push('\\');
            cur.push(ch);
            i += 1 + ch.len_utf8();
            continue;
        }
        if bytes[i] == b'|' {
            cells.push(cur.trim().to_string());
            cur.clear();
            i += 1;
            if cells.len() >= MAX_TABLE_COLS {
                break;
            }
            continue;
        }
        let Some(ch) = s[i..].chars().next() else {
            break;
        };
        cur.push(ch);
        i += ch.len_utf8();
    }
    if cells.len() < MAX_TABLE_COLS {
        cells.push(cur.trim().to_string());
    }
    cells
}

fn locate_inline_math_ranges(s: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if bytes[i..].starts_with(b"\\(") {
                if let Some((_, len)) = super::math::scan_paren_math(s, i) {
                    ranges.push((i, i + len));
                    i += len;
                    continue;
                }
            }
            let step = s
                .get(i + 1..)
                .and_then(|r| r.chars().next())
                .map_or(1, |ch| 1 + ch.len_utf8());
            i += step;
            continue;
        }
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(close) = find_backtick_run(&bytes[i + run..], run) {
                i += run + close + run;
                continue;
            }
            i += run;
            continue;
        }
        if bytes[i] == b'$' {
            if let Some((_, len)) = super::math::scan_dollar_math(s, i) {
                ranges.push((i, i + len));
                i += len;
                continue;
            }
        }
        i += s[i..].chars().next().map_or(1, char::len_utf8);
    }
    ranges
}

/// Split a cell's source text on HTML `<br>`, `<br/>`, or `<br />` tags (outside
/// backtick code spans) into logical cell sub-lines.
fn split_cell_br(cell: &str) -> Vec<&str> {
    if !cell.as_bytes().contains(&b'<') {
        return vec![cell];
    }
    let mut parts = Vec::new();
    let bytes = cell.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            let step = cell
                .get(i + 1..)
                .and_then(|r| r.chars().next())
                .map_or(1, |ch| 1 + ch.len_utf8());
            i += step;
            continue;
        }
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if let Some(close) = find_backtick_run(&bytes[i + run..], run) {
                i += run + close + run;
                continue;
            }
            i += run;
            continue;
        }
        if bytes[i] == b'<' {
            if let Some(tag_len) = match_br_tag(&cell[i..]) {
                parts.push(cell[start..i].trim());
                i += tag_len;
                start = i;
                continue;
            }
        }
        i += cell[i..].chars().next().map_or(1, char::len_utf8);
    }
    parts.push(cell[start..].trim());
    parts
}

fn match_br_tag(s: &str) -> Option<usize> {
    let after = s.strip_prefix('<')?;
    let after_bytes = after.as_bytes();
    if after_bytes.len() < 3 || !after_bytes[..2].eq_ignore_ascii_case(b"br") {
        return None;
    }
    let rest = after[2..].trim_start_matches(' ');
    let skipped = after.len() - 2 - rest.len();
    if rest.starts_with('>') {
        Some(1 + 2 + skipped + 1)
    } else if let Some(after_slash) = rest.strip_prefix('/') {
        let trimmed = after_slash.trim_start_matches(' ');
        if trimmed.starts_with('>') {
            let slash_spaces = after_slash.len() - trimmed.len();
            Some(1 + 2 + skipped + 1 + slash_spaces + 1)
        } else {
            None
        }
    } else {
        None
    }
}

type StyledCell = Vec<Vec<Span<'static>>>;

/// Render a parsed pipe table (`raw_lines[0]` = header, `raw_lines[1]` = delimiter,
/// `raw_lines[2..]` = data rows) into Ratatui `Line`s guaranteed `<= max_width`.
pub(super) fn render_table<F>(
    raw_lines: &[&str],
    max_width: u16,
    p: &TuiPalette,
    render_inline: F,
) -> Option<Vec<Line<'static>>>
where
    F: Fn(&str, Style) -> Vec<Span<'static>>,
{
    if raw_lines.len() < 2 {
        return None;
    }
    let mut aligns = parse_delimiter_row(raw_lines[1])?;
    let header_raw = split_table_cells(raw_lines[0]);
    if header_raw.is_empty() || header_raw.len() != aligns.len() {
        return None;
    }
    let ncols = aligns.len();

    let raw_data: Vec<Vec<String>> = raw_lines[2..]
        .iter()
        .take(MAX_TABLE_ROWS)
        .map(|line| {
            let mut row = split_table_cells(line);
            row.resize(ncols, String::new());
            row
        })
        .collect();

    resolve_auto_alignments(&mut aligns, &raw_data);

    let header_base = Style::default().fg(p.accent).add_modifier(Modifier::BOLD);
    let cell_base = Style::default().fg(p.text);
    let placeholder_style = Style::default().fg(p.muted);

    let headers: Vec<StyledCell> = header_raw
        .iter()
        .map(|cell| {
            split_cell_br(cell)
                .into_iter()
                .map(|sub| render_inline(sub, header_base))
                .collect()
        })
        .collect();

    let rows: Vec<Vec<StyledCell>> = raw_data
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| {
                    if is_placeholder(cell) {
                        vec![vec![Span::styled(cell.clone(), placeholder_style)]]
                    } else {
                        split_cell_br(cell)
                            .into_iter()
                            .map(|sub| render_inline(sub, cell_base))
                            .collect()
                    }
                })
                .collect()
        })
        .collect();

    let mut natural = vec![1usize; ncols];
    let mut word_floors = vec![1usize; ncols];
    for (c, hcell) in headers.iter().enumerate() {
        natural[c] = natural[c].max(cell_natural_width(hcell));
        word_floors[c] = word_floors[c].max(cell_word_floor(hcell));
    }
    for row in &rows {
        for (c, dcell) in row.iter().enumerate() {
            natural[c] = natural[c].max(cell_natural_width(dcell));
            word_floors[c] = word_floors[c].max(cell_word_floor(dcell));
        }
    }
    for c in 0..ncols {
        word_floors[c] = word_floors[c].clamp(3.min(natural[c]), 9.min(natural[c]));
    }

    let max_w = usize::from(max_width).max(16);
    let margin = if max_w >= 20 { 2 } else { 0 };
    let box_budget = max_w.saturating_sub(margin);

    // Choose Grid (1-space cell padding), Compact Grid (0-space cell padding),
    // or Stacked Cards on narrow viewports where prose columns would otherwise
    // squeeze below a readable word width.
    let chrome_padded = 3 * ncols + 1;
    let chrome_compact = ncols + 1;
    let natural_sum: usize = natural.iter().sum();

    if chrome_padded + natural_sum <= box_budget {
        return Some(render_grid_table(
            &headers,
            &rows,
            &aligns,
            &natural,
            1,
            margin,
            p,
        ));
    }
    if chrome_compact + natural_sum <= box_budget {
        return Some(render_grid_table(
            &headers,
            &rows,
            &aligns,
            &natural,
            0,
            margin,
            p,
        ));
    }

    let min_readable: usize = word_floors.iter().map(|&f| f.max(5)).sum::<usize>().min(
        natural.iter().map(|&n| n.min(9)).sum(),
    );
    let inner_padded = box_budget.saturating_sub(chrome_padded);
    let inner_compact = box_budget.saturating_sub(chrome_compact);

    if box_budget > chrome_padded && inner_padded >= min_readable {
        let widths = distribute_widths(&natural, &word_floors, inner_padded);
        return Some(render_grid_table(
            &headers,
            &rows,
            &aligns,
            &widths,
            1,
            margin,
            p,
        ));
    }

    if box_budget > chrome_compact && inner_compact >= min_readable {
        let widths = distribute_widths(&natural, &word_floors, inner_compact);
        return Some(render_grid_table(
            &headers,
            &rows,
            &aligns,
            &widths,
            0,
            margin,
            p,
        ));
    }

    Some(render_stacked_cards(&headers, &rows, max_w, margin, p))
}

fn is_placeholder(s: &str) -> bool {
    matches!(s.trim(), "-" | "--" | "---" | "N/A" | "n/a")
}

fn is_numeric_metric(s: &str) -> bool {
    let stripped: String = s
        .trim()
        .chars()
        .filter(|c| !matches!(c, '*' | '`' | '_' | '~'))
        .collect();
    let mut t = stripped.trim();
    if t.is_empty() {
        return false;
    }
    // Strip common leading signs/approximations/currencies.
    t = t.trim_start_matches(['~', '+', '-', '$', '€', '£', '¥', '<', '>', '≤', '≥', '≈', ' ']);
    if t.is_empty() {
        return false;
    }
    let mut saw_digit = false;
    for ch in t.chars() {
        if ch.is_ascii_digit() {
            saw_digit = true;
        } else if matches!(ch, ',' | '.' | '%' | 'x' | '×' | '/' | 'k' | 'M' | 'B') {
            continue;
        } else {
            return false;
        }
    }
    saw_digit
}

fn resolve_auto_alignments(aligns: &mut [ColAlign], raw_data: &[Vec<String>]) {
    for (c, align) in aligns.iter_mut().enumerate() {
        if *align != ColAlign::Auto {
            continue;
        }
        let mut non_placeholder = 0usize;
        let mut all_numeric = true;
        for row in raw_data {
            let cell = row.get(c).map(String::as_str).unwrap_or("").trim();
            if cell.is_empty() || is_placeholder(cell) {
                continue;
            }
            non_placeholder += 1;
            if !is_numeric_metric(cell) {
                all_numeric = false;
                break;
            }
        }
        *align = if non_placeholder > 0 && all_numeric {
            ColAlign::Right
        } else {
            ColAlign::Left
        };
    }
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(Span::width).sum()
}

fn cell_natural_width(cell: &StyledCell) -> usize {
    cell.iter().map(|sub| spans_width(sub)).max().unwrap_or(1).max(1)
}

fn cell_word_floor(cell: &StyledCell) -> usize {
    let mut longest = 1usize;
    for sub in cell {
        let text: String = sub.iter().map(|s| s.content.as_ref()).collect();
        for word in text.split_whitespace() {
            // Sub-tokens separated by `/` can also break cleanly if needed.
            for part in word.split('/') {
                let w = Span::raw(part).width();
                longest = longest.max(w.min(9));
            }
        }
    }
    longest
}

/// Word-floor + proportional-excess column width solver.
///
/// Guarantees `widths.iter().sum::<usize>() <= budget`, protecting each column's
/// unbroken word floor first and distributing remaining space proportionally to
/// `natural[c] - widths[c]` so wide prose columns breathe while compact metric
/// columns waste zero horizontal cells.
fn distribute_widths(natural: &[usize], word_floors: &[usize], budget: usize) -> Vec<usize> {
    let ncols = natural.len();
    if ncols == 0 {
        return Vec::new();
    }
    let nat_sum: usize = natural.iter().sum();
    if nat_sum <= budget {
        return natural.to_vec();
    }
    if budget <= ncols {
        return vec![1; ncols];
    }

    // 1. Start each column at its unbroken word floor (clamped to <= 8 and <= natural[c]).
    let mut widths: Vec<usize> = (0..ncols)
        .map(|c| word_floors[c].min(natural[c]).max(1))
        .collect();
    let used: usize = widths.iter().sum();
    if used > budget {
        widths.fill(1);
        let mut rem = budget - ncols;
        let mut idx = 0usize;
        while rem > 0 {
            if widths[idx] < natural[idx] {
                widths[idx] += 1;
                rem -= 1;
            }
            idx = (idx + 1) % ncols;
            if widths.iter().zip(natural).all(|(w, n)| w >= n) {
                break;
            }
        }
        return widths;
    }
    if used == budget {
        return widths;
    }

    // 2. Distribute remaining budget proportionally to excess `natural[c] - widths[c]`.
    let rem = budget - used;
    let excesses: Vec<usize> = (0..ncols)
        .map(|c| natural[c].saturating_sub(widths[c]))
        .collect();
    let total_excess: usize = excesses.iter().sum();
    if total_excess == 0 {
        return widths;
    }

    let mut added = 0usize;
    for c in 0..ncols {
        if excesses[c] > 0 {
            let share = ((excesses[c] as u128 * rem as u128) / total_excess as u128) as usize;
            let grant = share.min(excesses[c]);
            widths[c] += grant;
            added += grant;
        }
    }

    // Hand out rounding remainder one column at a time to largest remaining excess.
    let mut leftover = rem.saturating_sub(added);
    while leftover > 0 {
        let best = (0..ncols)
            .filter(|&c| widths[c] < natural[c])
            .max_by_key(|&c| natural[c] - widths[c]);
        let Some(c) = best else { break };
        widths[c] += 1;
        leftover -= 1;
    }

    widths
}

/// Word-wrap a styled cell (potentially containing `<br>` sub-lines) to `col_width`
/// display columns, preserving `Span` styles across soft breaks.
fn wrap_styled_cell(cell: &StyledCell, col_width: usize) -> Vec<Vec<Span<'static>>> {
    let cap = col_width.max(1);
    let mut out = Vec::new();
    for sub in cell {
        wrap_span_slice(sub, cap, &mut out);
    }
    if out.is_empty() {
        out.push(Vec::new());
    }
    out
}

fn wrap_span_slice(spans: &[Span<'static>], cap: usize, out: &mut Vec<Vec<Span<'static>>>) {
    if spans.is_empty() {
        out.push(Vec::new());
        return;
    }
    if spans_width(spans) <= cap {
        out.push(spans.to_vec());
        return;
    }

    let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
    if text.is_empty() {
        out.push(Vec::new());
        return;
    }

    let mut span_idx = 0usize;
    let mut span_start = 0usize;
    let mut start = 0usize;

    while start < text.len() {
        let mut used = 0usize;
        let mut end = text.len();
        let mut break_at: Option<usize> = None;

        for (offset, g) in text[start..].grapheme_indices(true) {
            let i = start + offset;
            if g == " " && i > start {
                break_at = Some(i);
            }
            let gw = Span::raw(g).width();
            if used + gw > cap {
                end = if i == start {
                    i + g.len()
                } else {
                    break_at.unwrap_or(i)
                };
                break;
            }
            used += gw;
            // Allow breaking cleanly after `/` or `-` inside long paths/labels when no space precedes.
            if (g == "/" || g == "-") && i + g.len() > start && break_at.is_none() {
                break_at = Some(i + g.len());
            }
        }

        let mut row_spans = Vec::new();
        while span_idx < spans.len() && span_start < end {
            let span = &spans[span_idx];
            let span_end = span_start + span.content.len();
            let left = start.max(span_start);
            let right = end.min(span_end);
            if left < right {
                row_spans.push(Span::styled(text[left..right].to_owned(), span.style));
            }
            if span_end > end {
                break;
            }
            span_start = span_end;
            span_idx += 1;
        }
        trim_trailing_span_spaces(&mut row_spans);
        out.push(row_spans);

        start = end;
        while text[start..].starts_with(' ') {
            start += 1;
        }
    }
}

fn trim_trailing_span_spaces(spans: &mut Vec<Span<'static>>) {
    while let Some(last) = spans.last_mut() {
        let trimmed_len = last.content.trim_end_matches(' ').len();
        if trimmed_len == 0 {
            spans.pop();
        } else {
            if trimmed_len < last.content.len() {
                last.content.to_mut().truncate(trimmed_len);
            }
            break;
        }
    }
}

fn render_horizontal_border(
    widths: &[usize],
    cell_pad: usize,
    margin: usize,
    (left, mid, right, fill): (char, char, char, char),
    border_style: Style,
) -> Line<'static> {
    let mut border = String::with_capacity(widths.iter().sum::<usize>() + widths.len() * 3 + 4);
    border.push(left);
    for (idx, &w) in widths.iter().enumerate() {
        if idx > 0 {
            border.push(mid);
        }
        for _ in 0..(w + cell_pad * 2) {
            border.push(fill);
        }
    }
    border.push(right);
    if margin > 0 {
        Line::from(vec![
            Span::raw(" ".repeat(margin)),
            Span::styled(border, border_style),
        ])
    } else {
        Line::from(vec![Span::styled(border, border_style)])
    }
}

fn render_table_row(
    cells: &[StyledCell],
    widths: &[usize],
    aligns: &[ColAlign],
    cell_pad: usize,
    margin: usize,
    border_style: Style,
) -> (Vec<Line<'static>>, usize) {
    let wrapped: Vec<Vec<Vec<Span<'static>>>> = cells
        .iter()
        .zip(widths.iter())
        .map(|(cell, &w)| wrap_styled_cell(cell, w))
        .collect();
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(1).max(1);

    let mut lines = Vec::with_capacity(height);
    for r in 0..height {
        let mut spans: Vec<Span<'static>> = Vec::with_capacity(widths.len() * 4 + 2);
        if margin > 0 {
            spans.push(Span::raw(" ".repeat(margin)));
        }
        for (c, &col_w) in widths.iter().enumerate() {
            spans.push(Span::styled("│", border_style));
            let cell_spans = wrapped[c].get(r).map(Vec::as_slice).unwrap_or(&[]);
            let used_w = spans_width(cell_spans).min(col_w);
            let extra = col_w.saturating_sub(used_w);
            let (lpad, rpad) = match aligns[c] {
                ColAlign::Left | ColAlign::Auto => (0, extra),
                ColAlign::Right => (extra, 0),
                ColAlign::Center => (extra / 2, extra - extra / 2),
            };
            let total_left = cell_pad + lpad;
            let total_right = rpad + cell_pad;
            if total_left > 0 {
                spans.push(Span::raw(" ".repeat(total_left)));
            }
            spans.extend(cell_spans.iter().cloned());
            if total_right > 0 {
                spans.push(Span::raw(" ".repeat(total_right)));
            }
        }
        spans.push(Span::styled("│", border_style));
        lines.push(Line::from(spans));
    }
    (lines, height)
}

fn render_grid_table(
    headers: &[StyledCell],
    rows: &[Vec<StyledCell>],
    aligns: &[ColAlign],
    widths: &[usize],
    cell_pad: usize,
    margin: usize,
    p: &TuiPalette,
) -> Vec<Line<'static>> {
    let border_style = Style::default().fg(p.muted);
    let header_rule_style = Style::default().fg(p.muted);

    let (header_lines, _) =
        render_table_row(headers, widths, aligns, cell_pad, margin, border_style);

    let mut rendered_rows: Vec<Vec<Line<'static>>> = Vec::with_capacity(rows.len());
    let mut any_multiline_data = false;
    for row in rows {
        let (rlines, h) = render_table_row(row, widths, aligns, cell_pad, margin, border_style);
        if h > 1 {
            any_multiline_data = true;
        }
        rendered_rows.push(rlines);
    }

    let mut out = Vec::with_capacity(rendered_rows.len() * 2 + 4);
    out.push(render_horizontal_border(
        widths,
        cell_pad,
        margin,
        ('╭', '┬', '╮', '─'),
        border_style,
    ));
    out.extend(header_lines);
    out.push(render_horizontal_border(
        widths,
        cell_pad,
        margin,
        ('├', '┼', '┤', '─'),
        header_rule_style,
    ));

    for (idx, rlines) in rendered_rows.into_iter().enumerate() {
        if idx > 0 && any_multiline_data {
            out.push(render_horizontal_border(
                widths,
                cell_pad,
                margin,
                ('├', '┼', '┤', '─'),
                border_style,
            ));
        }
        out.extend(rlines);
    }

    out.push(render_horizontal_border(
        widths,
        cell_pad,
        margin,
        ('╰', '┴', '╯', '─'),
        border_style,
    ));
    out
}

/// Narrow-viewport fallback: renders each row as a crisp aligned key/value card
/// bounded strictly to `max_w`, so a 9-column table in a 40-column split pane
/// stays 100% readable with zero truncation and zero broken borders.
fn render_stacked_cards(
    headers: &[StyledCell],
    rows: &[Vec<StyledCell>],
    max_w: usize,
    margin: usize,
    p: &TuiPalette,
) -> Vec<Line<'static>> {
    let border_style = Style::default().fg(p.muted);
    let key_style = Style::default().fg(p.text_dim).add_modifier(Modifier::BOLD);
    let box_w = max_w.saturating_sub(margin).max(12);
    let inner_w = box_w.saturating_sub(4).max(8); // `│ ` + inner_w + ` │`

    let header_names: Vec<String> = headers
        .iter()
        .map(|h| {
            h.iter()
                .map(|sub| {
                    sub.iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();

    let key_cap = (inner_w / 3).clamp(4, 16);
    let key_w = header_names
        .iter()
        .map(|n| Span::raw(n.as_str()).width().min(key_cap))
        .max()
        .unwrap_or(4)
        .max(2);
    let val_w = inner_w.saturating_sub(key_w + 2).max(4);

    let mut out = Vec::new();
    let top = format!("╭{}╮", "─".repeat(box_w.saturating_sub(2)));
    let mid = format!("├{}┤", "─".repeat(box_w.saturating_sub(2)));
    let bot = format!("╰{}╯", "─".repeat(box_w.saturating_sub(2)));

    if rows.is_empty() {
        // Streaming header-only preview before first data row arrives.
        let mut line_spans = Vec::new();
        if margin > 0 {
            line_spans.push(Span::raw(" ".repeat(margin)));
        }
        line_spans.push(Span::styled(top, border_style));
        out.push(Line::from(line_spans));
        for name in &header_names {
            for wrapped in wrap_span_slice_vec(
                &[Span::styled(
                    name.clone(),
                    Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
                )],
                inner_w,
            ) {
                let used = spans_width(&wrapped);
                let mut sp = Vec::new();
                if margin > 0 {
                    sp.push(Span::raw(" ".repeat(margin)));
                }
                sp.push(Span::styled("│ ", border_style));
                sp.extend(wrapped);
                sp.push(Span::raw(" ".repeat(inner_w.saturating_sub(used))));
                sp.push(Span::styled(" │", border_style));
                out.push(Line::from(sp));
            }
        }
        let mut bot_spans = Vec::new();
        if margin > 0 {
            bot_spans.push(Span::raw(" ".repeat(margin)));
        }
        bot_spans.push(Span::styled(bot, border_style));
        out.push(Line::from(bot_spans));
        return out;
    }

    for (r_idx, row) in rows.iter().enumerate() {
        let mut sep_spans = Vec::new();
        if margin > 0 {
            sep_spans.push(Span::raw(" ".repeat(margin)));
        }
        sep_spans.push(Span::styled(
            if r_idx == 0 { top.clone() } else { mid.clone() },
            border_style,
        ));
        out.push(Line::from(sep_spans));

        for (c, cell) in row.iter().enumerate() {
            let key_label = header_names.get(c).map(String::as_str).unwrap_or("");
            let key_lines = wrap_span_slice_vec(&[Span::styled(key_label.to_string(), key_style)], key_w);
            let val_lines = wrap_styled_cell(cell, val_w);
            let field_h = key_lines.len().max(val_lines.len()).max(1);
            for line_i in 0..field_h {
                let k_spans = key_lines.get(line_i).map(Vec::as_slice).unwrap_or(&[]);
                let v_spans = val_lines.get(line_i).map(Vec::as_slice).unwrap_or(&[]);
                let kw = spans_width(k_spans);
                let vw = spans_width(v_spans);
                let mut sp = Vec::new();
                if margin > 0 {
                    sp.push(Span::raw(" ".repeat(margin)));
                }
                sp.push(Span::styled("│ ", border_style));
                sp.extend(k_spans.iter().cloned());
                sp.push(Span::raw(" ".repeat(key_w.saturating_sub(kw) + 2)));
                sp.extend(v_spans.iter().cloned());
                sp.push(Span::raw(" ".repeat(val_w.saturating_sub(vw))));
                sp.push(Span::styled(" │", border_style));
                out.push(Line::from(sp));
            }
        }
    }

    let mut bot_spans = Vec::new();
    if margin > 0 {
        bot_spans.push(Span::raw(" ".repeat(margin)));
    }
    bot_spans.push(Span::styled(bot, border_style));
    out.push(Line::from(bot_spans));
    out
}

fn wrap_span_slice_vec(spans: &[Span<'static>], cap: usize) -> Vec<Vec<Span<'static>>> {
    let mut out = Vec::new();
    wrap_span_slice(spans, cap.max(1), &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_escaped_pipes_backticks_and_math_norms_cleanly() {
        let row = "| `a | b` | c \\| d | $\\|\\theta\\|_2$ | ~$0.00016 | $0.00009/doc |";
        let cells = split_table_cells(row);
        assert_eq!(
            cells,
            vec![
                "`a | b`",
                "c | d",
                "$\\|\\theta\\|_2$",
                "~$0.00016",
                "$0.00009/doc",
            ]
        );
    }

    #[test]
    fn setext_heading_is_not_mistaken_for_a_table() {
        assert!(!is_table_start("Section Title", "---"));
        assert!(!is_table_start("Just text", "-----"));
        assert!(is_table_start("| A | B |", "|---|---|"));
        assert!(is_table_start("A | B", "--- | ---:"));
    }

    #[test]
    fn nine_column_benchmark_table_fits_every_width_without_truncation() {
        let p = TuiPalette::morpheus();
        let lines = [
            "| Workload | N | Accuracy | Symbol F1 | Precision @ >=0.90 (Cov) | FalseVER @ >=0.90 | Latency | Cost / Item | Verdict |",
            "|---|---|---|---|---|---|---|---|---|",
            "| Exp 1A: Tight 48 px archival crops | 95 | 48.4% | 15.8% | 58.3% (50.5%) | 41.7% | 535 ms | ~$0.00016 | Unusable (no context) |",
            "| Exp 1B: 320x320 Red-Box archival crops | 95 | 86.3% | 81.3% | 98.5% (70.5%) | 1.5% (0.0% @ >=0.95) | 1,224 ms | ~$0.00017 | Genuine Upgrade (beats supervised pySigLib zero-shot!) |",
            "| Exp 4: NEC Site-Condition Spec Checklist | 12 docs (72 dec) | 100.0% (72/72) | -- | 100.0% (100.0%) | 0.0% | 225 ms/doc | $0.00009/doc | Blowout Win (Steve Hoskins Problem #1) |",
        ];

        for width in [40u16, 60, 80, 100, 130, 160, 240] {
            let rendered = render_table(&lines, width, &p, |s, style| {
                vec![Span::styled(s.to_string(), style)]
            })
            .expect("renders 9-col table");

            for line in &rendered {
                assert!(
                    line.width() <= usize::from(width),
                    "row exceeded width {width} (got {}): {:?}",
                    line.width(),
                    line.to_string()
                );
            }
            let all_text: String = rendered
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            // Zero data loss across wrapped cells or narrow cards.
            assert!(all_text.contains("pySigLib"), "width {width}:\n{all_text}");
            assert!(all_text.contains("Hoskins"), "width {width}:\n{all_text}");
            assert!(all_text.contains("$0.00009"), "width {width}:\n{all_text}");
            assert!(all_text.contains('╭'), "width {width}:\n{all_text}");
            assert!(all_text.contains('╯'), "width {width}:\n{all_text}");
            assert!(
                !all_text.contains("|---|---|"),
                "raw separator leaked at width {width}:\n{all_text}"
            );
        }
    }

    #[test]
    fn multibyte_utf8_cells_br_tags_and_pipe_prose_never_panic_on_char_boundaries() {
        let p = TuiPalette::morpheus();
        // Exact crash reproducer (`ı` at byte 29..31) plus `<aı>`, `<—>`, 3-byte glyphs, CJK, and ZWJ emoji.
        let non_delim_with_i = "| twenty-eight ascii bytes...ı | second pipe cell |";
        assert!(!is_table_start("| Header A | Header B |", non_delim_with_i));
        assert_eq!(parse_delimiter_row(non_delim_with_i), None);

        let lines = [
            "| Author / Label | Formula & Norms | Notes |",
            "| :--- | :---: | ---: |",
            "| Kılıç & Yıldız — 2026 | $\\|\\theta\\|_2$ and \\(x_i \\in \\mathbb{R}^d\\) | <aı> vs <—> <br/> line 2 🚀 |",
            "| 中文基准 / 👩‍💻 | `a | ı | —` \\| literal | ±0.05% ≥ 99.9% |",
        ];
        for width in [28u16, 48, 80, 120] {
            let rendered = render_table(&lines, width, &p, |s, style| {
                vec![Span::styled(s.to_string(), style)]
            })
            .expect("renders multibyte UTF-8 table");
            for line in &rendered {
                assert!(
                    line.width() <= usize::from(width),
                    "multibyte row exceeded width {width} (got {}): {:?}",
                    line.width(),
                    line.to_string()
                );
            }
            let all_text = rendered
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(all_text.contains("Kılıç"), "width {width}:\n{all_text}");
            assert!(all_text.contains("<aı>"), "width {width}:\n{all_text}");
            assert!(all_text.contains("<—>"), "width {width}:\n{all_text}");
            assert!(all_text.contains("中文基准"), "width {width}:\n{all_text}");
        }
    }
}
