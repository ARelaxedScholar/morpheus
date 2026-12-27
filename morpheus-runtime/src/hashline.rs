//! Hash-anchored line addressing and atomic editing.
//!
//! Every line is tagged with a deterministic 2-character hash drawn from an
//! unambiguous 16-letter alphabet (`ZPMQVRWSNKTXJBYH`, no digits, 256 buckets)
//! rendered as `LINE#HH|content`. Models can reference lines by `LINE#HH`
//! anchors in `edit` calls without reproducing large verbatim blocks, and any
//! stale anchor fails atomically with relocation hints and fresh context.

use crate::error::{Result, RuntimeError};
use std::borrow::Cow;
use std::fmt;

/// Unambiguous 16-character alphabet (no digits, 2 chars = 256 buckets).
pub const HASHLINE_ALPHABET: &[u8; 16] = b"ZPMQVRWSNKTXJBYH";

/// Maximum distance (in lines) searched when suggesting a shifted-line hint.
const RELOCATION_HINT_RADIUS: usize = 15;

/// Maximum number of fresh `LINE#HH|text` lines included in `updated_preview`.
const MAX_PREVIEW_LINES: usize = 12;

/// Deterministic 2-character line hash using FNV-1a + Murmur3-32 finalizer over
/// `line.trim_end_matches('\r')`, mapping the low byte's two nibbles into
/// [`HASHLINE_ALPHABET`].
#[inline]
pub fn compute_line_hash(line: &str) -> [u8; 2] {
    let normalized = line.trim_end_matches('\r');
    let mut h: u32 = 0x811c_9dc5;
    for &b in normalized.as_bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    // Murmur3-32 fmix32 avalanche
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^= h >> 16;
    let byte = (h & 0xff) as usize;
    [HASHLINE_ALPHABET[byte >> 4], HASHLINE_ALPHABET[byte & 0x0f]]
}

/// Return the 2-character line hash as a `String`.
pub fn line_hash_str(line: &str) -> String {
    let h = compute_line_hash(line);
    let mut out = String::with_capacity(2);
    out.push(h[0] as char);
    out.push(h[1] as char);
    out
}

#[inline]
fn is_alphabet_byte(b: u8) -> bool {
    HASHLINE_ALPHABET.contains(&b)
}

#[inline]
fn format_hash(hash: [u8; 2]) -> [char; 2] {
    [hash[0] as char, hash[1] as char]
}

/// Render `text` (sliced to 1-based inclusive `start_line..=end_line`) as
/// `LINE#HH|content` with no extra space after `|` so indentation stays exact.
/// Strips trailing `\r` from displayed lines and handles empty input cleanly.
pub fn format_hashlines(text: &str, start_line: usize, end_line: Option<usize>) -> String {
    if text.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = text.lines().collect();
    let from = start_line.max(1).saturating_sub(1).min(lines.len());
    let to = end_line.unwrap_or(lines.len()).max(from).min(lines.len());
    if from >= to {
        return String::new();
    }
    let mut out = String::new();
    for (offset, raw_line) in lines[from..to].iter().enumerate() {
        if offset > 0 {
            out.push('\n');
        }
        let line_no = from + offset + 1;
        let clean = raw_line.trim_end_matches('\r');
        let [h0, h1] = format_hash(compute_line_hash(clean));
        use fmt::Write as _;
        let _ = write!(out, "{line_no}#{h0}{h1}|{clean}");
    }
    out
}

/// A parsed `LINE#HH` line anchor (1-based line number + 2-character hash).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LineAnchor {
    pub line: usize,
    pub hash: [u8; 2],
}

impl fmt::Display for LineAnchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}#{}{}",
            self.line, self.hash[0] as char, self.hash[1] as char
        )
    }
}

/// Parse a `LINE#HH` anchor (trimming whitespace and gracefully stripping a
/// trailing `|...` suffix if a model copied the full rendered prefix).
/// Rejects line 0 or characters outside [`HASHLINE_ALPHABET`].
pub fn parse_anchor(raw: &str) -> Result<LineAnchor> {
    let trimmed = raw.trim();
    let prefix = trimmed
        .split_once('|')
        .map(|(head, _)| head.trim())
        .unwrap_or(trimmed);
    let Some((line_part, hash_part)) = prefix.split_once('#') else {
        return Err(RuntimeError::Tool(format!(
            "invalid hashline anchor {raw:?}: expected LINE#HASH (e.g. \"12#VK\")"
        )));
    };
    let line_str = line_part.trim();
    if line_str.is_empty() || !line_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(RuntimeError::Tool(format!(
            "invalid line number in hashline anchor {raw:?}: expected positive integer before '#'"
        )));
    }
    let line: usize = line_str.parse().map_err(|_| {
        RuntimeError::Tool(format!(
            "invalid line number in hashline anchor {raw:?}: expected positive integer before '#'"
        ))
    })?;
    if line == 0 {
        return Err(RuntimeError::Tool(format!(
            "invalid hashline anchor {raw:?}: line numbers are 1-based (got 0)"
        )));
    }
    let hash_bytes = hash_part.trim().as_bytes();
    if hash_bytes.len() != 2 || !is_alphabet_byte(hash_bytes[0]) || !is_alphabet_byte(hash_bytes[1])
    {
        return Err(RuntimeError::Tool(format!(
            "invalid hash in hashline anchor {raw:?}: expected 2 characters from ZPMQVRWSNKTXJBYH"
        )));
    }
    Ok(LineAnchor {
        line,
        hash: [hash_bytes[0], hash_bytes[1]],
    })
}

/// If `line` starts with `^\s*\d+#[ZPMQVRWSNKTXJBYH]{2}\|`, return the slice
/// immediately following `|`.
fn strip_single_hashline_prefix(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    let digit_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == digit_start {
        return None;
    }
    if i + 4 > bytes.len() {
        return None;
    }
    if bytes[i] != b'#'
        || !is_alphabet_byte(bytes[i + 1])
        || !is_alphabet_byte(bytes[i + 2])
        || bytes[i + 3] != b'|'
    {
        return None;
    }
    Some(&line[i + 4..])
}

/// If every non-empty line in `content` starts with
/// `^\s*\d+#[ZPMQVRWSNKTXJBYH]{2}\|`, strip that echoed anchor prefix from
/// each line; otherwise return `content` untouched.
pub fn strip_echoed_hashline_prefixes(content: &str) -> Cow<'_, str> {
    let mut saw_non_empty = false;
    for segment in content.split('\n') {
        let without_cr = segment.strip_suffix('\r').unwrap_or(segment);
        if without_cr.is_empty() {
            continue;
        }
        saw_non_empty = true;
        if strip_single_hashline_prefix(without_cr).is_none() {
            return Cow::Borrowed(content);
        }
    }
    if !saw_non_empty {
        return Cow::Borrowed(content);
    }
    let mut out = String::with_capacity(content.len());
    for (idx, segment) in content.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if let Some(without_cr) = segment.strip_suffix('\r') {
            if let Some(stripped) = strip_single_hashline_prefix(without_cr) {
                out.push_str(stripped);
            } else {
                out.push_str(without_cr);
            }
            out.push('\r');
        } else if let Some(stripped) = strip_single_hashline_prefix(segment) {
            out.push_str(stripped);
        } else {
            out.push_str(segment);
        }
    }
    Cow::Owned(out)
}

/// One hash-anchored edit operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HashlineOp {
    Replace {
        start: LineAnchor,
        end: Option<LineAnchor>,
        content: String,
    },
    InsertAfter {
        anchor: LineAnchor,
        content: String,
    },
    InsertBefore {
        anchor: LineAnchor,
        content: String,
    },
    Delete {
        start: LineAnchor,
        end: Option<LineAnchor>,
    },
}

/// Result of [`apply_hashline_edits`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashlineEditResult {
    pub updated_text: String,
    pub applied_ops: usize,
    pub updated_preview: String,
}

#[derive(Debug, Clone, Copy)]
enum OpKind {
    /// Inclusive 1-based line range `[start, end]`.
    Range { start: usize, end: usize },
    /// 0-based insertion boundary `slot` anchored to 1-based `anchor_line`.
    Insert { slot: usize, anchor_line: usize },
}

struct PreparedOp {
    op_index: usize,
    kind: OpKind,
    /// 0-based splice range `(start_idx, end_idx)` into `lines`.
    start_idx: usize,
    end_idx: usize,
    new_lines: Vec<String>,
}

fn prepare_replacement_lines(content: &str) -> Vec<String> {
    if content.is_empty() {
        return vec![String::new()];
    }
    // Strip at most ONE trailing newline before checking/stripping echoed
    // `LINE#HH|` prefixes so echoed blank lines such as `"1#HH|foo\n2#JJ|"` or
    // `"1#HH|\n2#HH|"` preserve their empty lines cleanly.
    let trimmed = content
        .strip_suffix("\r\n")
        .or_else(|| content.strip_suffix('\n'))
        .unwrap_or(content);
    let raw_lines: Vec<&str> = trimmed
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut saw_non_empty = false;
    let mut all_prefixed = true;
    for &line in &raw_lines {
        if line.is_empty() {
            continue;
        }
        saw_non_empty = true;
        if strip_single_hashline_prefix(line).is_none() {
            all_prefixed = false;
            break;
        }
    }
    if saw_non_empty && all_prefixed {
        raw_lines
            .into_iter()
            .map(|line| {
                strip_single_hashline_prefix(line)
                    .unwrap_or(line)
                    .to_string()
            })
            .collect()
    } else {
        raw_lines.into_iter().map(str::to_string).collect()
    }
}

fn find_relocation_hint(
    hashes: &[[u8; 2]],
    expected_line: usize,
    expected_hash: [u8; 2],
) -> Option<usize> {
    if hashes.is_empty() {
        return None;
    }
    let total = hashes.len();
    for delta in 1..=RELOCATION_HINT_RADIUS {
        if expected_line > delta {
            let cand = expected_line - delta;
            if cand <= total && hashes[cand - 1] == expected_hash {
                return Some(cand);
            }
        }
        let cand = expected_line.saturating_add(delta);
        if cand >= 1 && cand <= total && hashes[cand - 1] == expected_hash {
            return Some(cand);
        }
    }
    None
}

fn merge_intervals(mut intervals: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    if intervals.is_empty() {
        return intervals;
    }
    intervals.sort_by_key(|&(lo, hi)| (lo, hi));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(intervals.len());
    for (lo, hi) in intervals {
        if let Some(last) = merged.last_mut() {
            if lo <= last.1.saturating_add(1) {
                last.1 = last.1.max(hi);
                continue;
            }
        }
        merged.push((lo, hi));
    }
    merged
}

fn format_lines_preview(
    lines: &[String],
    intervals: &[(usize, usize)],
    max_lines: usize,
) -> String {
    if lines.is_empty() || intervals.is_empty() || max_lines == 0 {
        return String::new();
    }
    let merged = merge_intervals(intervals.to_vec());
    let mut out = String::new();
    let mut emitted = 0usize;
    let mut first_hunk = true;
    for (lo, hi) in merged {
        if emitted >= max_lines {
            break;
        }
        let lo = lo.max(1).min(lines.len());
        let hi = hi.max(lo).min(lines.len());
        if !first_hunk {
            if emitted.saturating_add(1) >= max_lines {
                break;
            }
            out.push_str("\n--");
            emitted += 1;
        }
        first_hunk = false;
        for line_no in lo..=hi {
            if emitted >= max_lines {
                break;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            let text = &lines[line_no - 1];
            let [h0, h1] = format_hash(compute_line_hash(text));
            use fmt::Write as _;
            let _ = write!(out, "{line_no}#{h0}{h1}|{text}");
            emitted += 1;
        }
    }
    out
}

/// Atomically validate and apply one or more hash-anchored edits to `original`.
pub fn apply_hashline_edits(original: &str, ops: &[HashlineOp]) -> Result<HashlineEditResult> {
    if ops.is_empty() {
        return Err(RuntimeError::Tool(
            "at least one hashline edit operation is required".into(),
        ));
    }

    let trailing_newline = original.ends_with('\n');
    let mut lines_with_eol: Vec<(String, String)> = if original.is_empty() {
        Vec::new()
    } else {
        original
            .split_inclusive('\n')
            .map(|raw| {
                if let Some(body) = raw.strip_suffix("\r\n") {
                    (body.to_string(), "\r\n".to_string())
                } else if let Some(body) = raw.strip_suffix('\n') {
                    (body.to_string(), "\n".to_string())
                } else {
                    (raw.trim_end_matches('\r').to_string(), String::new())
                }
            })
            .collect()
    };
    let crlf_count = lines_with_eol
        .iter()
        .filter(|(_, eol)| eol == "\r\n")
        .count();
    let lf_count = lines_with_eol.iter().filter(|(_, eol)| eol == "\n").count();
    let default_eol = if crlf_count > lf_count { "\r\n" } else { "\n" };
    let hashes: Vec<[u8; 2]> = lines_with_eol
        .iter()
        .map(|(l, _)| compute_line_hash(l))
        .collect();

    // Pass 1: validate range ordering and EVERY anchor before mutating anything.
    let mut mismatches: Vec<(LineAnchor, Option<[u8; 2]>)> = Vec::new();
    for (idx, op) in ops.iter().enumerate() {
        match op {
            HashlineOp::Replace { start, end, .. } | HashlineOp::Delete { start, end } => {
                if let Some(end_anchor) = end {
                    if end_anchor.line < start.line {
                        return Err(RuntimeError::Tool(format!(
                            "edit #{}: end_anchor ({end_anchor}) precedes start anchor ({start})",
                            idx + 1
                        )));
                    }
                }
                check_anchor(*start, &hashes, &mut mismatches);
                if let Some(end_anchor) = end {
                    check_anchor(*end_anchor, &hashes, &mut mismatches);
                }
            }
            HashlineOp::InsertAfter { anchor, .. } | HashlineOp::InsertBefore { anchor, .. } => {
                check_anchor(*anchor, &hashes, &mut mismatches);
            }
        }
    }

    if !mismatches.is_empty() {
        let mut msg = format!(
            "hashline anchor mismatch ({} mismatch(es); file not modified):",
            mismatches.len()
        );
        let mut context_intervals = Vec::with_capacity(mismatches.len());
        for (expected, actual) in &mismatches {
            use fmt::Write as _;
            let [eh0, eh1] = format_hash(expected.hash);
            match actual {
                Some(actual_hash) => {
                    let [ah0, ah1] = format_hash(*actual_hash);
                    let _ = write!(
                        msg,
                        "\n  - expected {expected}, actual {}#{ah0}{ah1}",
                        expected.line
                    );
                }
                None => {
                    let _ = write!(
                        msg,
                        "\n  - expected {expected}, actual out of range (file has {} lines)",
                        lines_with_eol.len()
                    );
                }
            }
            if let Some(relocated) = find_relocation_hint(&hashes, expected.line, expected.hash) {
                let _ = write!(
                    msg,
                    " (hint: hash {eh0}{eh1} currently appears at line {relocated}#{eh0}{eh1})"
                );
            }
            if !lines_with_eol.is_empty() {
                let center = expected.line.clamp(1, lines_with_eol.len());
                let lo = center.saturating_sub(2).max(1);
                let hi = center.saturating_add(2).min(lines_with_eol.len());
                context_intervals.push((lo, hi));
            }
        }
        if !context_intervals.is_empty() {
            let plain_lines: Vec<String> = lines_with_eol.iter().map(|(l, _)| l.clone()).collect();
            let fresh = format_lines_preview(&plain_lines, &context_intervals, usize::MAX);
            if !fresh.is_empty() {
                msg.push_str("\nFresh context:\n");
                msg.push_str(&fresh);
            }
        }
        return Err(RuntimeError::Tool(msg));
    }

    // Pass 2: prepare splice descriptors and detect overlaps / boundary conflicts.
    let mut prepared: Vec<PreparedOp> = Vec::with_capacity(ops.len());
    for (idx, op) in ops.iter().enumerate() {
        match op {
            HashlineOp::Replace {
                start,
                end,
                content,
            } => {
                let end_line = end.map(|e| e.line).unwrap_or(start.line);
                prepared.push(PreparedOp {
                    op_index: idx + 1,
                    kind: OpKind::Range {
                        start: start.line,
                        end: end_line,
                    },
                    start_idx: start.line - 1,
                    end_idx: end_line,
                    new_lines: prepare_replacement_lines(content),
                });
            }
            HashlineOp::Delete { start, end } => {
                let end_line = end.map(|e| e.line).unwrap_or(start.line);
                prepared.push(PreparedOp {
                    op_index: idx + 1,
                    kind: OpKind::Range {
                        start: start.line,
                        end: end_line,
                    },
                    start_idx: start.line - 1,
                    end_idx: end_line,
                    new_lines: Vec::new(),
                });
            }
            HashlineOp::InsertBefore { anchor, content } => {
                let slot = anchor.line - 1;
                prepared.push(PreparedOp {
                    op_index: idx + 1,
                    kind: OpKind::Insert {
                        slot,
                        anchor_line: anchor.line,
                    },
                    start_idx: slot,
                    end_idx: slot,
                    new_lines: prepare_replacement_lines(content),
                });
            }
            HashlineOp::InsertAfter { anchor, content } => {
                let slot = anchor.line;
                prepared.push(PreparedOp {
                    op_index: idx + 1,
                    kind: OpKind::Insert {
                        slot,
                        anchor_line: anchor.line,
                    },
                    start_idx: slot,
                    end_idx: slot,
                    new_lines: prepare_replacement_lines(content),
                });
            }
        }
    }

    for i in 0..prepared.len() {
        for j in (i + 1)..prepared.len() {
            let a = &prepared[i];
            let b = &prepared[j];
            let conflict = match (a.kind, b.kind) {
                (OpKind::Range { start: s1, end: e1 }, OpKind::Range { start: s2, end: e2 }) => {
                    s1 <= e2 && s2 <= e1
                }
                (OpKind::Insert { slot: slot1, .. }, OpKind::Insert { slot: slot2, .. }) => {
                    slot1 == slot2
                }
                (OpKind::Range { start, end }, OpKind::Insert { anchor_line, .. })
                | (OpKind::Insert { anchor_line, .. }, OpKind::Range { start, end }) => {
                    anchor_line >= start && anchor_line <= end
                }
            };
            if conflict {
                return Err(RuntimeError::Tool(format!(
                    "hashline edits #{} and #{} overlap or target the same line/boundary; file not modified",
                    a.op_index, b.op_index
                )));
            }
        }
    }

    // Compute final edited regions in ascending order before mutating `lines`.
    prepared.sort_by_key(|op| (op.start_idx, op.end_idx));
    let mut delta: isize = 0;
    let mut preview_regions: Vec<(usize, usize)> = Vec::with_capacity(prepared.len());
    for op in &prepared {
        let new_start_0 = (op.start_idx as isize + delta).max(0) as usize;
        let new_len = op.new_lines.len();
        let old_len = op.end_idx - op.start_idx;
        let new_end_0 = new_start_0 + new_len;
        delta += new_len as isize - old_len as isize;
        let lo = (new_start_0 + 1).saturating_sub(1).max(1);
        let hi = new_end_0.max(new_start_0 + 1).saturating_add(1);
        preview_regions.push((lo, hi));
    }

    // Pass 3: apply disjoint splices bottom-to-top without index drift,
    // preserving each untouched line's original EOL.
    let applied_ops = prepared.len();
    for op in prepared.into_iter().rev() {
        let ref_eol = match op.kind {
            OpKind::Range { .. } => lines_with_eol
                .get(op.start_idx)
                .map(|(_, eol)| eol.as_str())
                .filter(|eol| !eol.is_empty())
                .unwrap_or(default_eol)
                .to_string(),
            OpKind::Insert { anchor_line, .. } => lines_with_eol
                .get(anchor_line.saturating_sub(1))
                .map(|(_, eol)| eol.as_str())
                .filter(|eol| !eol.is_empty())
                .unwrap_or(default_eol)
                .to_string(),
        };
        let new_entries: Vec<(String, String)> = op
            .new_lines
            .into_iter()
            .map(|text| (text, ref_eol.clone()))
            .collect();
        lines_with_eol.splice(op.start_idx..op.end_idx, new_entries);
    }

    // Maintain EOF trailing-newline invariant without disturbing untouched interior EOLs.
    let total_lines = lines_with_eol.len();
    for (idx, (_, eol)) in lines_with_eol.iter_mut().enumerate() {
        if idx + 1 < total_lines || trailing_newline {
            if eol.is_empty() {
                *eol = default_eol.to_string();
            }
        } else {
            eol.clear();
        }
    }

    let plain_lines: Vec<String> = lines_with_eol.iter().map(|(l, _)| l.clone()).collect();
    let updated_preview = format_lines_preview(&plain_lines, &preview_regions, MAX_PREVIEW_LINES);
    let updated_text = if lines_with_eol.is_empty() {
        String::new()
    } else {
        let total_cap: usize = lines_with_eol.iter().map(|(l, e)| l.len() + e.len()).sum();
        let mut out = String::with_capacity(total_cap);
        for (line, eol) in &lines_with_eol {
            out.push_str(line);
            out.push_str(eol);
        }
        out
    };

    Ok(HashlineEditResult {
        updated_text,
        applied_ops,
        updated_preview,
    })
}

fn check_anchor(
    anchor: LineAnchor,
    hashes: &[[u8; 2]],
    mismatches: &mut Vec<(LineAnchor, Option<[u8; 2]>)>,
) {
    if anchor.line == 0 || anchor.line > hashes.len() {
        mismatches.push((anchor, None));
    } else if hashes[anchor.line - 1] != anchor.hash {
        mismatches.push((anchor, Some(hashes[anchor.line - 1])));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_is_deterministic_uses_alphabet_and_ignores_trailing_cr() {
        let h1 = compute_line_hash("fn main() {");
        let h2 = compute_line_hash("fn main() {\r");
        assert_eq!(h1, h2);
        assert!(HASHLINE_ALPHABET.contains(&h1[0]));
        assert!(HASHLINE_ALPHABET.contains(&h1[1]));
        assert_eq!(line_hash_str("fn main() {").len(), 2);
        for b in line_hash_str("hello world").bytes() {
            assert!(!b.is_ascii_digit());
            assert!(HASHLINE_ALPHABET.contains(&b));
        }
    }

    #[test]
    fn format_hashlines_preserves_indentation_strips_cr_and_handles_empty() {
        assert_eq!(format_hashlines("", 1, None), "");
        let text = "  alpha\r\n\tbeta\r\ngamma\r\n";
        let rendered = format_hashlines(text, 1, None);
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with(&format!("1#{}|  alpha", line_hash_str("  alpha"))));
        assert!(lines[1].starts_with(&format!("2#{}|\tbeta", line_hash_str("\tbeta"))));
        assert!(lines[2].starts_with(&format!("3#{}|gamma", line_hash_str("gamma"))));
        assert!(!rendered.contains('\r'));

        let slice = format_hashlines(text, 2, Some(2));
        assert_eq!(slice, format!("2#{}|\tbeta", line_hash_str("\tbeta")));
    }

    #[test]
    fn parse_anchor_accepts_plain_and_full_prefix_and_rejects_bad_inputs() {
        let h = line_hash_str("hello");
        let raw = format!("  12#{h}  ");
        let a = parse_anchor(&raw).unwrap();
        assert_eq!(a.line, 12);
        assert_eq!(a.hash, compute_line_hash("hello"));

        let with_pipe = format!("12#{h}|  hello world");
        let b = parse_anchor(&with_pipe).unwrap();
        assert_eq!(a, b);

        assert!(parse_anchor("0#ZZ").is_err());
        assert!(parse_anchor("12#12").is_err());
        assert!(parse_anchor("12#Z").is_err());
        assert!(parse_anchor("12#ZZZ").is_err());
        assert!(parse_anchor("12ZZ").is_err());
    }

    #[test]
    fn strip_echoed_hashline_prefixes_strips_only_when_every_non_empty_line_matches() {
        let echoed = "1#ZZ|  let a = 1;\n\n  2#PM|  let b = 2;\n";
        let stripped = strip_echoed_hashline_prefixes(echoed);
        assert_eq!(stripped.as_ref(), "  let a = 1;\n\n  let b = 2;\n");

        let mixed = "1#ZZ|let a = 1;\nlet b = 2;\n";
        let untouched = strip_echoed_hashline_prefixes(mixed);
        assert!(matches!(untouched, Cow::Borrowed(_)));
        assert_eq!(untouched.as_ref(), mixed);

        let crlf_echoed = "1#ZZ|foo\r\n2#PM|bar\r\n";
        assert_eq!(
            strip_echoed_hashline_prefixes(crlf_echoed).as_ref(),
            "foo\r\nbar\r\n"
        );
    }

    #[test]
    fn apply_hashline_edits_single_and_batch_ops_preserve_crlf_and_eof() {
        let orig = "line1\r\nline2\r\nline3\r\nline4\r\n";
        let a1 = LineAnchor {
            line: 1,
            hash: compute_line_hash("line1"),
        };
        let a2 = LineAnchor {
            line: 2,
            hash: compute_line_hash("line2"),
        };
        let a4 = LineAnchor {
            line: 4,
            hash: compute_line_hash("line4"),
        };
        let res = apply_hashline_edits(
            orig,
            &[
                HashlineOp::InsertBefore {
                    anchor: a1,
                    content: "header".into(),
                },
                HashlineOp::Replace {
                    start: a2,
                    end: None,
                    content: format!("2#{}|LINE_TWO", line_hash_str("line2")),
                },
                HashlineOp::InsertAfter {
                    anchor: a4,
                    content: "footer".into(),
                },
            ],
        )
        .unwrap();
        assert_eq!(res.applied_ops, 3);
        assert_eq!(
            res.updated_text,
            "header\r\nline1\r\nLINE_TWO\r\nline3\r\nline4\r\nfooter\r\n"
        );
        assert!(res.updated_preview.lines().count() <= MAX_PREVIEW_LINES);
        assert!(res.updated_preview.contains("LINE_TWO"));

        // Preserve absence of trailing newline and LF endings.
        let no_eof = "a\nb\nc";
        let del = apply_hashline_edits(
            no_eof,
            &[HashlineOp::Delete {
                start: LineAnchor {
                    line: 2,
                    hash: compute_line_hash("b"),
                },
                end: None,
            }],
        )
        .unwrap();
        assert_eq!(del.updated_text, "a\nc");
    }

    #[test]
    fn stale_hash_reports_all_mismatches_relocation_hint_and_fresh_context() {
        let orig = "alpha\nbeta\ngamma\ndelta\nepsilon\n";
        let target_hash = compute_line_hash("delta");
        // Claim delta is on line 2 (it actually shifted to line 4).
        let stale = LineAnchor {
            line: 2,
            hash: target_hash,
        };
        let err = apply_hashline_edits(
            orig,
            &[HashlineOp::Replace {
                start: stale,
                end: None,
                content: "DELTA".into(),
            }],
        )
        .unwrap_err()
        .to_string();
        let expected_h = line_hash_str("delta");
        let actual_h = line_hash_str("beta");
        assert!(err.contains(&format!("expected 2#{expected_h}, actual 2#{actual_h}")));
        assert!(err.contains(&format!(
            "hint: hash {expected_h} currently appears at line 4#{expected_h}"
        )));
        assert!(err.contains("Fresh context:"));
        assert!(err.contains(&format!("4#{expected_h}|delta")));
    }

    #[test]
    fn rejects_overlapping_ranges_and_conflicting_boundaries_atomically() {
        let orig = "a\nb\nc\nd\n";
        let a1 = LineAnchor {
            line: 1,
            hash: compute_line_hash("a"),
        };
        let a2 = LineAnchor {
            line: 2,
            hash: compute_line_hash("b"),
        };
        let a3 = LineAnchor {
            line: 3,
            hash: compute_line_hash("c"),
        };

        // Overlapping replace/delete ranges
        assert!(apply_hashline_edits(
            orig,
            &[
                HashlineOp::Replace {
                    start: a1,
                    end: Some(a2),
                    content: "x".into(),
                },
                HashlineOp::Delete {
                    start: a2,
                    end: Some(a3),
                },
            ],
        )
        .is_err());

        // Same boundary: InsertAfter(1) and InsertBefore(2) both target slot 1
        assert!(apply_hashline_edits(
            orig,
            &[
                HashlineOp::InsertAfter {
                    anchor: a1,
                    content: "x".into(),
                },
                HashlineOp::InsertBefore {
                    anchor: a2,
                    content: "y".into(),
                },
            ],
        )
        .is_err());

        // Insert anchored on a line being deleted
        assert!(apply_hashline_edits(
            orig,
            &[
                HashlineOp::Delete {
                    start: a2,
                    end: None,
                },
                HashlineOp::InsertAfter {
                    anchor: a2,
                    content: "y".into(),
                },
            ],
        )
        .is_err());
    }

    #[test]
    fn empty_replacement_and_echoed_empty_line_preserve_blank_line_not_delete() {
        let orig = "alpha\nbeta\ngamma\n";
        let a2 = LineAnchor {
            line: 2,
            hash: compute_line_hash("beta"),
        };
        let res_empty = apply_hashline_edits(
            orig,
            &[HashlineOp::Replace {
                start: a2,
                end: None,
                content: String::new(),
            }],
        )
        .unwrap();
        assert_eq!(res_empty.updated_text, "alpha\n\ngamma\n");

        let echoed_blank = format!("2#{}|", line_hash_str("beta"));
        let res_echoed = apply_hashline_edits(
            orig,
            &[HashlineOp::Replace {
                start: a2,
                end: None,
                content: echoed_blank,
            }],
        )
        .unwrap();
        assert_eq!(res_echoed.updated_text, "alpha\n\ngamma\n");

        let res_insert = apply_hashline_edits(
            orig,
            &[HashlineOp::InsertAfter {
                anchor: a2,
                content: String::new(),
            }],
        )
        .unwrap();
        assert_eq!(res_insert.updated_text, "alpha\nbeta\n\ngamma\n");
    }

    #[test]
    fn format_lines_preview_counts_hunk_separators_toward_max_lines() {
        let lines: Vec<String> = (1..=40).map(|i| format!("line-{i}")).collect();
        // Many disjoint hunks that would exceed MAX_PREVIEW_LINES if `--` were uncounted.
        let intervals = vec![(1, 3), (8, 10), (15, 17), (22, 24), (29, 31), (36, 38)];
        let preview = format_lines_preview(&lines, &intervals, MAX_PREVIEW_LINES);
        let preview_lines: Vec<&str> = preview.lines().collect();
        assert!(
            preview_lines.len() <= MAX_PREVIEW_LINES,
            "preview exceeded MAX_PREVIEW_LINES ({}): got {} lines:\n{preview}",
            MAX_PREVIEW_LINES,
            preview_lines.len()
        );
        assert_ne!(
            preview_lines.last().copied(),
            Some("--"),
            "preview must never end with a trailing `--` separator:\n{preview}"
        );
    }

    #[test]
    fn echoed_hashline_blank_lines_are_preserved_without_collapsing() {
        let orig = "a\nb\nc\n";
        let a2 = LineAnchor {
            line: 2,
            hash: compute_line_hash("b"),
        };
        let h_foo = line_hash_str("foo");
        let h_empty = line_hash_str("");

        // "1#HH|foo\n2#JJ|" -> ["foo", ""]
        let res1 = apply_hashline_edits(
            orig,
            &[HashlineOp::Replace {
                start: a2,
                end: None,
                content: format!("1#{h_foo}|foo\n2#{h_empty}|"),
            }],
        )
        .unwrap();
        assert_eq!(res1.updated_text, "a\nfoo\n\nc\n");

        // "1#HH|\n2#HH|" -> ["", ""] (2 blank lines, not collapsed to 1)
        let res2 = apply_hashline_edits(
            orig,
            &[HashlineOp::Replace {
                start: a2,
                end: None,
                content: format!("1#{h_empty}|\n2#{h_empty}|"),
            }],
        )
        .unwrap();
        assert_eq!(res2.updated_text, "a\n\n\nc\n");

        // Trailing newline variant: "1#HH|foo\n2#JJ|\n" -> ["foo", ""]
        let res3 = apply_hashline_edits(
            orig,
            &[HashlineOp::Replace {
                start: a2,
                end: None,
                content: format!("1#{h_foo}|foo\n2#{h_empty}|\n"),
            }],
        )
        .unwrap();
        assert_eq!(res3.updated_text, "a\nfoo\n\nc\n");
    }

    #[test]
    fn mixed_eol_file_preserves_untouched_lf_and_crlf_and_parse_anchor_rejects_plus_sign() {
        assert!(parse_anchor("+1#ZZ").is_err());

        let mixed = "first\r\nsecond\nthird\r\nfourth\n";
        let a2 = LineAnchor {
            line: 2,
            hash: compute_line_hash("second"),
        };
        let res = apply_hashline_edits(
            mixed,
            &[HashlineOp::Replace {
                start: a2,
                end: None,
                content: "SECOND".into(),
            }],
        )
        .unwrap();
        assert_eq!(res.updated_text, "first\r\nSECOND\nthird\r\nfourth\n");
    }
}
