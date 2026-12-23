//! Zero-dependency native Unicode math / LaTeX renderer for the Morpheus TUI.
//!
//! Renders inline (`$...$`, `\(...\)`) and display (`$$...$$`, `\[...\]`,
//! ```math / ```latex / ```tex) mathematical notation into crisp, zero-tofu
//! BMP Unicode glyphs and multi-row structures (`cases`, `bmatrix`, `pmatrix`,
//! `aligned`) in microseconds. Includes surgical currency / environment-variable
//! disambiguation so `$0.10 / 1M input, $0 output` and `$HOME` stay literal.

use crate::tui_theme::TuiPalette;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;

const MAX_MATH_INPUT_BYTES: usize = 16 * 1024;
const MAX_MATH_DEPTH: usize = 16;
const MAX_MATRIX_ROWS: usize = 64;
const MAX_MATRIX_COLS: usize = 32;

/// Scan `text` starting at `dollar_idx` (where `text.as_bytes()[dollar_idx] == b'$'`).
///
/// Returns `Some((math_source, consumed_bytes_from_dollar_idx))` when a valid,
/// closed inline math expression begins at `dollar_idx`, or `None` for
/// currency (`$0.10 / 1M input, $0 output`, `$5 to $10`), shell variables
/// (`$HOME and $PATH`), escaped `\$`, or unclosed streaming tokens.
pub(super) fn scan_dollar_math(text: &str, dollar_idx: usize) -> Option<(&str, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(dollar_idx) != Some(&b'$') {
        return None;
    }
    if is_escaped(bytes, dollar_idx) {
        return None;
    }

    // Inline `$$ ... $$` on a single line.
    if bytes[dollar_idx..].starts_with(b"$$") {
        if dollar_idx > 0 && bytes[dollar_idx - 1] == b'$' && !is_escaped(bytes, dollar_idx - 1) {
            return None;
        }
        let after = &text[dollar_idx + 2..];
        let mut i = 0usize;
        let ab = after.as_bytes();
        while i + 1 < ab.len() {
            if ab[i] == b'\\' {
                let step = after
                    .get(i + 1..)
                    .and_then(|r| r.chars().next())
                    .map_or(1, |ch| 1 + ch.len_utf8());
                i += step;
                continue;
            }
            if ab[i] == b'`' {
                return None;
            }
            if ab[i] == b'$' && ab[i + 1] == b'$' {
                let inner = &after[..i];
                if inner.trim().is_empty() {
                    return None;
                }
                return Some((inner, i + 4));
            }
            i += after[i..].chars().next().map_or(1, char::len_utf8);
        }
        return None;
    }

    // Single `$ ... $`: check character immediately before opening `$`.
    if dollar_idx > 0 {
        if let Some(prev) = text[..dollar_idx].chars().next_back() {
            if prev.is_ascii_alphanumeric() || prev == '$' {
                return None;
            }
        }
    }

    let after = &text[dollar_idx + 1..];
    let first = after.chars().next()?;
    if first.is_whitespace() || first == '$' {
        return None;
    }

    let ab = after.as_bytes();
    let mut i = 0usize;
    while i < ab.len() {
        if ab[i] == b'\\' {
            let step = after
                .get(i + 1..)
                .and_then(|r| r.chars().next())
                .map_or(1, |ch| 1 + ch.len_utf8());
            i += step;
            continue;
        }
        if ab[i] == b'`' {
            return None;
        }
        if ab[i] == b'$' {
            if i == 0 {
                return None;
            }
            let inner = &after[..i];
            let last = inner.chars().next_back()?;
            if last.is_whitespace() {
                return None;
            }
            // Closing `$` must not be followed by alphanumeric, `_`, or `$`
            // (rejects `$0.10 ... $0`, `$5 and $10`, `$HOME and $PATH`).
            if let Some(next_ch) = after[i + 1..].chars().next() {
                if next_ch.is_ascii_alphanumeric() || next_ch == '_' || next_ch == '$' {
                    return None;
                }
            }
            if looks_like_currency_prose(inner) {
                return None;
            }
            return Some((inner, i + 2));
        }
        i += after[i..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

/// Scan inline `\( ... \)` starting at `idx` where `text[idx..]` begins with `\(`.
pub(super) fn scan_paren_math(text: &str, idx: usize) -> Option<(&str, usize)> {
    let bytes = text.as_bytes();
    if !bytes.get(idx..)?.starts_with(b"\\(") || is_escaped(bytes, idx) {
        return None;
    }
    let after = &text[idx + 2..];
    let ab = after.as_bytes();
    let mut i = 0usize;
    while i + 1 < ab.len() {
        if ab[i] == b'\\' && ab[i + 1] == b')' {
            let inner = &after[..i];
            if inner.trim().is_empty() {
                return None;
            }
            return Some((inner, i + 4));
        }
        if ab[i] == b'\\' {
            let step = after
                .get(i + 1..)
                .and_then(|r| r.chars().next())
                .map_or(1, |ch| 1 + ch.len_utf8());
            i += step;
            continue;
        }
        i += after[i..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

fn is_escaped(bytes: &[u8], idx: usize) -> bool {
    let mut backslashes = 0usize;
    let mut k = idx;
    while k > 0 && bytes[k - 1] == b'\\' {
        backslashes += 1;
        k -= 1;
    }
    !backslashes.is_multiple_of(2)
}

/// Guard against false-positive spans starting with a price/number followed by
/// ordinary English prose words when two `$` happen to appear on one line.
fn looks_like_currency_prose(inner: &str) -> bool {
    let first = match inner.chars().next() {
        Some(c) => c,
        None => return true,
    };
    if !first.is_ascii_digit() {
        return false;
    }
    // Single numeric literal without spaces like `$0$`, `$3.14$`, `$10^{-4}$` is valid math.
    if !inner.contains(char::is_whitespace) {
        return false;
    }
    // Contains LaTeX command or explicit math structure/relation -> real math.
    let has_strong_math = inner
        .bytes()
        .any(|b| matches!(b, b'\\' | b'^' | b'_' | b'=' | b'<' | b'>' | b'{' | b'}'));
    if has_strong_math {
        return false;
    }
    // Otherwise check whether any whitespace-separated token is a multi-letter word
    // (e.g. `$10 per million` vs `$1 + 2 * 3$`).
    for tok in inner.split_whitespace() {
        let letters = tok
            .trim_matches(|c: char| !c.is_ascii_alphabetic())
            .chars()
            .filter(|c| c.is_ascii_alphabetic())
            .count();
        if letters >= 2 {
            return true;
        }
    }
    false
}

/// Convert an inline LaTeX math fragment into clean BMP Unicode.
pub(super) fn render_inline_math(src: &str) -> String {
    if src.len() > MAX_MATH_INPUT_BYTES {
        return src.trim().to_string();
    }
    let rendered = convert_math(src.trim(), 0);
    collapse_math_spaces(&rendered)
}

/// Render a multi-line or single-line display math block (`$$...$$`, `\[...\]`,
/// or ```` ```math ````) into styled Ratatui `Line`s bounded to `max_width`.
pub(super) fn render_display_math(
    src: &str,
    max_width: u16,
    p: &TuiPalette,
) -> Option<Vec<Line<'static>>> {
    if src.len() > MAX_MATH_INPUT_BYTES {
        return None;
    }
    let trimmed = src.trim();
    if trimmed.is_empty() {
        return None;
    }

    let math_lines = render_display_lines(trimmed);
    if math_lines.is_empty() {
        return None;
    }

    let bar_style = Style::default().fg(p.accent_alt).bg(p.surface_alt);
    let math_style = Style::default()
        .fg(p.text)
        .bg(p.surface_alt)
        .add_modifier(Modifier::BOLD);
    let cap = usize::from(max_width).saturating_sub(4).max(12);

    let mut out = Vec::with_capacity(math_lines.len());
    for mline in math_lines {
        for wrapped in wrap_math_row(&mline, cap) {
            out.push(Line::from(vec![
                Span::styled("  ▎ ", bar_style),
                Span::styled(wrapped, math_style),
            ]));
        }
    }
    Some(out)
}

fn render_display_lines(src: &str) -> Vec<String> {
    // Check for top-level aligned/align/gather block.
    if let Some((prefix, env, body, suffix)) = extract_outer_env(src) {
        let pre = if prefix.trim().is_empty() {
            String::new()
        } else {
            format!("{} ", collapse_math_spaces(&convert_math(prefix.trim(), 0)))
        };
        let suf = if suffix.trim().is_empty() {
            String::new()
        } else {
            format!(" {}", collapse_math_spaces(&convert_math(suffix.trim(), 0)))
        };
        let env_rows = match env {
            "cases" => format_cases_block(body),
            "bmatrix" => format_matrix_block(body, ('⎡', '⎢', '⎣', '['), ('⎤', '⎥', '⎦', ']')),
            "pmatrix" => format_matrix_block(body, ('⎛', '⎜', '⎝', '('), ('⎞', '⎟', '⎠', ')')),
            "Bmatrix" => format_matrix_block(body, ('⎧', '⎨', '⎩', '{'), ('⎫', '⎬', '⎭', '}')),
            "vmatrix" => format_matrix_block(body, ('│', '│', '│', '|'), ('│', '│', '│', '|')),
            "Vmatrix" => format_matrix_block(body, ('‖', '‖', '‖', '‖'), ('‖', '‖', '‖', '‖')),
            "matrix" | "array" => {
                format_matrix_block(body, (' ', ' ', ' ', ' '), (' ', ' ', ' ', ' '))
            }
            "aligned" | "align" | "align*" | "eqnarray" | "eqnarray*" | "split" => {
                format_aligned_block(body)
            }
            "gather" | "gather*" => split_latex_rows(body)
                .into_iter()
                .map(|r| collapse_math_spaces(&convert_math(r.trim(), 0)))
                .filter(|r| !r.is_empty())
                .collect(),
            _ => vec![collapse_math_spaces(&convert_math(body, 0))],
        };
        if env_rows.is_empty() {
            return Vec::new();
        }
        let mid = env_rows.len() / 2;
        let pre_pad = " ".repeat(display_width(&pre));
        return env_rows
            .into_iter()
            .enumerate()
            .map(|(idx, row)| {
                let left = if idx == mid {
                    pre.as_str()
                } else {
                    pre_pad.as_str()
                };
                let right = if idx == mid { suf.as_str() } else { "" };
                format!("{left}{row}{right}")
            })
            .collect();
    }

    // Top-level `\\` line breaks outside environments.
    let rows = split_latex_rows(src);
    if rows.len() > 1 {
        return rows
            .into_iter()
            .map(|r| collapse_math_spaces(&convert_math(r.trim(), 0)))
            .filter(|r| !r.is_empty())
            .collect();
    }

    vec![collapse_math_spaces(&convert_math(src, 0))]
}

fn extract_outer_env(src: &str) -> Option<(&str, &str, &str, &str)> {
    let begin_idx = src.find("\\begin{")?;
    let after_begin = &src[begin_idx + 7..];
    let env_end = after_begin.find('}')?;
    let env = &after_begin[..env_end];
    let mut body_start = begin_idx + 7 + env_end + 1;
    // `array` has an optional/mandatory column spec `{cc}` right after `\begin{array}`.
    if env == "array" && src[body_start..].trim_start().starts_with('{') {
        let ws = src[body_start..].len() - src[body_start..].trim_start().len();
        if let Some((_, consumed)) = read_braced(&src[body_start + ws..]) {
            body_start += ws + consumed;
        }
    }
    let end_tag = format!("\\end{{{env}}}");
    let rel_end = src[body_start..].rfind(&end_tag)?;
    let body = &src[body_start..body_start + rel_end];
    let prefix = &src[..begin_idx];
    let suffix = &src[body_start + rel_end + end_tag.len()..];
    Some((prefix, env, body, suffix))
}

fn split_latex_rows(src: &str) -> Vec<&str> {
    let mut rows = Vec::new();
    let bytes = src.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut brace_depth = 0usize;
    let mut env_depth = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"\\begin{") {
            env_depth += 1;
            i += 7;
            continue;
        }
        if bytes[i..].starts_with(b"\\end{") {
            env_depth = env_depth.saturating_sub(1);
            i += 5;
            continue;
        }
        match bytes[i] {
            b'{' => {
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                i += 1;
            }
            b'\\' if brace_depth == 0 && env_depth == 0 && bytes.get(i + 1) == Some(&b'\\') => {
                rows.push(&src[start..i]);
                i += 2;
                // Optional row spacing `\\[4pt]`.
                let trimmed = src[i..].trim_start_matches(' ');
                let skipped = src[i..].len() - trimmed.len();
                if trimmed.starts_with('[') {
                    if let Some(close) = trimmed.find(']') {
                        i += skipped + close + 1;
                    }
                }
                start = i;
            }
            b'\\' => {
                let step = src
                    .get(i + 1..)
                    .and_then(|r| r.chars().next())
                    .map_or(1, |ch| 1 + ch.len_utf8());
                i += step;
            }
            _ => {
                i += src[i..].chars().next().map_or(1, char::len_utf8);
            }
        }
    }
    if start <= src.len() {
        let tail = &src[start..];
        if !tail.trim().is_empty() || rows.is_empty() {
            rows.push(tail);
        }
    }
    rows.truncate(MAX_MATRIX_ROWS);
    rows
}

fn split_latex_cols(row: &str) -> Vec<&str> {
    let mut cols = Vec::new();
    let bytes = row.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                let step = row
                    .get(i + 1..)
                    .and_then(|r| r.chars().next())
                    .map_or(1, |ch| 1 + ch.len_utf8());
                i += step;
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'&' if depth == 0 => {
                cols.push(&row[start..i]);
                i += 1;
                start = i;
            }
            _ => i += row[i..].chars().next().map_or(1, char::len_utf8),
        }
    }
    cols.push(&row[start..]);
    cols.truncate(MAX_MATRIX_COLS);
    cols
}

fn format_cases_block(body: &str) -> Vec<String> {
    let raw_rows = split_latex_rows(body);
    let mut parsed: Vec<(String, String)> = Vec::new();
    let mut max_lhs = 0usize;
    for r in raw_rows {
        let trimmed = r.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols = split_latex_cols(trimmed);
        let lhs = collapse_math_spaces(&convert_math(cols[0].trim(), 1));
        let rhs = if cols.len() > 1 {
            collapse_math_spaces(
                &cols[1..]
                    .iter()
                    .map(|c| convert_math(c.trim(), 1))
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        } else {
            String::new()
        };
        max_lhs = max_lhs.max(display_width(&lhs));
        parsed.push((lhs, rhs));
    }
    let n = parsed.len();
    parsed
        .into_iter()
        .enumerate()
        .map(|(idx, (lhs, rhs))| {
            let brace = match (n, idx) {
                (1, _) => '{',
                (2, 0) => '⎧',
                (2, _) => '⎩',
                (_, 0) => '⎧',
                (_, i) if i + 1 == n => '⎩',
                (_, i) if i == n / 2 => '⎨',
                _ => '⎪',
            };
            if rhs.is_empty() {
                format!("{brace} {lhs}")
            } else {
                let pad = " ".repeat(max_lhs.saturating_sub(display_width(&lhs)));
                format!("{brace} {lhs}{pad}   {rhs}")
            }
        })
        .collect()
}

fn format_matrix_block(
    body: &str,
    left: (char, char, char, char),
    right: (char, char, char, char),
) -> Vec<String> {
    let raw_rows = split_latex_rows(body);
    let mut grid: Vec<Vec<String>> = Vec::new();
    let mut ncols = 0usize;
    for r in raw_rows {
        let trimmed = r.trim();
        if trimmed.is_empty() {
            continue;
        }
        let row_cells: Vec<String> = split_latex_cols(trimmed)
            .into_iter()
            .map(|c| collapse_math_spaces(&convert_math(c.trim(), 1)))
            .collect();
        ncols = ncols.max(row_cells.len());
        grid.push(row_cells);
    }
    if grid.is_empty() {
        return Vec::new();
    }
    let mut widths = vec![0usize; ncols];
    for row in &grid {
        for (c, cell) in row.iter().enumerate() {
            widths[c] = widths[c].max(display_width(cell));
        }
    }
    let n = grid.len();
    grid.into_iter()
        .enumerate()
        .map(|(idx, row)| {
            let (lb, rb) = match (n, idx) {
                (1, _) => (left.3, right.3),
                (_, 0) => (left.0, right.0),
                (_, i) if i + 1 == n => (left.2, right.2),
                _ => (left.1, right.1),
            };
            let mut inner = String::new();
            for (c, &w) in widths.iter().enumerate() {
                if c > 0 {
                    inner.push_str("  ");
                }
                let cell = row.get(c).map(String::as_str).unwrap_or("");
                let pad = w.saturating_sub(display_width(cell));
                inner.push_str(&" ".repeat(pad));
                inner.push_str(cell);
            }
            if lb == ' ' && rb == ' ' {
                inner
            } else {
                format!("{lb} {inner} {rb}")
            }
        })
        .collect()
}

fn format_aligned_block(body: &str) -> Vec<String> {
    let raw_rows = split_latex_rows(body);
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut max_lhs = 0usize;
    let mut any_amp = false;
    for r in raw_rows {
        let trimmed = r.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cols = split_latex_cols(trimmed);
        let lhs = collapse_math_spaces(&convert_math(cols[0].trim(), 1));
        if cols.len() > 1 {
            any_amp = true;
            max_lhs = max_lhs.max(display_width(&lhs));
            let rhs = collapse_math_spaces(
                &cols[1..]
                    .iter()
                    .map(|c| convert_math(c.trim(), 1))
                    .collect::<Vec<_>>()
                    .join(" "),
            );
            rows.push((lhs, rhs));
        } else {
            rows.push((lhs, String::new()));
        }
    }
    if !any_amp {
        return rows.into_iter().map(|(l, _)| l).collect();
    }
    rows.into_iter()
        .map(|(lhs, rhs)| {
            if rhs.is_empty() {
                lhs
            } else {
                let pad = " ".repeat(max_lhs.saturating_sub(display_width(&lhs)));
                if lhs.is_empty() {
                    format!("{pad}{rhs}")
                } else {
                    format!("{lhs}{pad} {rhs}")
                }
            }
        })
        .collect()
}

fn wrap_math_row(s: &str, max_cols: usize) -> Vec<String> {
    if display_width(s) <= max_cols || max_cols < 4 {
        return vec![s.to_string()];
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < s.len() {
        let mut cols = 0usize;
        let mut end = s.len();
        let mut last_space = None;
        for (off, g) in s[start..].grapheme_indices(true) {
            let idx = start + off;
            if g == " " && idx > start {
                last_space = Some(idx);
            }
            let w = Span::raw(g).width();
            if cols + w > max_cols {
                end = if idx == start {
                    idx + g.len()
                } else {
                    last_space.unwrap_or(idx)
                };
                break;
            }
            cols += w;
        }
        out.push(s[start..end].trim_end().to_string());
        start = end;
        while s[start..].starts_with(' ') {
            start += 1;
        }
    }
    out
}

fn display_width(s: &str) -> usize {
    s.graphemes(true).map(|g| Span::raw(g).width()).sum()
}

fn collapse_math_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if matches!(ch, '\n' | '\r' | '\t' | ' ') {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

fn convert_math(src: &str, depth: usize) -> String {
    if depth > MAX_MATH_DEPTH {
        return src.to_string();
    }
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    let bytes = src.as_bytes();

    while i < bytes.len() {
        // Inline environments (`\begin{bmatrix}...\end{bmatrix}` inside inline math).
        if bytes[i..].starts_with(b"\\begin{") {
            if let Some((prefix, env, body, suffix)) = extract_outer_env(&src[i..]) {
                if prefix.is_empty() {
                    let inline_env = format_inline_env(env, body, depth + 1);
                    out.push_str(&inline_env);
                    let consumed = src[i..].len() - suffix.len();
                    i += consumed;
                    continue;
                }
            }
        }

        match bytes[i] {
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    break;
                }
                // Single non-alpha escaped char: `\{`, `\}`, `\|`, `\,`, `\;`, `\:`, `\!`, `\%`, `\$`, `\_`, `\#`, `\&`, `\ `.
                if !bytes[i].is_ascii_alphabetic() {
                    let Some(ch) = src[i..].chars().next() else {
                        break;
                    };
                    match ch {
                        '{' => out.push('{'),
                        '}' => out.push('}'),
                        '|' => out.push('‖'),
                        ',' | ';' | ':' | ' ' => out.push(' '),
                        '!' => {}
                        '\\' => out.push_str("; "),
                        other => out.push(other),
                    }
                    i += ch.len_utf8();
                    continue;
                }
                let cmd_start = i;
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                // Consume optional star on commands like `\operatorname*`.
                if bytes.get(i) == Some(&b'*') && &src[cmd_start..i] == "operatorname" {
                    i += 1;
                }
                let cmd = &src[cmd_start..i].trim_end_matches('*');
                i += handle_command(cmd, &src[i..], &mut out, depth + 1);
            }
            b'^' => {
                i += 1;
                let (arg, consumed) = read_script_arg(&src[i..], depth + 1);
                i += consumed;
                append_superscript(&mut out, &arg);
            }
            b'_' => {
                i += 1;
                let (arg, consumed) = read_script_arg(&src[i..], depth + 1);
                i += consumed;
                append_subscript(&mut out, &arg);
            }
            b'{' => {
                if let Some((inner, consumed)) = read_braced(&src[i..]) {
                    out.push_str(&convert_math(inner, depth + 1));
                    i += consumed;
                } else {
                    i += 1;
                }
            }
            b'}' => {
                i += 1;
            }
            b'~' => {
                out.push(' ');
                i += 1;
            }
            _ => {
                let Some(ch) = src[i..].chars().next() else {
                    break;
                };
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

fn format_inline_env(env: &str, body: &str, depth: usize) -> String {
    let rows: Vec<String> = split_latex_rows(body)
        .into_iter()
        .map(|r| {
            split_latex_cols(r.trim())
                .into_iter()
                .map(|c| collapse_math_spaces(&convert_math(c.trim(), depth)))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|r| !r.is_empty())
        .collect();
    let joined = rows.join("; ");
    match env {
        "bmatrix" => format!("[{joined}]"),
        "pmatrix" => format!("({joined})"),
        "Bmatrix" => format!("{{{joined}}}"),
        "vmatrix" => format!("|{joined}|"),
        "Vmatrix" => format!("‖{joined}‖"),
        "cases" => format!("{{ {joined} }}"),
        _ => joined,
    }
}

/// Read `{...}` starting at `s[0] == '{'`, returning `(inner_slice, total_bytes_consumed)`.
fn read_braced(s: &str) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                let step = s
                    .get(i + 1..)
                    .and_then(|r| r.chars().next())
                    .map_or(1, |ch| 1 + ch.len_utf8());
                i += step;
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return Some((&s[1..i - 1], i));
                }
            }
            _ => i += s[i..].chars().next().map_or(1, char::len_utf8),
        }
    }
    None
}

/// Read optional `[...]` argument starting after whitespace.
fn read_optional_bracket(s: &str) -> Option<(&str, usize)> {
    let ws = s.len() - s.trim_start_matches([' ', '\t']).len();
    let rest = &s[ws..];
    if !rest.starts_with('[') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                let step = rest
                    .get(i + 1..)
                    .and_then(|r| r.chars().next())
                    .map_or(1, |ch| 1 + ch.len_utf8());
                i += step;
            }
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return Some((&rest[1..i - 1], ws + i));
                }
            }
            _ => i += rest[i..].chars().next().map_or(1, char::len_utf8),
        }
    }
    None
}

/// Read one LaTeX command argument (skipping leading spaces): either `{...}`,
/// `\command`, or a single non-space character.
fn read_cmd_arg(s: &str) -> (&str, usize) {
    let trimmed = s.trim_start_matches([' ', '\t']);
    let ws = s.len() - trimmed.len();
    if trimmed.is_empty() {
        return ("", ws);
    }
    if let Some((inner, consumed)) = read_braced(trimmed) {
        return (inner, ws + consumed);
    }
    if let Some(after_slash) = trimmed.strip_prefix('\\') {
        let bytes = trimmed.as_bytes();
        if bytes.len() >= 2 && !bytes[1].is_ascii_alphabetic() {
            let ch_len = after_slash.chars().next().map_or(1, char::len_utf8);
            return (&trimmed[..1 + ch_len], ws + 1 + ch_len);
        }
        let mut end = 1usize;
        while end < bytes.len() && bytes[end].is_ascii_alphabetic() {
            end += 1;
        }
        return (&trimmed[..end], ws + end);
    }
    let Some(ch) = trimmed.chars().next() else {
        return ("", ws);
    };
    (&trimmed[..ch.len_utf8()], ws + ch.len_utf8())
}

fn read_script_arg(s: &str, depth: usize) -> (String, usize) {
    let (raw, consumed) = read_cmd_arg(s);
    (convert_math(raw, depth), consumed)
}

fn handle_command(cmd: &str, rest: &str, out: &mut String, depth: usize) -> usize {
    // `\left` and `\right` consume their following delimiter token (`(`, `)`, `[`, `]`, `\{`, `\|`, `.`, `\langle`, etc.).
    if cmd == "left" || cmd == "right" || cmd == "bigl" || cmd == "bigr" || cmd == "Bigl" || cmd == "Bigr" {
        let trimmed = rest.trim_start_matches([' ', '\t']);
        let ws = rest.len() - trimmed.len();
        if trimmed.is_empty() {
            return ws;
        }
        if trimmed.starts_with('.') {
            return ws + 1;
        }
        let (delim, consumed) = read_cmd_arg(trimmed);
        let rendered = convert_math(delim, depth);
        out.push_str(&rendered);
        return ws + consumed;
    }

    // Fractions: `\frac{num}{den}`, `\dfrac`, `\tfrac`, `\cfrac`.
    if matches!(cmd, "frac" | "dfrac" | "tfrac" | "cfrac") {
        let (num_raw, c1) = read_cmd_arg(rest);
        let (den_raw, c2) = read_cmd_arg(&rest[c1..]);
        let num = collapse_math_spaces(&convert_math(num_raw, depth));
        let den = collapse_math_spaces(&convert_math(den_raw, depth));
        let num_str = if needs_numer_parens(&num) {
            format!("({num})")
        } else {
            num
        };
        let den_str = if needs_denom_parens(&den) {
            format!("({den})")
        } else {
            den
        };
        out.push_str(&num_str);
        out.push('/');
        out.push_str(&den_str);
        return c1 + c2;
    }

    if cmd == "binom" || cmd == "tbinom" || cmd == "dbinom" {
        let (n_raw, c1) = read_cmd_arg(rest);
        let (k_raw, c2) = read_cmd_arg(&rest[c1..]);
        let n = collapse_math_spaces(&convert_math(n_raw, depth));
        let k = collapse_math_spaces(&convert_math(k_raw, depth));
        out.push_str(&format!("C({n}, {k})"));
        return c1 + c2;
    }

    if cmd == "sqrt" {
        let mut consumed = 0usize;
        let mut root: Option<String> = None;
        if let Some((opt, c_opt)) = read_optional_bracket(rest) {
            root = Some(collapse_math_spaces(&convert_math(opt, depth)));
            consumed += c_opt;
        }
        let (rad_raw, c_rad) = read_cmd_arg(&rest[consumed..]);
        consumed += c_rad;
        let rad = collapse_math_spaces(&convert_math(rad_raw, depth));
        let prefix = match root.as_deref() {
            None | Some("") | Some("2") => "√".to_string(),
            Some("3") => "∛".to_string(),
            Some("4") => "∜".to_string(),
            Some(r) => {
                let mut s = String::new();
                if let Some(sup) = try_superscript_all(r) {
                    s.push_str(&sup);
                } else {
                    s.push_str(&format!("({r})"));
                }
                s.push('√');
                s
            }
        };
        out.push_str(&prefix);
        if is_atomic_radicand(&rad) {
            out.push_str(&rad);
        } else {
            out.push('(');
            out.push_str(&rad);
            out.push(')');
        }
        return consumed;
    }

    // Blackboard bold (`\mathbb{R}` -> `ℝ`).
    if cmd == "mathbb" {
        let (arg, consumed) = read_cmd_arg(rest);
        for ch in arg.trim().chars() {
            match ch {
                'R' => out.push('ℝ'),
                'N' => out.push('ℕ'),
                'Z' => out.push('ℤ'),
                'Q' => out.push('ℚ'),
                'C' => out.push('ℂ'),
                'H' => out.push('ℍ'),
                'P' => out.push('ℙ'),
                other => out.push(other),
            }
        }
        return consumed;
    }

    // Text / font wrappers (`\text{...}`, `\mathrm{...}`, `\mathbf{...}`, etc.).
    if matches!(
        cmd,
        "text"
            | "textrm"
            | "textbf"
            | "textit"
            | "texttt"
            | "textsf"
            | "mbox"
            | "hbox"
    ) {
        let (arg, consumed) = read_cmd_arg(rest);
        out.push_str(arg);
        return consumed;
    }
    if matches!(
        cmd,
        "mathrm"
            | "mathbf"
            | "mathit"
            | "mathsf"
            | "mathtt"
            | "mathcal"
            | "mathscr"
            | "mathfrak"
            | "boldsymbol"
            | "bm"
            | "operatorname"
            | "underline"
    ) {
        let (arg, consumed) = read_cmd_arg(rest);
        out.push_str(&convert_math(arg, depth));
        return consumed;
    }

    // Combining accents (`\hat{x}`, `\bar{x}`, `\tilde{x}`, `\vec{x}`, `\dot{x}`, `\ddot{x}`).
    if let Some((mark, fallback)) = match cmd {
        "hat" | "widehat" => Some(('\u{0302}', "hat")),
        "bar" | "overline" => Some(('\u{0304}', "bar")),
        "tilde" | "widetilde" => Some(('\u{0303}', "~")),
        "dot" => Some(('\u{0307}', "dot")),
        "ddot" => Some(('\u{0308}', "ddot")),
        "vec" | "overrightarrow" => Some(('\u{20D7}', "vec")),
        _ => None,
    } {
        let (arg_raw, consumed) = read_cmd_arg(rest);
        let arg = collapse_math_spaces(&convert_math(arg_raw, depth));
        let mut graphemes = arg.graphemes(true);
        if let (Some(g), None) = (graphemes.next(), graphemes.next()) {
            // Avoid combining marks on multi-char tokens; single base glyph combines cleanly.
            if mark == '\u{20D7}' {
                // `\u{20D7}` has Spotty support in some terminal fonts; `x⃗` vs `vec(x)`:
                // use combining circumflex/macron/tilde/dot for BMP accents and clean arrow/hat.
                out.push_str(g);
                out.push('\u{0302}');
            } else {
                out.push_str(g);
                out.push(mark);
            }
            if mark == '\u{20D7}' {
                // Undo circumflex and format vector cleanly without font-dependent U+20D7 tofu.
                out.pop();
            }
        } else if fallback == "~" {
            out.push('~');
            out.push_str(&arg);
        } else {
            out.push_str(&format!("{fallback}({arg})"));
        }
        return consumed;
    }

    //oversets /stacking `\overset{a}{b}` -> `b^a`, `\underset{a}{b}` -> `b_a`.
    if cmd == "overset" {
        let (top_raw, c1) = read_cmd_arg(rest);
        let (base_raw, c2) = read_cmd_arg(&rest[c1..]);
        out.push_str(&convert_math(base_raw, depth));
        let top = convert_math(top_raw, depth);
        append_superscript(out, &top);
        return c1 + c2;
    }
    if cmd == "underset" {
        let (bot_raw, c1) = read_cmd_arg(rest);
        let (base_raw, c2) = read_cmd_arg(&rest[c1..]);
        out.push_str(&convert_math(base_raw, depth));
        let bot = convert_math(bot_raw, depth);
        append_subscript(out, &bot);
        return c1 + c2;
    }

    // Symbol & named-operator lookup.
    if let Some(sym) = lookup_symbol(cmd) {
        out.push_str(sym);
        // Consume a single separating space after `\alpha x` -> `α x` vs `\alpha` before punctuation.
        // Wait: in LaTeX `\alpha x` has a space only to terminate `\alpha`, whereas `\in B` NEEDS spaces around `∈`!
        // Keep a clean rule: skip spaces only if `sym` is a Greek letter / identifier AND next char is `[_^({),\].;:]`,
        // otherwise let normal spacing breathe!
        if is_letter_symbol(cmd) {
            let trimmed = rest.trim_start_matches(' ');
            if trimmed
                .chars()
                .next()
                .is_some_and(|c| matches!(c, '_' | '^' | '(' | ')' | '[' | ']' | ',' | '.' | ';' | ':'))
            {
                return rest.len() - trimmed.len();
            }
        }
        return 0;
    }

    // Standard named math functions (`\sin`, `\log`, `\lim`, `\argmax`, etc.).
    if is_named_function(cmd) {
        out.push_str(cmd);
        return 0;
    }

    // Formatting spacing/style directives that take no text output (`\displaystyle`, `\limits`, `\nonumber`, etc.).
    if matches!(
        cmd,
        "displaystyle"
            | "textstyle"
            | "scriptstyle"
            | "scriptscriptstyle"
            | "limits"
            | "nolimits"
            | "nonumber"
            | "notag"
            | "relax"
    ) {
        return rest.len() - rest.trim_start_matches(' ').len();
    }
    if matches!(cmd, "label" | "tag" | "hspace" | "vspace" | "phantom") {
        let (_, consumed) = read_cmd_arg(rest);
        return consumed;
    }

    // Unknown command: emit command name without noisy backslash so `\softmax(x)` -> `softmax(x)`.
    out.push_str(cmd);
    0
}

fn needs_numer_parens(num: &str) -> bool {
    let mut depth = 0i32;
    for (idx, ch) in num.char_indices() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            '+' | '=' if depth == 0 && idx > 0 => return true,
            '-' if depth == 0 && idx > 0 => return true,
            ' ' if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

fn needs_denom_parens(den: &str) -> bool {
    if den.is_empty() {
        return false;
    }
    if (den.starts_with('(') && den.ends_with(')'))
        || (den.starts_with('[') && den.ends_with(']'))
        || (den.starts_with('‖') && den.ends_with('‖'))
    {
        return false;
    }
    // Pure digits/decimals (`2`, `100`, `0.5`).
    if den.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return false;
    }
    // Optional single differential prefix (`∂`, `Δ`, `∇`, `d`) + single base glyph + optional Unicode scripts.
    let stripped = den
        .strip_prefix(['∂', 'Δ', '∇'])
        .unwrap_or(den);
    let mut chars = stripped.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    !(first.is_alphabetic() && chars.all(is_unicode_script_char))
}

fn is_atomic_radicand(rad: &str) -> bool {
    if rad.is_empty() || rad.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    let mut chars = rad.chars();
    chars
        .next()
        .is_some_and(|first| first.is_alphabetic() && chars.all(is_unicode_script_char))
}

fn is_unicode_script_char(ch: char) -> bool {
    matches!(
        ch,
        '⁰' | '¹'
            | '²'
            | '³'
            | '⁴'
            | '⁵'
            | '⁶'
            | '⁷'
            | '⁸'
            | '⁹'
            | '⁺'
            | '⁻'
            | '⁼'
            | '⁽'
            | '⁾'
            | 'ⁱ'
            | 'ⁿ'
            | 'ᵀ'
            | '₀'
            | '₁'
            | '₂'
            | '₃'
            | '₄'
            | '₅'
            | '₆'
            | '₇'
            | '₈'
            | '₉'
            | '₊'
            | '₋'
            | '₌'
            | '₍'
            | '₎'
            | 'ₐ'
            | 'ₑ'
            | 'ₕ'
            | 'ᵢ'
            | 'ⱼ'
            | 'ₖ'
            | 'ₗ'
            | 'ₘ'
            | 'ₙ'
            | 'ₒ'
            | 'ₚ'
            | 'ᵣ'
            | 'ₛ'
            | 'ₜ'
            | 'ᵤ'
            | 'ᵥ'
            | 'ₓ'
            | '\u{0302}'
            | '\u{0303}'
            | '\u{0304}'
            | '\u{0307}'
            | '\u{0308}'
    )
}

fn map_superscript_char(ch: char) -> Option<char> {
    match ch {
        '0' => Some('⁰'),
        '1' => Some('¹'),
        '2' => Some('²'),
        '3' => Some('³'),
        '4' => Some('⁴'),
        '5' => Some('⁵'),
        '6' => Some('⁶'),
        '7' => Some('⁷'),
        '8' => Some('⁸'),
        '9' => Some('⁹'),
        '+' => Some('⁺'),
        '-' | '−' => Some('⁻'),
        '=' => Some('⁼'),
        '(' => Some('⁽'),
        ')' => Some('⁾'),
        'i' => Some('ⁱ'),
        'k' => Some('ᵏ'),
        'm' => Some('ᵐ'),
        'n' => Some('ⁿ'),
        't' => Some('ᵗ'),
        'x' => Some('ˣ'),
        'y' => Some('ʸ'),
        'T' | '⊤' => Some('ᵀ'),
        '°' => Some('°'),
        '′' | '\'' => Some('′'),
        _ => None,
    }
}

fn map_subscript_char(ch: char) -> Option<char> {
    match ch {
        '0' => Some('₀'),
        '1' => Some('₁'),
        '2' => Some('₂'),
        '3' => Some('₃'),
        '4' => Some('₄'),
        '5' => Some('₅'),
        '6' => Some('₆'),
        '7' => Some('₇'),
        '8' => Some('₈'),
        '9' => Some('₉'),
        '+' => Some('₊'),
        '-' | '−' => Some('₋'),
        '=' => Some('₌'),
        '(' => Some('₍'),
        ')' => Some('₎'),
        'a' => Some('ₐ'),
        'e' => Some('ₑ'),
        'h' => Some('ₕ'),
        'i' => Some('ᵢ'),
        'j' => Some('ⱼ'),
        'k' => Some('ₖ'),
        'l' => Some('ₗ'),
        'm' => Some('ₘ'),
        'n' => Some('ₙ'),
        'o' => Some('ₒ'),
        'p' => Some('ₚ'),
        'r' => Some('ᵣ'),
        's' => Some('ₛ'),
        't' => Some('ₜ'),
        'u' => Some('ᵤ'),
        'v' => Some('ᵥ'),
        'x' => Some('ₓ'),
        _ => None,
    }
}

fn try_superscript_all(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(t.len() * 3);
    for ch in t.chars() {
        if ch == ' ' {
            continue;
        }
        out.push(map_superscript_char(ch)?);
    }
    (!out.is_empty()).then_some(out)
}

fn try_subscript_all(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(t.len() * 3);
    for ch in t.chars() {
        if ch == ' ' {
            continue;
        }
        out.push(map_subscript_char(ch)?);
    }
    (!out.is_empty()).then_some(out)
}

fn append_superscript(out: &mut String, arg: &str) {
    let t = arg.trim();
    if t.is_empty() {
        return;
    }
    if matches!(t, "†" | "‡" | "°" | "′" | "″" | "∗" | "*") {
        if t == "*" {
            out.push('*');
        } else {
            out.push_str(t);
        }
        return;
    }
    if let Some(sup) = try_superscript_all(t) {
        out.push_str(&sup);
    } else if t.chars().count() == 1 {
        out.push('^');
        out.push_str(t);
    } else {
        out.push_str(&format!("^({t})"));
    }
}

fn append_subscript(out: &mut String, arg: &str) {
    let t = arg.trim();
    if t.is_empty() {
        return;
    }
    // Keep multi-letter English identifiers like `x_{\text{max}}` or `d_{\text{model}}`
    // as clean `x_max` / `d_model` rather than turning `_m` or `_a` into mixed glyphs.
    let is_word = t.chars().count() >= 2 && t.chars().all(|c| c.is_alphabetic());
    if !is_word {
        if let Some(sub) = try_subscript_all(t) {
            out.push_str(&sub);
            return;
        }
    }
    if t.chars().all(char::is_alphanumeric) || t.chars().count() == 1 {
        out.push('_');
        out.push_str(t);
    } else {
        out.push_str(&format!("_({t})"));
    }
}

fn is_letter_symbol(cmd: &str) -> bool {
    matches!(
        cmd,
        "alpha"
            | "beta"
            | "gamma"
            | "delta"
            | "epsilon"
            | "varepsilon"
            | "zeta"
            | "eta"
            | "theta"
            | "vartheta"
            | "iota"
            | "kappa"
            | "lambda"
            | "mu"
            | "nu"
            | "xi"
            | "pi"
            | "varpi"
            | "rho"
            | "varrho"
            | "sigma"
            | "varsigma"
            | "tau"
            | "upsilon"
            | "phi"
            | "varphi"
            | "chi"
            | "psi"
            | "omega"
            | "Gamma"
            | "Delta"
            | "Theta"
            | "Lambda"
            | "Xi"
            | "Pi"
            | "Sigma"
            | "Upsilon"
            | "Phi"
            | "Psi"
            | "Omega"
            | "ell"
            | "hbar"
            | "infty"
            | "partial"
            | "nabla"
    )
}

fn is_named_function(cmd: &str) -> bool {
    matches!(
        cmd,
        "sin"
            | "cos"
            | "tan"
            | "cot"
            | "sec"
            | "csc"
            | "arcsin"
            | "arccos"
            | "arctan"
            | "sinh"
            | "cosh"
            | "tanh"
            | "coth"
            | "log"
            | "ln"
            | "lg"
            | "exp"
            | "lim"
            | "limsup"
            | "liminf"
            | "sup"
            | "inf"
            | "min"
            | "max"
            | "arg"
            | "argmin"
            | "argmax"
            | "det"
            | "dim"
            | "ker"
            | "hom"
            | "deg"
            | "gcd"
            | "lcm"
            | "Pr"
            | "tr"
            | "rank"
            | "diag"
            | "sgn"
            | "sign"
            | "erf"
            | "softmax"
    )
}

fn lookup_symbol(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        // Lowercase Greek
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" | "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" | "vartheta" => "θ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" | "varpi" => "π",
        "rho" | "varrho" => "ρ",
        "sigma" | "varsigma" => "σ",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" | "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        // Uppercase Greek
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        // Relations
        "le" | "leq" => "≤",
        "ge" | "geq" => "≥",
        "ne" | "neq" => "≠",
        "approx" => "≈",
        "equiv" => "≡",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "propto" => "∝",
        "ll" => "≪",
        "gg" => "≫",
        "prec" => "≺",
        "succ" => "≻",
        "preceq" => "≼",
        "succeq" => "≽",
        "perp" => "⊥",
        "parallel" => "∥",
        "mid" => "∣",
        "nmid" => "∤",
        // Binary operators
        "times" => "×",
        "cdot" | "centerdot" => "·",
        "div" => "÷",
        "pm" => "±",
        "mp" => "∓",
        "circ" => "∘",
        "bullet" => "∙",
        "oplus" => "⊕",
        "ominus" => "⊖",
        "otimes" => "⊗",
        "odot" => "⊙",
        "ast" => "∗",
        "star" => "⋆",
        "dagger" => "†",
        "ddagger" => "‡",
        "setminus" => "∖",
        "bmod" | "mod" => " mod ",
        // Set theory & logic
        "in" => "∈",
        "notin" => "∉",
        "ni" | "owns" => "∋",
        "subset" => "⊂",
        "supset" => "⊃",
        "subseteq" => "⊆",
        "supseteq" => "⊇",
        "nsubseteq" => "⊈",
        "cup" | "bigcup" => "∪",
        "cap" | "bigcap" => "∩",
        "emptyset" | "varnothing" => "∅",
        "forall" => "∀",
        "exists" => "∃",
        "nexists" => "∄",
        "neg" | "lnot" => "¬",
        "land" | "wedge" | "bigwedge" => "∧",
        "lor" | "vee" | "bigvee" => "∨",
        "vdash" => "⊢",
        "dashv" => "⊣",
        "models" => "⊨",
        "top" => "⊤",
        "bot" => "⊥",
        // Calculus & big operators
        "sum" => "∑",
        "prod" => "∏",
        "coprod" => "∐",
        "int" => "∫",
        "iint" => "∬",
        "iiint" => "∭",
        "oint" => "∮",
        "partial" => "∂",
        "nabla" => "∇",
        "infty" => "∞",
        "aleph" => "ℵ",
        "ell" => "ℓ",
        "hbar" => "ℏ",
        "Re" => "ℜ",
        "Im" => "ℑ",
        "wp" => "℘",
        "prime" => "′",
        "degree" => "°",
        // Arrows
        "to" | "rightarrow" | "longrightarrow" => "→",
        "leftarrow" | "gets" | "longleftarrow" => "←",
        "leftrightarrow" | "longleftrightarrow" => "↔",
        "Rightarrow" | "implies" | "Longrightarrow" => "⇒",
        "Leftarrow" | "impliedby" | "Longleftarrow" => "⇐",
        "Leftrightarrow" | "iff" | "Longleftrightarrow" => "⇔",
        "mapsto" | "longmapsto" => "↦",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "nearrow" => "↗",
        "searrow" => "↘",
        "hookrightarrow" => "↪",
        // Delimiters & dots
        "langle" => "⟨",
        "rangle" => "⟩",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "lvert" | "rvert" | "vert" => "|",
        "lVert" | "rVert" | "Vert" => "‖",
        "dots" | "ldots" | "dotsc" => "…",
        "cdots" | "dotsb" | "dotsm" => "⋯",
        "vdots" => "⋮",
        "ddots" => "⋱",
        // Spacing
        "quad" => "  ",
        "qquad" => "    ",
        "thinspace" | "medspace" | "thickspace" | "enspace" => " ",
        // Checkmarks / misc
        "checkmark" => "✓",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_currency_and_shell_vars_while_matching_real_inline_math() {
        // Exact heading from user's screenshot: two `$` on one line!
        let heading = "Executive Performance Profile (gemini-decision-2, v1beta, $0.10 / 1M input, $0 output)";
        for (idx, ch) in heading.char_indices() {
            if ch == '$' {
                assert_eq!(
                    scan_dollar_math(heading, idx),
                    None,
                    "currency must never parse as math: {heading}"
                );
            }
        }

        for literal in [
            "costs $5 and $10 today",
            "~$0.00016 | $0.00009/doc",
            "export $HOME and $PATH now",
            "escaped \\$x + y\\$ stays literal",
            "$ unspaced opening and closing $",
            "unclosed $x^2 + 1",
        ] {
            for (idx, ch) in literal.char_indices() {
                if ch == '$' {
                    assert_eq!(
                        scan_dollar_math(literal, idx),
                        None,
                        "expected None on {literal:?} at {idx}"
                    );
                }
            }
        }

        let m = "precision $\\alpha \\ge 0.90$ and $10^{-4}$";
        let first = m.find('$').unwrap();
        let (inner1, len1) = scan_dollar_math(m, first).expect("first math");
        assert_eq!(inner1, "\\alpha \\ge 0.90");
        assert_eq!(render_inline_math(inner1), "α ≥ 0.90");

        let second = first + len1 + m[first + len1..].find('$').unwrap();
        let (inner2, _) = scan_dollar_math(m, second).expect("second math");
        assert_eq!(render_inline_math(inner2), "10⁻⁴");
    }

    #[test]
    fn converts_calculus_linear_algebra_and_ml_formulas_cleanly() {
        assert_eq!(
            render_inline_math(
                "\\mathcal{L}(\\theta) = \\frac{1}{N} \\sum_{i=1}^{N} (f_\\theta(x_i) - y_i)^2 + \\lambda \\|\\theta\\|_2^2"
            ),
            "L(θ) = 1/N ∑ᵢ₌₁^N (f_θ(xᵢ) - yᵢ)² + λ ‖θ‖₂²"
        );
        assert_eq!(
            render_inline_math("\\int_0^\\infty e^{-x^2} dx = \\frac{\\sqrt{\\pi}}{2}"),
            "∫₀^∞ e^(-x²) dx = √π/2"
        );
        assert_eq!(
            render_inline_math("x \\in \\mathbb{R}^{d \\times k}, A^\\top B"),
            "x ∈ ℝ^(d × k), Aᵀ B"
        );
        assert_eq!(
            render_inline_math("\\frac{1}{1 + e^{-x}} = \\sigma(x)"),
            "1/(1 + e⁻ˣ) = σ(x)"
        );
    }

    #[test]
    fn renders_display_cases_matrices_and_aligned_equations() {
        let p = TuiPalette::morpheus();
        let cases = "f(x) = \\begin{cases} x^2 & \\text{if } x \\ge 0 \\\\ -x & \\text{otherwise} \\end{cases}";
        let lines = render_display_math(cases, 80, &p).expect("cases");
        let text: String = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("⎧ x²"));
        assert!(text.contains("if x ≥ 0"));
        assert!(text.contains("⎩ -x"));

        let mat = "A = \\begin{bmatrix} 1 & 20 \\\\ 300 & 4 \\end{bmatrix}";
        let lines = render_display_math(mat, 80, &p).expect("matrix");
        let text: String = lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("⎡   1  20 ⎤"));
        assert!(text.contains("⎣ 300   4 ⎦"));
    }

    #[test]
    fn multibyte_utf8_in_inline_and_display_math_never_panics() {
        let p = TuiPalette::morpheus();
        let sample = "Kılıç — $\\text{Yıldız } \\alpha \\ge 0$ and \\(x_ı + \\— + 🚀\\) with $$y_ı = \\text{中文}$$";
        // Probe every single byte index (including non-char-boundaries!) to guarantee zero panics.
        for idx in 0..=sample.len() {
            let _ = scan_dollar_math(sample, idx);
            let _ = scan_paren_math(sample, idx);
        }

        let display_cases = concat!(
            "f(x) = \\begin{cases}\n",
            "  x^2 & \\text{Kılıç — für } x \\ge 0 \\\\\n",
            "  -x & \\text{中文 / 🚀 otherwise } \\ı\n",
            "\\end{cases}"
        );
        let rendered = render_display_math(display_cases, 72, &p).expect("renders utf8 cases");
        let joined = rendered
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("Kılıç"));
        assert!(joined.contains("中文"));
        assert_eq!(render_inline_math("\\softmax(x) + \\rank(A)"), "softmax(x) + rank(A)");
    }
}
