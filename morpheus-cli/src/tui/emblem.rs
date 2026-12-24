//! 4D Pentachoron Braille emblem renderer, animation clock, and DEC 2026
//! synchronized frame writer.

use crate::tui_theme::TuiPalette;
use crossterm::cursor::Hide;
use crossterm::queue;
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::Cell as BufferCell;
use ratatui::layout::{Position, Size};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::cell::Cell;
use std::io::{self, Write};
use std::rc::Rc;
use std::time::{Duration, Instant};

// Real-time 60fps 4D Pentachoron (5-cell / hyperpyramid) renderer in Unicode Braille.
// Performs true 4D rotation (XW, YW, and XZ planes), projects 4D -> 3D -> 2D with
// perspective, adds gentle vertical bobbing, and shades edges + glowing vertex
// nodes by 4D depth (w + z) so the hyperpyramid turns inside-out hypnotically.
//
// The emblem is the only chrome that needs a true 60Hz cadence. Busy-only
// chrome (spinners, elapsed timers) stays at a cheaper 60ms grid.
pub(super) const EMBLEM_FRAME_INTERVAL: Duration = Duration::from_micros(16_667);
pub(super) const BUSY_FRAME_INTERVAL: Duration = Duration::from_millis(60);
/// Optional intro duration when `MORPHEUS_EMBLEM_ANIM=intro` is selected.
pub(super) const EMBLEM_INTRO_DURATION: Duration = Duration::from_millis(1500);

/// Animation mode for the welcome pentachoron emblem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EmblemAnimMode {
    /// Continuous 60 FPS animation while the emblem is in frame (default, or
    /// `MORPHEUS_EMBLEM_ANIM=1|true|on|continuous`). Automatically stops
    /// projecting and ticking once scrolled out of frame.
    Continuous,
    /// Animate for [`EMBLEM_INTRO_DURATION`] after launch / new tab, then settle
    /// static (`MORPHEUS_EMBLEM_ANIM=intro|brief|settle`).
    IntroThenStatic,
    /// Render static immediately (`MORPHEUS_EMBLEM_ANIM=0|off|static`).
    Static,
}

pub(super) fn parse_emblem_anim_mode(raw: Option<&str>) -> EmblemAnimMode {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("0" | "false" | "no" | "off" | "static") => EmblemAnimMode::Static,
        Some("intro" | "brief" | "settle") => EmblemAnimMode::IntroThenStatic,
        Some("1" | "true" | "yes" | "on" | "continuous" | "always") => EmblemAnimMode::Continuous,
        _ => EmblemAnimMode::Continuous,
    }
}

pub(super) fn emblem_anim_mode_from_env() -> EmblemAnimMode {
    parse_emblem_anim_mode(std::env::var("MORPHEUS_EMBLEM_ANIM").ok().as_deref())
}

pub(super) fn should_animate_emblem(
    elapsed: Duration,
    emblem_visible: bool,
    voice_active: bool,
    mode: EmblemAnimMode,
) -> bool {
    if voice_active {
        return true;
    }
    if !emblem_visible {
        return false;
    }
    match mode {
        EmblemAnimMode::Continuous => true,
        EmblemAnimMode::Static => false,
        EmblemAnimMode::IntroThenStatic => elapsed < EMBLEM_INTRO_DURATION,
    }
}

pub(super) fn emblem_pose_secs(elapsed: Duration, mode: EmblemAnimMode) -> f64 {
    match mode {
        EmblemAnimMode::Continuous => elapsed.as_secs_f64(),
        EmblemAnimMode::Static => EMBLEM_INTRO_DURATION.as_secs_f64(),
        EmblemAnimMode::IntroThenStatic => elapsed.min(EMBLEM_INTRO_DURATION).as_secs_f64(),
    }
}

/// Advance the emblem's animation clock by one frame.
///
/// The schedule normally stays on a fixed grid (`last + interval`), so ordinary
/// timer skew does not stretch the cadence. If the loop falls far enough behind
/// that it would have to emit a catch-up frame within half an interval, resync
/// to `now` instead. The projection is a pure function of wall-clock time, so
/// dropping the missed tick loses no motion — whereas replaying it produces a
/// stutter followed by a burst of near-duplicate frames.
pub(super) fn advance_anim_clock(last: Instant, interval: Duration, now: Instant) -> Instant {
    let scheduled = last + interval;
    if now.duration_since(scheduled) >= interval / 2 {
        now
    } else {
        scheduled
    }
}

/// Buffered stdout wrapper that collects each complete Ratatui frame into a
/// contiguous byte buffer, automatically brackets it inside DEC 2026
/// synchronized update (`BeginSynchronizedUpdate` .. `EndSynchronizedUpdate`),
/// and flushes the entire frame in ONE single atomic `write_all` syscall
/// instead of 10-30 fragmented `LineWriter` writes per frame.
///
/// Use [`Self::new_with_gate`] and set the shared gate to `true` before
/// `terminal.draw(...)`, then `false` + `terminal.backend_mut().flush()?`
/// immediately after. That keeps `CrosstermBackend`'s internal `execute!(Show)`
/// and `execute!(MoveTo)` flushes coalesced inside the same synchronized frame
/// (otherwise the terminal paints a visible frame with the cursor parked at the
/// last diffed cell before `MoveTo` jumps it back to the composer).
pub(super) struct SyncFrameWriter<W: Write> {
    pub(super) inner: W,
    frame_buf: Vec<u8>,
    in_frame: Rc<Cell<bool>>,
}

impl<W: Write> SyncFrameWriter<W> {
    #[cfg(test)]
    pub(super) fn new(writer: W) -> Self {
        Self::new_with_gate(writer).0
    }

    pub(super) fn new_with_gate(writer: W) -> (Self, Rc<Cell<bool>>) {
        let gate = Rc::new(Cell::new(false));
        let this = Self {
            inner: writer,
            frame_buf: Vec::with_capacity(64 * 1024),
            in_frame: Rc::clone(&gate),
        };
        (this, gate)
    }

    fn flush_buffer(&mut self) -> io::Result<()> {
        if self.frame_buf.is_empty() {
            return self.inner.flush();
        }
        queue!(&mut self.frame_buf, EndSynchronizedUpdate)?;
        let res = self.inner.write_all(&self.frame_buf);
        self.frame_buf.clear();
        res?;
        self.inner.flush()
    }
}

impl<W: Write> Write for SyncFrameWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.frame_buf.is_empty() && !buf.is_empty() {
            if self.in_frame.get() {
                queue!(&mut self.frame_buf, BeginSynchronizedUpdate, Hide)?;
            } else {
                queue!(&mut self.frame_buf, BeginSynchronizedUpdate)?;
            }
        }
        self.frame_buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.in_frame.get() {
            return Ok(());
        }
        self.flush_buffer()
    }
}

/// Ratatui [`Backend`] wrapper around `CrosstermBackend<SyncFrameWriter<W>>`
/// that guarantees zero cursor flash on both DEC 2026 and non-DEC-2026
/// terminals.
///
/// In `ratatui 0.29`, `Terminal::try_draw` invokes `draw(updates)` followed by
/// `show_cursor()` (`execute!(Show)` -> `flush()`) and then
/// `set_cursor_position(pos)` (`execute!(MoveTo)` -> `flush()`). Left
/// unwrapped, that prematurely closes the synchronized frame while the cursor
/// is still parked at the last diffed cell (e.g. a cycling status-bar glyph or
/// busy timer digit) and emits `Show` before `MoveTo`.
///
/// `AtomicCrosstermBackend` holds the frame gate open from `draw` through
/// `flush`, hides the cursor before the first diff byte, defers `Show` until
/// right after `MoveTo(pos)`, and flushes the entire sequence in one single
/// `BeginSynchronizedUpdate .. EndSynchronizedUpdate` `write_all` syscall.
pub(super) struct AtomicCrosstermBackend<W: Write> {
    inner: CrosstermBackend<SyncFrameWriter<W>>,
    gate: Rc<Cell<bool>>,
    defer_show_cursor: bool,
}

impl<W: Write> AtomicCrosstermBackend<W> {
    pub(super) fn new(writer: W) -> Self {
        let (sync_writer, gate) = SyncFrameWriter::new_with_gate(writer);
        Self {
            inner: CrosstermBackend::new(sync_writer),
            gate,
            defer_show_cursor: false,
        }
    }
}

impl<W: Write> Backend for AtomicCrosstermBackend<W> {
    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a BufferCell)>,
    {
        self.gate.set(true);
        self.inner.draw(content)
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.inner.append_lines(n)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.defer_show_cursor = false;
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        if self.gate.get() {
            self.defer_show_cursor = true;
            return Ok(());
        }
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.inner.set_cursor_position(position)?;
        if self.defer_show_cursor {
            self.defer_show_cursor = false;
            self.inner.show_cursor()?;
        }
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        self.inner.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.defer_show_cursor {
            self.defer_show_cursor = false;
            self.inner.show_cursor()?;
        }
        self.gate.set(false);
        Backend::flush(&mut self.inner)
    }
}

// Pre-normalized unit 4-sphere vertices of the regular 5-cell (pentachoron).
// Raw vertices: (±1, ±1, ±1, -1/√5) with norm √(16/5) = 4/√5, and (0, 0, 0, 4/√5).
// Dividing by 4/√5 gives exact coordinates (±√5/4, ±√5/4, ±√5/4, -1/4) and (0, 0, 0, 1).
pub(super) const PENTACHORON_S: f64 = 0.559_016_994_374_947_5; // sqrt(5) / 4
pub(super) const PENTACHORON_VERTS: [[f64; 4]; 5] = [
    [PENTACHORON_S, PENTACHORON_S, PENTACHORON_S, -0.25],
    [PENTACHORON_S, -PENTACHORON_S, -PENTACHORON_S, -0.25],
    [-PENTACHORON_S, PENTACHORON_S, -PENTACHORON_S, -0.25],
    [-PENTACHORON_S, -PENTACHORON_S, PENTACHORON_S, -0.25],
    [0.0, 0.0, 0.0, 1.0],
];

pub(super) const EMBLEM_MAX_COLS: usize = 76;
pub(super) const EMBLEM_MAX_ROWS: usize = 28;
pub(super) const EMBLEM_MAX_CELLS: usize = EMBLEM_MAX_COLS * EMBLEM_MAX_ROWS;

pub(super) fn render_3d_morpheus_emblem(
    elapsed_secs: f64,
    max_width: u16,
    max_height: u16,
    p: &TuiPalette,
) -> Vec<Line<'static>> {
    render_3d_morpheus_emblem_reactive(elapsed_secs, max_width, max_height, p, None)
}

pub(super) fn render_3d_morpheus_emblem_reactive(
    elapsed_secs: f64,
    max_width: u16,
    max_height: u16,
    p: &TuiPalette,
    voice: Option<morpheus_runtime::VoiceDeform>,
) -> Vec<Line<'static>> {
    // Never grow past the viewport: a narrow terminal must not make the
    // emblem wider than the frame it is drawn into.
    let cols = (max_width.saturating_sub(6) as usize)
        .clamp(36, EMBLEM_MAX_COLS)
        .min(max_width as usize);
    let rows = (max_height.saturating_sub(11) as usize)
        .clamp(14, EMBLEM_MAX_ROWS)
        .min(max_height as usize);
    if cols == 0 || rows == 0 {
        return Vec::new();
    }
    let w = cols * 2;
    let h = rows * 4;
    let total_cells = rows * cols;

    // 4 flat stack-allocated depth layers (zero heap allocations per frame).
    let mut layer_far = [0u8; EMBLEM_MAX_CELLS];
    let mut layer_mid = [0u8; EMBLEM_MAX_CELLS];
    let mut layer_near = [0u8; EMBLEM_MAX_CELLS];
    let mut layer_glow = [0u8; EMBLEM_MAX_CELLS];

    let (rms, low, mid, high, mic_ready) = match voice {
        Some(v) => (v.rms, v.low, v.mid, v.high, v.mic_ready),
        None => (0.0, 0.0, 0.0, 0.0, true),
    };
    let voice_active = voice.is_some();

    // Smooth continuous 4D rotation angles + gentle vertical bobbing (trig hoisted once).
    // When voice-reactive, voice bands smoothly accelerate the 4D inside-out morph.
    let (s_xw, c_xw) = (elapsed_secs * 0.62 + mid * 0.85 + rms * 0.35).sin_cos();
    let (s_yw, c_yw) = (elapsed_secs * 0.39 + rms * 0.65 - low * 0.30).sin_cos();
    let (s_xz, c_xz) = (elapsed_secs * 0.47 + low * 0.50 + high * 0.25).sin_cos();
    let bob_y = (h as f64) * 0.032 * (elapsed_secs * 1.5).sin();
    let base_fill = if voice_active { 0.38 } else { 0.40 };
    let breath = 1.0 + low * 0.17 + rms * 0.09;
    let scale = ((w.min(h) as f64) * base_fill * breath).max(18.0);
    let half_w = (w as f64) * 0.5;
    let half_h = (h as f64) * 0.5 + bob_y;
    let glow_bias = if voice_active {
        if mic_ready {
            rms * 0.50 + high * 0.16
        } else {
            -0.45
        }
    } else {
        0.0
    };

    let mut pts = [(0i32, 0i32, 0.0f64); 5];
    for (idx, &[mut x, mut y, mut z, mut ww]) in PENTACHORON_VERTS.iter().enumerate() {
        if voice_active {
            // Sleek 4D acoustic vertex warp + W-axis pulse (zero heap allocs).
            let phase = elapsed_secs * 10.0 + (idx as f64) * 1.256_637_061_435_917_2;
            let wave = phase.sin();
            let wave2 = (phase * 1.6 + 0.9).cos();
            let radial = 1.0 + wave * (rms * 0.12 + high * 0.11) + wave2 * low * 0.07;
            let shear = (rms * 0.09 + mid * 0.10) * wave2;
            let sx = if idx % 2 == 0 { 1.0 } else { -1.0 };
            let sy = if idx % 3 == 0 { 1.0 } else { -1.0 };
            x = x * radial + shear * sx;
            y = y * radial - shear * 0.65 * sy;
            z = z * radial + wave * mid * 0.11;
            ww = (ww + wave * (high * 0.26 + rms * 0.15) + wave2 * low * 0.15).clamp(-1.38, 1.38);
        }

        // 1. Rotate in XW plane (4D inside-out morph)
        let nx = x * c_xw - ww * s_xw;
        let nw = x * s_xw + ww * c_xw;
        x = nx;
        ww = nw;

        // 2. Rotate in YW plane (secondary 4D tumble)
        let ny = y * c_yw - ww * s_yw;
        let nw = y * s_yw + ww * c_yw;
        y = ny;
        ww = nw;

        // 3. Rotate in XZ plane (classic 3D turntable)
        let nx = x * c_xz - z * s_xz;
        let nz = x * s_xz + z * c_xz;
        x = nx;
        z = nz;

        // 4D -> 3D perspective projection
        let d4 = 2.6;
        let p4 = d4 / (d4 - ww);
        let x3 = x * p4;
        let y3 = y * p4;
        let z3 = z * p4;

        // 3D -> 2D perspective projection
        let d3 = 4.2;
        let p3 = d3 / (d3 - z3 * 0.55);
        let px = half_w + x3 * scale * p3;
        let py = half_h - y3 * scale * p3;

        // Combined 4D+3D depth score for lush color shading
        let depth = ww * 0.7 + z * 0.3 + glow_bias;
        pts[idx] = (px.round() as i32, py.round() as i32, depth);
    }

    const BRAILLE_BITS: [[u8; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];
    let w_i32 = w as i32;
    let h_i32 = h as i32;

    let plot_dot = |buf: &mut [u8], x: i32, y: i32| {
        if x < 0 || y < 0 || x >= w_i32 || y >= h_i32 {
            return;
        }
        let ux = x as usize;
        let uy = y as usize;
        let col = ux >> 1;
        let row = uy >> 2;
        buf[row * cols + col] |= BRAILLE_BITS[ux & 1][uy & 3];
    };

    let draw_line = |buf: &mut [u8], mut x0: i32, mut y0: i32, x1: i32, y1: i32, thick: bool| {
        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        loop {
            plot_dot(buf, x0, y0);
            if thick {
                plot_dot(buf, x0 + 1, y0);
            }
            if x0 == x1 && y0 == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x0 += sx;
            }
            if e2 <= dx {
                err += dx;
                y0 += sy;
            }
        }
    };

    let draw_edge =
        |buf: &mut [u8], x0: i32, y0: i32, x1: i32, y1: i32, thick: bool, edge_idx: usize| {
            if !voice_active || (rms < 0.03 && mid < 0.03 && high < 0.03) {
                draw_line(buf, x0, y0, x1, y1, thick);
                return;
            }
            let fx0 = x0 as f64;
            let fy0 = y0 as f64;
            let dx = (x1 - x0) as f64;
            let dy = (y1 - y0) as f64;
            let len = dx.hypot(dy);
            if len < 4.0 {
                draw_line(buf, x0, y0, x1, y1, thick);
                return;
            }
            // Unit perpendicular normal so standing waves vibrate orthogonal to each edge.
            let nx = -dy / len;
            let ny = dx / len;
            let max_amp = (len * 0.12).min(9.0);
            let amp_bow = max_amp * (rms * 0.60 + low * 0.30);
            let amp_ripple = max_amp * 0.42 * (mid * 0.50 + high * 0.55);
            let edge_phase = elapsed_secs * 12.5 + (edge_idx as f64) * 1.13;
            const STEPS: usize = 18;
            let mut prev_x = x0;
            let mut prev_y = y0;
            for step in 1..=STEPS {
                let t = (step as f64) / (STEPS as f64);
                let env = (t * std::f64::consts::PI).sin();
                let bow = (t * std::f64::consts::PI + edge_phase).sin() * amp_bow;
                let ripple = (t * std::f64::consts::PI * 2.5 - edge_phase * 1.4).sin() * amp_ripple;
                let disp = env * (bow + ripple);
                let cx = (fx0 + dx * t + nx * disp).round() as i32;
                let cy = (fy0 + dy * t + ny * disp).round() as i32;
                draw_line(buf, prev_x, prev_y, cx, cy, thick);
                prev_x = cx;
                prev_y = cy;
            }
        };

    // All 10 edges of the complete graph K_5 (the 5-cell hyperpyramid)
    let mut edge_idx = 0usize;
    for i in 0..5 {
        for j in (i + 1)..5 {
            let avg_depth = (pts[i].2 + pts[j].2) * 0.5;
            if avg_depth > 0.22 {
                draw_edge(
                    &mut layer_glow[..total_cells],
                    pts[i].0,
                    pts[i].1,
                    pts[j].0,
                    pts[j].1,
                    true,
                    edge_idx,
                );
            } else if avg_depth > -0.05 {
                draw_edge(
                    &mut layer_near[..total_cells],
                    pts[i].0,
                    pts[i].1,
                    pts[j].0,
                    pts[j].1,
                    true,
                    edge_idx,
                );
            } else if avg_depth > -0.30 {
                draw_edge(
                    &mut layer_mid[..total_cells],
                    pts[i].0,
                    pts[i].1,
                    pts[j].0,
                    pts[j].1,
                    false,
                    edge_idx,
                );
            } else {
                draw_edge(
                    &mut layer_far[..total_cells],
                    pts[i].0,
                    pts[i].1,
                    pts[j].0,
                    pts[j].1,
                    false,
                    edge_idx,
                );
            }
            edge_idx += 1;
        }
    }

    // Crisp glowing 3x3 vertex nodes so your eye tracks all 5 vertices in 4D,
    // with subtle reactive flares when speech energy peaks.
    let node_radius = 1;
    let flare = voice_active && mic_ready && rms > 0.35;
    for &(vx, vy, depth) in &pts {
        let target: &mut [u8] = if depth > 0.1 || flare {
            &mut layer_glow[..total_cells]
        } else {
            &mut layer_near[..total_cells]
        };
        for dy in -node_radius..=node_radius {
            for dx in -node_radius..=node_radius {
                plot_dot(target, vx + dx, vy + dy);
            }
        }
        if flare {
            plot_dot(target, vx + 2, vy);
            plot_dot(target, vx - 2, vy);
            plot_dot(target, vx, vy + 2);
            plot_dot(target, vx, vy - 2);
        }
    }

    let styles = [
        Style::default(),
        Style::default().fg(p.muted),
        Style::default().fg(p.accent_alt),
        Style::default().fg(p.text).add_modifier(Modifier::BOLD),
        Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
    ];

    // Run-length coalesce consecutive cells sharing the same style tier into
    // one Span, reducing ~2,128 String+Span heap allocations per frame to ~30.
    // Empty cells emit ASCII space ' ' (1 byte instead of 3-byte U+2800) while
    // keeping exact `cols` display width so centering stays pixel-identical.
    let mut lines = Vec::with_capacity(rows);
    for r_idx in 0..rows {
        let base = r_idx * cols;
        // Completely empty rows emit `Line::default()` (0 spans, 0 allocs) —
        // also avoids Ratatui 0.29 WordWrapper doubling all-space lines!
        let row_has_dots = (0..cols).any(|c| {
            let i = base + c;
            (layer_far[i] | layer_mid[i] | layer_near[i] | layer_glow[i]) != 0
        });
        if !row_has_dots {
            lines.push(Line::default());
            continue;
        }
        let mut spans: Vec<Span<'static>> = Vec::with_capacity(8);
        let mut run_tier: u8 = u8::MAX;
        let mut run_buf = String::with_capacity(cols);
        for c_idx in 0..cols {
            let i = base + c_idx;
            let f = layer_far[i];
            let m = layer_mid[i];
            let n = layer_near[i];
            let g = layer_glow[i];
            let combined = f | m | n | g;
            let (ch, tier) = if combined == 0 {
                (' ', 0u8)
            } else {
                let ch = char::from_u32(0x2800 + combined as u32).unwrap_or(' ');
                let tier = if g != 0 {
                    4
                } else if n != 0 {
                    3
                } else if m != 0 {
                    2
                } else {
                    1
                };
                (ch, tier)
            };
            if tier != run_tier {
                if !run_buf.is_empty() {
                    spans.push(Span::styled(
                        std::mem::take(&mut run_buf),
                        styles[run_tier as usize],
                    ));
                }
                run_tier = tier;
            }
            run_buf.push(ch);
        }
        if !run_buf.is_empty() {
            spans.push(Span::styled(run_buf, styles[run_tier as usize]));
        }
        lines.push(Line::from(spans));
    }
    lines
}
