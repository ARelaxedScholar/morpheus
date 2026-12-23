//! Zero-Electron native Unicode box-drawing Mermaid renderer.
//!
//! Renders `flowchart` / `graph` and `sequenceDiagram` fenced blocks directly
//! into styled Ratatui `Line`s in < 0.1 ms with zero external dependencies.
//! Unrecognized or incomplete blocks return `None` and fall back to normal
//! syntax-framed code display.

use crate::tui_theme::TuiPalette;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::collections::HashMap;

const MAX_MERMAID_INPUT_BYTES: usize = 16 * 1024;
const MAX_MERMAID_EDGES: usize = 64;
const MAX_MERMAID_NODES: usize = 64;
const MAX_MERMAID_MESSAGES: usize = 64;
const MAX_MERMAID_PARTICIPANTS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeShape {
    Rect,
    Rounded,
    Diamond,
}

#[derive(Debug, Clone)]
struct FlowEdge {
    from: String,
    to: String,
    label: Option<String>,
    dashed: bool,
}

#[derive(Debug, Clone)]
struct SeqMsg {
    from: String,
    to: String,
    label: String,
    dashed: bool,
}

pub(super) fn render_mermaid_block(
    src: &str,
    max_width: u16,
    p: &TuiPalette,
) -> Option<Vec<Line<'static>>> {
    if src.len() > MAX_MERMAID_INPUT_BYTES {
        return None;
    }
    let first = src
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("%%"))?;
    let lower = first.to_ascii_lowercase();
    if lower.starts_with("flowchart") || lower.starts_with("graph") {
        let lr = lower.contains(" lr") || lower.contains(" rl");
        render_flowchart(src, lr, max_width as usize, p)
    } else if lower.starts_with("sequencediagram") {
        render_sequence(src, max_width as usize, p)
    } else {
        None
    }
}

fn render_flowchart(
    src: &str,
    horizontal: bool,
    max_width: usize,
    p: &TuiPalette,
) -> Option<Vec<Line<'static>>> {
    let mut labels: HashMap<String, (String, NodeShape)> = HashMap::new();
    let mut edges: Vec<FlowEdge> = Vec::new();

    for raw in src.lines().skip(1) {
        let line = raw.trim().trim_end_matches(';').trim();
        if line.is_empty()
            || line.starts_with("%%")
            || line.starts_with("subgraph")
            || line == "end"
            || line.starts_with("classDef")
            || line.starts_with("class ")
            || line.starts_with("style ")
            || line.starts_with("linkStyle")
        {
            continue;
        }
        if let Some((lhs, edge_label, dashed, rhs)) = split_flow_edge(line) {
            let (from_id, from_lbl, from_shape) = parse_node_token(lhs);
            let (to_id, to_lbl, to_shape) = parse_node_token(rhs);
            if from_id.is_empty() || to_id.is_empty() {
                continue;
            }
            register_node(&mut labels, &from_id, from_lbl, from_shape);
            register_node(&mut labels, &to_id, to_lbl, to_shape);
            if labels.len() > MAX_MERMAID_NODES || edges.len() >= MAX_MERMAID_EDGES {
                return None;
            }
            edges.push(FlowEdge {
                from: from_id,
                to: to_id,
                label: edge_label,
                dashed,
            });
        } else {
            let (id, lbl, shape) = parse_node_token(line);
            if !id.is_empty() && lbl != id {
                register_node(&mut labels, &id, lbl, shape);
            }
        }
    }

    if edges.is_empty() {
        return None;
    }

    let mut out = Vec::new();
    let box_border = Style::default().fg(p.accent);
    let box_text = Style::default().fg(p.text).add_modifier(Modifier::BOLD);
    let arrow_style = Style::default().fg(p.accent_alt);
    let edge_label_style = Style::default().fg(p.text_dim);

    // Compact horizontal chain when `LR` fits comfortably, otherwise crisp vertical cards.
    let can_chain_lr =
        horizontal && edges.len() <= 5 && edges.windows(2).all(|w| w[0].to == w[1].from);

    if can_chain_lr {
        let mut chain_ids = Vec::with_capacity(edges.len() + 1);
        chain_ids.push(edges[0].from.clone());
        for e in &edges {
            chain_ids.push(e.to.clone());
        }
        let mut top = String::from("  ");
        let mut mid = String::from("  ");
        let mut bot = String::from("  ");
        for (idx, id) in chain_ids.iter().enumerate() {
            let (lbl, shape) = labels
                .get(id)
                .cloned()
                .unwrap_or_else(|| (id.clone(), NodeShape::Rect));
            let text = clamp_label(&lbl, 20);
            let w = Span::raw(text.as_str()).width() + 2;
            let (tl, tr, bl, br) = shape_corners(shape);
            top.push(tl);
            top.push_str(&"─".repeat(w));
            top.push(tr);
            mid.push('│');
            mid.push(' ');
            mid.push_str(&text);
            mid.push(' ');
            mid.push('│');
            bot.push(bl);
            bot.push_str(&"─".repeat(w));
            bot.push(br);
            if let Some(edge) = edges.get(idx) {
                let conn = format_lr_arrow(edge.label.as_deref(), edge.dashed);
                let pad = " ".repeat(Span::raw(conn.as_str()).width());
                top.push_str(&pad);
                mid.push_str(&conn);
                bot.push_str(&pad);
            }
        }
        if Span::raw(mid.as_str()).width() + 2 <= max_width.max(40) {
            out.push(Line::styled(top, box_border));
            out.push(Line::styled(mid, box_text));
            out.push(Line::styled(bot, box_border));
            return Some(out);
        }
    }

    // Vertical flow representation (clean for any graph topology including branches).
    let mut rendered_chain = false;
    let is_simple_chain = edges.windows(2).all(|w| w[0].to == w[1].from);
    if is_simple_chain {
        let mut ids = Vec::with_capacity(edges.len() + 1);
        ids.push(edges[0].from.clone());
        for e in &edges {
            ids.push(e.to.clone());
        }
        let box_cap = max_width.saturating_sub(10).clamp(16, 48);
        for (idx, id) in ids.iter().enumerate() {
            let (lbl, shape) = labels
                .get(id)
                .cloned()
                .unwrap_or_else(|| (id.clone(), NodeShape::Rect));
            push_node_box(&mut out, &lbl, shape, box_cap, box_border, box_text);
            if let Some(edge) = edges.get(idx) {
                let stem = if edge.dashed { "┆" } else { "│" };
                if let Some(elbl) = &edge.label {
                    out.push(Line::from(vec![
                        Span::styled(format!("      {stem} "), arrow_style),
                        Span::styled(elbl.clone(), edge_label_style),
                    ]));
                } else {
                    out.push(Line::styled(format!("      {stem}"), arrow_style));
                }
                out.push(Line::styled("      ▼", arrow_style));
            }
        }
        rendered_chain = true;
    }

    if !rendered_chain {
        let cap = max_width.saturating_sub(8).clamp(24, 96);
        for edge in &edges {
            let (fl, fshape) = labels
                .get(&edge.from)
                .cloned()
                .unwrap_or_else(|| (edge.from.clone(), NodeShape::Rect));
            let (tl, tshape) = labels
                .get(&edge.to)
                .cloned()
                .unwrap_or_else(|| (edge.to.clone(), NodeShape::Rect));
            let fbox = inline_node(&fl, fshape, cap / 3);
            let tbox = inline_node(&tl, tshape, cap / 3);
            let arrow = format_lr_arrow(edge.label.as_deref(), edge.dashed);
            out.push(Line::from(vec![
                Span::styled("  ", Style::default()),
                Span::styled(fbox, box_text),
                Span::styled(arrow, arrow_style),
                Span::styled(tbox, box_text),
            ]));
        }
    }

    Some(out)
}

fn render_sequence(src: &str, max_width: usize, p: &TuiPalette) -> Option<Vec<Line<'static>>> {
    let mut participants: Vec<String> = Vec::new();
    let mut aliases: HashMap<String, String> = HashMap::new();
    let mut msgs: Vec<SeqMsg> = Vec::new();

    for raw in src.lines().skip(1) {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("participant ")
            .or_else(|| line.strip_prefix("actor "))
        {
            let (id, label) = if let Some((l, r)) = rest.split_once(" as ") {
                (l.trim().to_string(), r.trim().to_string())
            } else {
                let t = rest.trim().to_string();
                (t.clone(), t)
            };
            if !id.is_empty() {
                if !participants.contains(&id) {
                    participants.push(id.clone());
                }
                aliases.insert(id, label);
            }
            continue;
        }
        if let Some((from, to, label, dashed)) = parse_seq_message(line) {
            if !participants.contains(&from) {
                participants.push(from.clone());
            }
            if !participants.contains(&to) {
                participants.push(to.clone());
            }
            if participants.len() > MAX_MERMAID_PARTICIPANTS || msgs.len() >= MAX_MERMAID_MESSAGES {
                return None;
            }
            msgs.push(SeqMsg {
                from,
                to,
                label,
                dashed,
            });
        }
    }

    if msgs.is_empty() {
        return None;
    }

    let mut out = Vec::new();
    let head_style = Style::default().fg(p.accent).add_modifier(Modifier::BOLD);
    let actor_style = Style::default().fg(p.text).add_modifier(Modifier::BOLD);
    let arrow_style = Style::default().fg(p.accent_alt);
    let msg_style = Style::default().fg(p.text_dim);

    // Header pill row listing participants.
    let mut header_spans = vec![Span::raw("  ")];
    for (idx, id) in participants.iter().enumerate() {
        if idx > 0 {
            header_spans.push(Span::styled("  ·  ", Style::default().fg(p.muted)));
        }
        let name = aliases.get(id).map(String::as_str).unwrap_or(id);
        header_spans.push(Span::styled(format!("[{name}]"), head_style));
    }
    out.push(Line::from(header_spans));
    out.push(Line::styled(
        format!(
            "  {}",
            "─".repeat(max_width.saturating_sub(6).clamp(16, 60))
        ),
        Style::default().fg(p.muted),
    ));

    for m in &msgs {
        let from_lbl = aliases.get(&m.from).map(String::as_str).unwrap_or(&m.from);
        let to_lbl = aliases.get(&m.to).map(String::as_str).unwrap_or(&m.to);
        let arrow = if m.dashed {
            " ┄┄▶ "
        } else {
            " ──▶ "
        };
        let mut spans = vec![
            Span::raw("  "),
            Span::styled(from_lbl.to_string(), actor_style),
            Span::styled(arrow, arrow_style),
            Span::styled(to_lbl.to_string(), actor_style),
        ];
        if !m.label.is_empty() {
            spans.push(Span::styled(": ", Style::default().fg(p.muted)));
            spans.push(Span::styled(m.label.clone(), msg_style));
        }
        out.push(Line::from(spans));
    }

    Some(out)
}

fn parse_seq_message(line: &str) -> Option<(String, String, String, bool)> {
    let (lhs_rhs, label) = match line.split_once(':') {
        Some((a, b)) => (a.trim(), b.trim().to_string()),
        None => (line.trim(), String::new()),
    };
    for (op, dashed) in [
        ("-->>", true),
        ("->>", false),
        ("-->", true),
        ("->", false),
        ("--x", true),
        ("-x", false),
    ] {
        if let Some((from, to)) = lhs_rhs.split_once(op) {
            let f = from.trim().to_string();
            let t = to.trim().to_string();
            if !f.is_empty() && !t.is_empty() {
                return Some((f, t, label, dashed));
            }
        }
    }
    None
}

fn split_flow_edge(line: &str) -> Option<(&str, Option<String>, bool, &str)> {
    for (op, dashed) in [
        ("-.->", true),
        ("==>", false),
        ("-->", false),
        ("---", false),
        ("->", false),
    ] {
        if let Some((lhs, rest)) = line.split_once(op) {
            let rest = rest.trim();
            if let Some(after_pipe) = rest.strip_prefix('|') {
                if let Some((lbl, rhs)) = after_pipe.split_once('|') {
                    return Some((
                        lhs.trim(),
                        Some(lbl.trim().to_string()).filter(|s| !s.is_empty()),
                        dashed,
                        rhs.trim(),
                    ));
                }
            }
            return Some((lhs.trim(), None, dashed, rest));
        }
    }
    None
}

fn parse_node_token(tok: &str) -> (String, String, NodeShape) {
    let t = tok.trim();
    for (open, close, shape) in [
        ("((", "))", NodeShape::Rounded),
        ("[", "]", NodeShape::Rect),
        ("(", ")", NodeShape::Rounded),
        ("{", "}", NodeShape::Diamond),
    ] {
        if let Some(idx) = t.find(open) {
            let id = t[..idx].trim();
            let rest = &t[idx + open.len()..];
            if let Some(end) = rest.rfind(close) {
                let raw_lbl = rest[..end].trim().trim_matches('"');
                let id_str = if id.is_empty() { raw_lbl } else { id };
                let lbl_str = if raw_lbl.is_empty() { id_str } else { raw_lbl };
                return (id_str.to_string(), lbl_str.to_string(), shape);
            }
        }
    }
    let clean = t.trim_matches('"').to_string();
    (clean.clone(), clean, NodeShape::Rect)
}

fn register_node(
    map: &mut HashMap<String, (String, NodeShape)>,
    id: &str,
    label: String,
    shape: NodeShape,
) {
    match map.get(id) {
        Some((existing, _)) if existing != id && label == id => {}
        _ => {
            map.insert(id.to_string(), (label, shape));
        }
    }
}

fn shape_corners(shape: NodeShape) -> (char, char, char, char) {
    match shape {
        NodeShape::Rect => ('┌', '┐', '└', '┘'),
        NodeShape::Rounded => ('╭', '╮', '╰', '╯'),
        NodeShape::Diamond => ('◇', '◇', '◇', '◇'),
    }
}

fn push_node_box(
    out: &mut Vec<Line<'static>>,
    label: &str,
    shape: NodeShape,
    max_inner: usize,
    border_style: Style,
    text_style: Style,
) {
    let text = clamp_label(label, max_inner);
    let w = Span::raw(text.as_str()).width() + 2;
    let (tl, tr, bl, br) = shape_corners(shape);
    out.push(Line::styled(
        format!("  {tl}{}{tr}", "─".repeat(w)),
        border_style,
    ));
    out.push(Line::from(vec![
        Span::styled("  │ ", border_style),
        Span::styled(text, text_style),
        Span::styled(" │", border_style),
    ]));
    out.push(Line::styled(
        format!("  {bl}{}{br}", "─".repeat(w)),
        border_style,
    ));
}

fn inline_node(label: &str, shape: NodeShape, max_chars: usize) -> String {
    let text = clamp_label(label, max_chars.max(10));
    match shape {
        NodeShape::Rect => format!("[{text}]"),
        NodeShape::Rounded => format!("({text})"),
        NodeShape::Diamond => format!("◇ {text} ◇"),
    }
}

fn format_lr_arrow(label: Option<&str>, dashed: bool) -> String {
    let bar = if dashed { "┄" } else { "─" };
    match label {
        Some(l) if !l.is_empty() => format!(" {bar} {l} {bar}▶ "),
        _ => format!(" {bar}{bar}▶ "),
    }
}

fn clamp_label(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let head: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{head}…")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_flowchart_lr_into_unicode_boxes() {
        let p = TuiPalette::morpheus();
        let src = "flowchart LR\n  A[Voice] --> B[Whisper]\n  B -->|snap| C(Prompt)\n";
        let lines = render_mermaid_block(src, 100, &p).expect("renders flowchart");
        let joined: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("Voice"));
        assert!(joined.contains("Whisper"));
        assert!(joined.contains("Prompt"));
        assert!(joined.contains("snap"));
        assert!(joined.contains('▶'));
    }

    #[test]
    fn renders_sequence_diagram_into_arrows() {
        let p = TuiPalette::morpheus();
        let src = "sequenceDiagram\n  participant U as User\n  U->>Morpheus: Ctrl+Space\n  Morpheus-->>U: Live text\n";
        let lines = render_mermaid_block(src, 80, &p).expect("renders sequence");
        let joined: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("[User]"));
        assert!(joined.contains("Ctrl+Space"));
        assert!(joined.contains("Live text"));
    }

    #[test]
    fn unknown_diagram_falls_back_to_none() {
        let p = TuiPalette::morpheus();
        assert!(render_mermaid_block("pie title Pets\n \"Dogs\" : 386", 80, &p).is_none());
    }

    #[test]
    fn inv_mermaid_bounded_rejects_oversized_flowchart_and_sequence() {
        let p = TuiPalette::morpheus();
        let mut big_flow = String::from("flowchart TD\n");
        for i in 0..100 {
            big_flow.push_str(&format!("  N{i} --> N{}\n", i + 1));
        }
        assert!(
            render_mermaid_block(&big_flow, 100, &p).is_none(),
            "oversized flowchart must fall back to None"
        );

        let mut big_seq = String::from("sequenceDiagram\n");
        for i in 0..100 {
            big_seq.push_str(&format!("  A->>B: msg {i}\n"));
        }
        assert!(
            render_mermaid_block(&big_seq, 100, &p).is_none(),
            "oversized sequenceDiagram must fall back to None"
        );
    }
}
