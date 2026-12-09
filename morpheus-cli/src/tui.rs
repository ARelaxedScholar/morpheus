//! Morpheus Ratatui control pane.
//!
//! Inspired by OpenCode and Oh-My-Pi: calm surface tinting, crisp 1-cell left
//! accent bars (`▎`), compact single-line tool pills, markdown rendering, a
//! toggleable X-ray inspector drawer (`Ctrl+I`), live slash-command hints, and
//! seamless TOML theming (`/theme <name>`).

use crate::commands::{self, CliError};
use crate::theme::{self, RunStats};
use crate::tui_theme::{available_themes, TuiPalette};
use crate::App;
use crossterm::cursor;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseButton,
    MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{execute, queue};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement, BeginSynchronizedUpdate,
    EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
};
use morpheus_core::{
    AdapterTier, BudgetMeterMode, EdgMode, FreehandMode, Grant, MarkState, ModelTier, PolicyAxes,
    ReceiptsMode, RefusalReason,
};
use morpheus_runtime::builtin_loop::{
    preview_builtin_turn, run_builtin_loop, BuiltinEvent, BuiltinLoopRequest, EventSink,
};
use morpheus_runtime::models::{
    default_model_for_harness, default_model_with, discover_models_with,
};
use morpheus_runtime::profiles::{workspace_mask, RoleProfile};
use morpheus_runtime::providers::{provider_for, ProviderConfig};
use morpheus_runtime::sessions::{
    append_morpheus_transcript_turn_rich, discover_resumable_sessions_streaming_with_cache,
    extract_conversation_replay, resume_foreign_session, PreviewRole, ReplayToolCall,
    ResumableSession, SessionSource, HANDOFF_MAX_USER_MESSAGES,
};
use morpheus_runtime::{
    acp_command_for, acp_permission_args_for, adapter_for, all_harness_specs,
    detect_image_media_type, encode_base64, image_extension_for_mime, is_acp_harness,
    reload_custom_harnesses, run_acp_logout, save_user_harness_manifest, AcpCancelHandle, AcpEvent,
    AcpPermissionAnswer, AcpPermissionRequest, AcpSession, DispatchConfig, DispatchTarget,
    HandoffMessage, HarnessManifest, HarnessPermissionsManifest, ImagePart, McpConfigFile,
    McpManager, McpRegistry, McpServer, McpTransport, MorpheusEngine, PermissionPosture,
    RowKind, RuntimeError, ShapeAccounting, MAX_IMAGE_ATTACHMENT_BYTES,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::borrow::Cow;
use unicode_segmentation::UnicodeSegmentation;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const LIVE_TOOL_WINDOW: usize = 4;
const FOLD_TOOL_THRESHOLD: usize = 2;

/// Upper bounds for the in-memory transcript. Older turns are archived out of
/// RAM once the user is following the bottom of the conversation; the saved
/// `.jsonl` transcript remains available through `/resume`.
const MAX_TRANSCRIPT_ENTRIES: usize = 2_000;
const COMPACT_TRANSCRIPT_ENTRIES: usize = 1_200;
const MAX_TRANSCRIPT_BYTES: usize = 6 * 1024 * 1024;
const COMPACT_TRANSCRIPT_BYTES: usize = 4 * 1024 * 1024;

const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/model", "[name|#]  fuzzy-find models across all harnesses"),
    ("/new", "[name]  start a fresh session / tab (clears context & warm ACP)"),
    ("/resume", "[query]  resume a Morpheus tab or foreign session (agy/pi/claude/codex/reasonix)"),
    ("/view", "[full|agent]  toggle Full Conversation vs Agent Context view (Ctrl+T)"),
    ("/steer", "[msg]  interrupt active turn and force-send now (Ctrl+S / Alt+Enter)"),
    ("/fork", "[name]  branch current conversation into a new tab"),
    ("/tree", "browse full history & branches; type to fuzzy-find a jump point, Enter to rewind or switch"),
    ("/compact", "[focus]  compact context & reset warm session to free tokens"),
    ("/copy", "copy last assistant reply to clipboard"),
    ("/image", "[path|clear]  attach an image file (or press Ctrl+V to paste from clipboard)"),
    ("/export", "[path]  export conversation transcript to Markdown"),
    ("/name", "<name>  rename the current session tab"),
    ("/settings", "interactive TUI settings editor"),
    ("/mouse", "[on|off]  toggle terminal mouse capture (on by default; off = native text select/copy)"),
    ("/permission", "[reject|ask|allow]  tool authority posture (allow = YOLO auto-approve)"),
    ("/profile", "[name]  switch or create an isolated memory profile (remembered per dir)"),
    ("/team", "[slot] [harness/model|clear]  configure orchestrator team in modal (Ctrl+G / Alt+T)"),
    ("/skills", "[query] · show <name> · use <name> · clear  list/borrow harness skills"),
    ("/rules", "show absorbed project instruction files (AGENTS.md, CLAUDE.md, GEMINI.md, ...)"),
    ("/mcp", "[list|tools|show|add|remove|import|enable|disable|reload]  MCP servers from every harness"),
    ("/diff", "[staged|stat|checkpoint [id]|<ref>]  colorized git diff in-pane"),
    ("/undo", "[list|<id|n>]  restore working tree to a per-turn git checkpoint (reversible)"),
    ("/worktree", "[list|new <name> [base]|switch <name|main>|remove <name> [--force]]  isolated git worktree tabs"),
    ("/auth", "manage harness accounts, live quota, login & logout in one UI"),
    ("/login", "[harness]  sign in or switch to another account for a harness (or open /auth)"),
    ("/logout", "[harness]  sign out of a harness without leaving Morpheus"),
    ("/switch-account", "[harness]  sign out & sign into another account in one step"),
    ("/reload", "hot-reload profiles, tiers, themes, and model catalog"),
    ("/thinking", "[off|low|medium|high|xhigh]  cycle or set reasoning effort"),
    ("/role", "<role>  switch role profile (or press Tab when empty)"),
    ("/freehand", "[on|off]  toggle Freehand A2 bash-only collapse"),
    ("/naked", "[on|off|archive]  full-context hotswap dump + direct native session reuse"),
    ("/tier", "frontier|lower  override active model tier"),
    ("/theme", "[name]  list or hot-swap color theme"),
    ("/swap", "<harness>  switch harness (seals HandoffPacket mid-thread)"),
    ("/inspect", "toggle right-side Grant/Ledger/Models inspector"),
    ("/dry-run", "toggle pre-flight gate & preview mode"),
    ("/provider", "<name>  BYOK provider for built-in loop"),
    ("/base-url", "<url>  provider base URL override"),
    ("/verify", "<crate> <lock>  run in-process Edelweiss check"),
    ("/status", "workspace, harnesses, ledger & marks summary"),
    ("/profiles", "show roles and what each role can do"),
    ("/ledger", "[n]  recent hash-chained Sight ledger rows"),
    ("/cards", "[query]  list or search Mark-promoted cards"),
    ("/marks", "recent Mark and verification rows"),
    ("/clear", "clear viewport transcript"),
    ("/help", "show keybindings and commands"),
    ("/quit", "exit Morpheus"),
];

// Real-time 60fps 4D Pentachoron (5-cell / hyperpyramid) renderer in Unicode Braille.
// Performs true 4D rotation (XW, YW, and XZ planes), projects 4D -> 3D -> 2D with
// perspective, adds gentle vertical bobbing, and shades edges + glowing vertex
// nodes by 4D depth (w + z) so the hyperpyramid turns inside-out hypnotically.
//
// The emblem is the only chrome that needs a true 60Hz cadence. Busy-only
// chrome (spinners, elapsed timers) stays at a cheaper 60ms grid.
const EMBLEM_FRAME_INTERVAL: Duration = Duration::from_micros(16_667);
const BUSY_FRAME_INTERVAL: Duration = Duration::from_millis(60);

/// Advance the emblem's animation clock by one frame.
///
/// The schedule normally stays on a fixed grid (`last + interval`), so ordinary
/// timer skew does not stretch the cadence. If the loop falls far enough behind
/// that it would have to emit a catch-up frame within half an interval, resync
/// to `now` instead. The projection is a pure function of wall-clock time, so
/// dropping the missed tick loses no motion — whereas replaying it produces a
/// stutter followed by a burst of near-duplicate frames.
fn advance_anim_clock(last: Instant, interval: Duration, now: Instant) -> Instant {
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
struct SyncFrameWriter<W: Write> {
    inner: W,
    frame_buf: Vec<u8>,
}

impl<W: Write> SyncFrameWriter<W> {
    fn new(writer: W) -> Self {
        Self {
            inner: writer,
            frame_buf: Vec::with_capacity(64 * 1024),
        }
    }
}

impl<W: Write> Write for SyncFrameWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.frame_buf.is_empty() && !buf.is_empty() {
            queue!(&mut self.frame_buf, BeginSynchronizedUpdate)?;
        }
        self.frame_buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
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

// Pre-normalized unit 4-sphere vertices of the regular 5-cell (pentachoron).
// Raw vertices: (±1, ±1, ±1, -1/√5) with norm √(16/5) = 4/√5, and (0, 0, 0, 4/√5).
// Dividing by 4/√5 gives exact coordinates (±√5/4, ±√5/4, ±√5/4, -1/4) and (0, 0, 0, 1).
const PENTACHORON_S: f64 = 0.559_016_994_374_947_5; // sqrt(5) / 4
const PENTACHORON_VERTS: [[f64; 4]; 5] = [
    [PENTACHORON_S, PENTACHORON_S, PENTACHORON_S, -0.25],
    [PENTACHORON_S, -PENTACHORON_S, -PENTACHORON_S, -0.25],
    [-PENTACHORON_S, PENTACHORON_S, -PENTACHORON_S, -0.25],
    [-PENTACHORON_S, -PENTACHORON_S, PENTACHORON_S, -0.25],
    [0.0, 0.0, 0.0, 1.0],
];

const EMBLEM_MAX_COLS: usize = 76;
const EMBLEM_MAX_ROWS: usize = 28;
const EMBLEM_MAX_CELLS: usize = EMBLEM_MAX_COLS * EMBLEM_MAX_ROWS;

fn render_3d_morpheus_emblem(
    elapsed_secs: f64,
    max_width: u16,
    max_height: u16,
    p: &TuiPalette,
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

    // Smooth continuous 4D rotation angles + gentle vertical bobbing (trig hoisted once).
    let (s_xw, c_xw) = (elapsed_secs * 0.62).sin_cos();
    let (s_yw, c_yw) = (elapsed_secs * 0.39).sin_cos();
    let (s_xz, c_xz) = (elapsed_secs * 0.47).sin_cos();
    let bob_y = (h as f64) * 0.032 * (elapsed_secs * 1.5).sin();
    // 0.42 (rather than 0.45) leaves room for the 4D/3D perspective
    // magnification and the vertical bob, so no vertex or edge is clipped by
    // the braille field at the extremes of the tumble.
    let scale = ((w.min(h) as f64) * 0.42).max(18.0);
    let half_w = (w as f64) * 0.5;
    let half_h = (h as f64) * 0.5 + bob_y;

    let mut pts = [(0i32, 0i32, 0.0f64); 5];
    for (idx, &[mut x, mut y, mut z, mut ww]) in PENTACHORON_VERTS.iter().enumerate() {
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
        let depth = ww * 0.7 + z * 0.3;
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

    // All 10 edges of the complete graph K_5 (the 5-cell hyperpyramid)
    for i in 0..5 {
        for j in (i + 1)..5 {
            let avg_depth = (pts[i].2 + pts[j].2) * 0.5;
            if avg_depth > 0.22 {
                draw_line(&mut layer_glow[..total_cells], pts[i].0, pts[i].1, pts[j].0, pts[j].1, true);
            } else if avg_depth > -0.05 {
                draw_line(&mut layer_near[..total_cells], pts[i].0, pts[i].1, pts[j].0, pts[j].1, true);
            } else if avg_depth > -0.30 {
                draw_line(&mut layer_mid[..total_cells], pts[i].0, pts[i].1, pts[j].0, pts[j].1, false);
            } else {
                draw_line(&mut layer_far[..total_cells], pts[i].0, pts[i].1, pts[j].0, pts[j].1, false);
            }
        }
    }

    // Crisp glowing 3x3 vertex nodes so your eye tracks all 5 vertices in 4D.
    let node_radius = 1;
    for &(vx, vy, depth) in &pts {
        let target: &mut [u8] = if depth > 0.1 {
            &mut layer_glow[..total_cells]
        } else {
            &mut layer_near[..total_cells]
        };
        for dy in -node_radius..=node_radius {
            for dx in -node_radius..=node_radius {
                plot_dot(target, vx + dx, vy + dy);
            }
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

#[derive(Debug, Clone)]
enum EntryKind {
    User {
        text: String,
    },
    Assistant {
        harness: String,
        text: String,
        tools: Vec<ToolPill>,
        footer: String,
    },
    Refusal {
        reason: String,
        detail: String,
        ledger: Option<String>,
        hint: String,
    },
    System {
        title: String,
        body: String,
        tone: SystemTone,
    },
    /// Historical user turn replayed natively from a `.jsonl` session.
    /// Display-only for ordinary prompts, but explicitly carried by handoffs,
    /// `/compact`, naked switches, and branch context dumps.
    ReplayedUser {
        text: String,
        in_handoff: bool,
    },
    /// Historical assistant turn replayed natively from a `.jsonl` session
    /// (with full markdown, collapsible tool pills, and metadata footer).
    /// Display-only for ordinary prompts, but explicitly carried by handoffs,
    /// `/compact`, naked switches, and branch context dumps.
    ReplayedAssistant {
        harness: String,
        text: String,
        tools: Vec<ToolPill>,
        footer: String,
    },
    /// Seam divider between replayed `.jsonl` history above and live Morpheus
    /// turns below. In `AgentContext` view, expands into the exact wire payload
    /// the agent received or will receive.
    ContextBoundary {
        session_label: String,
        turns: usize,
        tools: usize,
        source_bytes: u64,
        mode_label: String,
        target_label: String,
        wire_summary: String,
        packet_hash: Option<String>,
        mark_state: Option<String>,
        handle_count: usize,
        wire_payload_chars: usize,
        handoff_verbatim: Option<String>,
        file_path: String,
        is_native: bool,
        delivered: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryViewMode {
    /// Full native `.jsonl` conversation replay + context boundary + live turns.
    Full,
    /// Only what the agent actually received / will receive on the wire + live turns.
    AgentContext,
}

#[derive(Debug, Clone)]
struct ResumedSessionMeta {
    session_label: String,
    turns: usize,
    tools: usize,
    source_bytes: u64,
    mode_label: String,
    wire_payload_chars: usize,
    is_native: bool,
    delivered: bool,
}

#[derive(Debug, Clone, Copy)]
enum SystemTone {
    Accent,
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone)]
struct ToolPill {
    tool: String,
    summary: String,
    elided: Option<String>,
    is_error: bool,
    running: bool,
    started_at: Option<Instant>,
    duration_ms: Option<u64>,
}

struct McpProbeMsg {
    title: String,
    body: String,
    tone: SystemTone,
}

enum WorkerMsg {
    BuiltinEvent(BuiltinEvent),
    Status(String),
    TextChunk(String),
    ThoughtChunk(String),
    ToolStart { tool: String, summary: String },
    ToolEnd { tool: String, is_error: bool },
    HarnessCommands { harness: String, commands: Vec<(String, String)> },
    /// The agent is blocked on a `session/request_permission`. The UI answers
    /// through `reply`; dropping it is read as a cancelled request.
    Permission {
        request: AcpPermissionRequest,
        reply: Sender<AcpPermissionAnswer>,
    },
    Finished(Box<WorkerResult>),
}

struct WarmAcp {
    harness: String,
    model: String,
    effort: Option<String>,
    permission: PermissionPosture,
    session: AcpSession,
}

/// Identity and lifecycle of one dispatched turn.
///
/// Cancellation must be able to tell "this turn is still running" from "this
/// turn already released the adapter". The `done` flag is set by the worker as
/// it exits, so a delayed force-terminate never fires into a *replacement*
/// turn that started on the same warm ACP session.
#[derive(Clone)]
struct TurnToken {
    id: u64,
    done: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
}

impl TurnToken {
    fn new(id: u64) -> Self {
        Self {
            id,
            done: Arc::new(AtomicBool::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    fn finish(&self) {
        self.done.store(true, Ordering::SeqCst);
    }

    fn is_done(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }

    fn mark_cancelled(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    fn was_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

#[derive(Clone)]
enum ActiveCancel {
    Acp {
        handle: AcpCancelHandle,
        token: TurnToken,
    },
    Pid {
        pid: u32,
        token: TurnToken,
    },
}

impl ActiveCancel {
    fn turn_id(&self) -> u64 {
        match self {
            ActiveCancel::Acp { token, .. } | ActiveCancel::Pid { token, .. } => token.id,
        }
    }
}

enum WorkerResult {
    Assistant {
        harness: String,
        text: String,
        tools: Vec<ToolPill>,
        footer: String,
        next_fuel: Option<u64>,
    },
    DryRun {
        title: String,
        body: String,
    },
    Refused {
        reason: RefusalReason,
        detail: String,
        ledger: Option<String>,
    },
    Error(String),
}

struct ChannelSink {
    tx: Sender<WorkerMsg>,
}

impl EventSink for ChannelSink {
    fn emit(&mut self, event: &BuiltinEvent) {
        let _ = self.tx.send(WorkerMsg::BuiltinEvent(event.clone()));
    }
}

static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static TERMINAL_ENHANCED_KEYS: AtomicBool = AtomicBool::new(false);
static TERMINAL_PANIC_HOOK: Once = Once::new();

fn restore_terminal_state(enhanced_keys: bool) {
    let mut stdout = io::stdout();
    if enhanced_keys {
        let _ = execute!(stdout, PopKeyboardEnhancementFlags);
    }
    let _ = disable_raw_mode();
    let _ = execute!(
        stdout,
        cursor::Show,
        LeaveAlternateScreen,
        DisableBracketedPaste,
        DisableMouseCapture
    );
    let _ = stdout.flush();
}

fn install_terminal_panic_hook() {
    TERMINAL_PANIC_HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
                restore_terminal_state(TERMINAL_ENHANCED_KEYS.load(Ordering::SeqCst));
            }
            prev(info);
        }));
    });
}

struct TerminalGuard {
    enhanced_keys: bool,
}

impl TerminalGuard {
    fn enter(mouse_capture: bool) -> io::Result<Self> {
        install_terminal_panic_hook();
        enable_raw_mode()?;
        let enhanced_keys = supports_keyboard_enhancement().unwrap_or(false);
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
        if mouse_capture {
            execute!(stdout, EnableMouseCapture)?;
        } else {
            let _ = execute!(stdout, DisableMouseCapture);
        }
        if enhanced_keys {
            let _ = execute!(
                stdout,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            );
        }
        TERMINAL_ENHANCED_KEYS.store(enhanced_keys, Ordering::SeqCst);
        TERMINAL_ACTIVE.store(true, Ordering::SeqCst);
        Ok(Self { enhanced_keys })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
            restore_terminal_state(self.enhanced_keys);
        }
    }
}

#[derive(Clone)]
struct ModelChoice {
    harness: String,
    adapter_tier: AdapterTier,
    model_id: String,
    provider: Option<String>,
    tier: ModelTier,
    source: String,
    display_name: Option<String>,
    available: bool,
    note: Option<String>,
}

impl ModelChoice {
    fn full_label(&self) -> String {
        format!("{}/{}", self.harness, self.model_id)
    }
}

type ModelCatalogData = (Vec<ModelChoice>, Vec<String>);

#[derive(Clone)]
struct ModelCatalog {
    cache: Arc<Mutex<Option<ModelCatalogData>>>,
    workspace: PathBuf,
}

impl ModelCatalog {
    fn start(workspace: &Path) -> Self {
        let cache = Arc::new(Mutex::new(None));
        let bg = Arc::clone(&cache);
        let workspace = workspace.to_path_buf();
        let live_workspace = workspace.clone();
        std::thread::spawn(move || {
            // Publish the cheap config/cache catalog first so the picker is
            // usable immediately, then replace it with the live harness
            // catalog once the slow model commands return.
            let built = Self::discover_sync(&live_workspace, false);
            if let Ok(mut g) = bg.lock() {
                *g = Some(built);
            }
            let built = Self::discover_sync(&live_workspace, true);
            if let Ok(mut g) = bg.lock() {
                *g = Some(built);
            }
        });
        Self { cache, workspace }
    }

    fn discover_sync(workspace: &Path, live: bool) -> (Vec<ModelChoice>, Vec<String>) {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let specs: Vec<_> = all_harness_specs()
            .into_iter()
            .filter(|spec| harness_is_available(spec.name))
            .collect();

        // Live harness commands (agy, opencode) are slow and independent.
        // Run them concurrently so the catalog is ready after the slowest
        // harness, not after the sum of all of them.
        let mut results: Vec<(usize, Vec<_>)> = if live {
            std::thread::scope(|scope| {
                let handles: Vec<_> = specs
                    .iter()
                    .enumerate()
                    .map(|(index, spec)| {
                        let home = home.clone();
                        let workspace = workspace.to_path_buf();
                        scope.spawn(move || {
                            let models = discover_models_with(
                                spec.name,
                                Some(&workspace),
                                home.as_deref(),
                                true,
                            );
                            (index, models)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .filter_map(|handle| handle.join().ok())
                    .collect()
            })
        } else {
            specs
                .iter()
                .enumerate()
                .map(|(index, spec)| {
                    let models =
                        discover_models_with(spec.name, Some(workspace), home.as_deref(), false);
                    (index, models)
                })
                .collect()
        };
        results.sort_by_key(|(index, _)| *index);

        let mut all = Vec::new();
        let mut harnesses = Vec::new();
        for (index, models) in results {
            let spec = specs[index];
            if models.is_empty() {
                continue;
            }
            harnesses.push(spec.name.to_string());
            for m in models {
                all.push(ModelChoice {
                    harness: spec.name.to_string(),
                    adapter_tier: spec.tier,
                    model_id: m.id,
                    provider: m.provider,
                    tier: m.tier,
                    source: m.source,
                    display_name: m.display_name,
                    available: m.available,
                    note: m.note,
                });
            }
        }
        (all, harnesses)
    }

    fn snapshot(&self) -> (Vec<ModelChoice>, Vec<String>) {
        if let Ok(g) = self.cache.lock() {
            if let Some(cached) = g.as_ref() {
                return cached.clone();
            }
        }
        // Never block the UI thread on config reads or live harness commands.
        // The startup thread publishes the config catalog first (then live),
        // so an empty result only means "still scanning".
        (Vec::new(), Vec::new())
    }

    fn models_for_harness(&self, harness: &str) -> Vec<String> {
        if let Ok(g) = self.cache.lock() {
            if let Some((all, _)) = g.as_ref() {
                return all
                    .iter()
                    .filter(|c| c.harness == harness)
                    .map(|c| c.model_id.clone())
                    .collect();
            }
        }
        let home = std::env::var_os("HOME").map(PathBuf::from);
        discover_models_with(harness, Some(&self.workspace), home.as_deref(), false)
            .into_iter()
            .map(|m| m.id)
            .collect()
    }

    fn refresh(&self) {
        let bg = Arc::clone(&self.cache);
        let workspace = self.workspace.clone();
        std::thread::spawn(move || {
            let built = Self::discover_sync(&workspace, true);
            if let Ok(mut g) = bg.lock() {
                *g = Some(built);
            }
        });
    }
}

#[derive(Clone)]
struct SavedBranch {
    tab: String,
    entries: Vec<EntryKind>,
    archived_turns: usize,
}

struct TreeModal {
    /// Index into the rows that survive the fuzzy filter, not into the tree.
    selected: usize,
    /// Jump-point filter. Every row's visible text is matched, so a phrase you
    /// remember saying (or a tool name, or a branch tab) finds its turn.
    query: String,
    /// Snapshot of rows when the modal opened (avoids rebuilding on every frame/key).
    rows: Vec<TreeRow>,
    /// Cached filtered row indexes for `query`.
    cached_visible: Vec<usize>,
}

/// Rows a single PgUp/PgDn covers in the tree modal.
const TREE_PAGE_STEP: usize = 8;

impl TreeModal {
    /// Open the modal, optionally pre-filtered by `/tree <phrase>`. With no
    /// query the cursor lands on the newest row so the tree opens at the
    /// bottom (like the transcript) and `↑` walks back through history instead
    /// of `↓` starting from the first turn ever recorded.
    fn open(rows: &[TreeRow], query: &str) -> Self {
        let owned = rows.to_vec();
        let cached_visible = filter_tree_rows(&owned, query);
        let mut modal = Self {
            selected: 0,
            query: query.to_string(),
            rows: owned,
            cached_visible,
        };
        modal.reanchor(rows);
        modal
    }

    fn cached_rows(&self) -> &[TreeRow] {
        &self.rows
    }

    fn cached_visible(&self) -> &[usize] {
        &self.cached_visible
    }

    /// Row indexes to show, best fuzzy match first. An empty query keeps tree
    /// order (oldest → newest) so the modal still opens at the bottom.
    #[cfg(test)]
    fn visible(&self, rows: &[TreeRow]) -> Vec<usize> {
        if rows.len() == self.rows.len() {
            self.cached_visible.clone()
        } else {
            filter_tree_rows(rows, &self.query)
        }
    }

    /// Typing re-anchors on the best match, so the row you were hunting for
    /// rises to the cursor as soon as the letters are unambiguous.
    fn push_char(&mut self, rows: &[TreeRow], c: char) {
        self.query.push(c);
        self.cached_visible = filter_tree_rows(rows, &self.query);
        self.reanchor(rows);
    }

    fn backspace(&mut self, rows: &[TreeRow]) {
        if self.query.pop().is_some() {
            self.cached_visible = filter_tree_rows(rows, &self.query);
            self.reanchor(rows);
        }
    }

    /// Drop the filter and return the cursor to the bottom of the full tree.
    fn clear_query(&mut self, rows: &[TreeRow]) {
        self.query.clear();
        self.cached_visible = filter_tree_rows(rows, &self.query);
        self.reanchor(rows);
    }

    /// Best match when the query filters, bottom of the tree when it does not
    /// — deleting the last character should land back on "now", not on the
    /// oldest turn.
    fn reanchor(&mut self, rows: &[TreeRow]) {
        if self.query.trim().is_empty() {
            self.selected = rows.len().saturating_sub(1);
        } else {
            self.selected = 0;
            self.clamp(rows);
        }
    }

    fn clamp(&mut self, rows: &[TreeRow]) {
        let len = if rows.len() == self.rows.len() {
            self.cached_visible.len()
        } else {
            filter_tree_rows(rows, &self.query).len()
        };
        self.selected = self.selected.min(len.saturating_sub(1));
    }
}

struct SettingsModal {
    selected: usize,
}

/// A blocking `session/request_permission` surfaced as a floating card.
struct ApprovalModal {
    request: AcpPermissionRequest,
    selected: usize,
    /// `None` once an answer was sent (or the turn was cancelled).
    reply: Option<Sender<AcpPermissionAnswer>>,
}

#[derive(Clone, Default)]
struct InspectorSnapshot {
    axes: Option<PolicyAxes>,
    grant: Option<Grant>,
    barricade: bool,
    chain_ok: bool,
    row_count: usize,
    recent_rows: Vec<(u64, RowKind)>,
    models: Vec<String>,
    instructions: Vec<String>,
    git_branch: Option<String>,
    workspace_trusted: bool,
}

type ModelFilterCache = std::cell::RefCell<Option<(String, Option<String>, Vec<usize>)>>;

struct ModelPicker {
    all: Vec<ModelChoice>,
    harnesses: Vec<String>,
    harness_filter: Option<usize>,
    query: String,
    cursor: usize,
    selected: usize,
    /// When `Some`, selecting a model binds that orchestrator team slot
    /// instead of switching the active chat model.
    target_slot: Option<TeamSlot>,
    /// `(query, harness filter, matching indices)` memo so rendering does not
    /// re-score and re-allocate every model on every frame.
    filter_cache: ModelFilterCache,
}

impl ModelPicker {
    fn open_from(catalog: &ModelCatalog, initial_query: String) -> Self {
        let (all, harnesses) = catalog.snapshot();
        let cursor = initial_query.len();
        Self {
            all,
            harnesses,
            harness_filter: None,
            query: initial_query,
            cursor,
            selected: 0,
            target_slot: None,
            filter_cache: std::cell::RefCell::new(None),
        }
    }

    fn open_for_team_slot(catalog: &ModelCatalog, slot: TeamSlot) -> Self {
        let mut picker = Self::open_from(catalog, String::new());
        picker.target_slot = Some(slot);
        picker
    }

    fn insert_char(&mut self, c: char) {
        self.cursor = self.cursor.min(self.query.len());
        self.query.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.selected = 0;
        self.clamp_selection();
    }

    fn insert_str(&mut self, s: &str) {
        self.cursor = self.cursor.min(self.query.len());
        self.query.insert_str(self.cursor, s);
        self.cursor += s.len();
        self.selected = 0;
        self.clamp_selection();
    }

    fn backspace(&mut self) {
        self.cursor = self.cursor.min(self.query.len());
        if self.cursor == 0 {
            return;
        }
        let prev = self.query[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0);
        self.query.drain(prev..self.cursor);
        self.cursor = prev;
        self.clamp_selection();
    }

    fn delete_forward(&mut self) {
        self.cursor = self.cursor.min(self.query.len());
        if self.cursor >= self.query.len() {
            return;
        }
        if let Some(ch) = self.query[self.cursor..].chars().next() {
            self.query.drain(self.cursor..self.cursor + ch.len_utf8());
            self.clamp_selection();
        }
    }

    fn delete_word_back(&mut self) {
        self.cursor = self.cursor.min(self.query.len());
        if self.cursor == 0 {
            return;
        }
        let before = &self.query[..self.cursor];
        let trimmed_len = before.trim_end().len();
        let cut = prev_word_boundary(&before[..trimmed_len]);
        self.query.drain(cut..self.cursor);
        self.cursor = cut;
        self.clamp_selection();
    }

    fn kill_to_start(&mut self) {
        self.cursor = self.cursor.min(self.query.len());
        if self.cursor == 0 {
            return;
        }
        self.query.drain(..self.cursor);
        self.cursor = 0;
        self.clamp_selection();
    }

    fn move_left(&mut self) {
        self.cursor = self.cursor.min(self.query.len());
        if self.cursor == 0 {
            return;
        }
        self.cursor = self.query[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0);
    }

    fn move_right(&mut self) {
        self.cursor = self.cursor.min(self.query.len());
        if self.cursor >= self.query.len() {
            return;
        }
        if let Some(ch) = self.query[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    fn move_home(&mut self) {
        self.cursor = 0;
    }

    fn move_end(&mut self) {
        self.cursor = self.query.len();
    }

    fn set_cursor_col(&mut self, target_col: usize) {
        self.cursor = display_col_to_byte(&self.query, target_col);
    }

    fn active_harness_filter(&self) -> Option<&str> {
        self.harness_filter
            .and_then(|idx| self.harnesses.get(idx))
            .map(String::as_str)
    }

    fn cycle_harness_filter(&mut self) {
        if self.harnesses.is_empty() {
            self.harness_filter = None;
            return;
        }
        self.harness_filter = match self.harness_filter {
            None => Some(0),
            Some(i) if i + 1 < self.harnesses.len() => Some(i + 1),
            Some(_) => None,
        };
        self.selected = 0;
    }

    fn filtered(&self) -> Vec<&ModelChoice> {
        let filter_h = self.active_harness_filter();
        let query = self.query.trim().to_string();
        let harness_key = filter_h.map(str::to_string);

        let cached = self.filter_cache.borrow();
        if let Some((cached_query, cached_harness, indices)) = cached.as_ref() {
            if *cached_query == query && *cached_harness == harness_key {
                return indices
                    .iter()
                    .filter_map(|index| self.all.get(*index))
                    .collect();
            }
        }
        drop(cached);

        let mut scored: Vec<(i32, usize)> = self
            .all
            .iter()
            .enumerate()
            .filter(|(_, choice)| filter_h.is_none_or(|h| choice.harness == h))
            .filter_map(|(index, choice)| {
                if query.is_empty() {
                    Some((0, index))
                } else {
                    let label = choice.full_label();
                    let candidate = choice
                        .display_name
                        .as_ref()
                        .map(|name| format!("{label} {name}"))
                        .unwrap_or(label);
                    fuzzy_score(&query, &candidate).map(|score| (score, index))
                }
            })
            .collect();
        if query.is_empty() {
            // Keep the catalog order, but put usable models first so the
            // picker opens on something the user can actually select.
            scored.sort_by_key(|(_, index)| {
                std::cmp::Reverse(self.all[*index].available)
            });
        } else {
            scored.sort_by_key(|(score, index)| {
                (
                    std::cmp::Reverse(*score),
                    std::cmp::Reverse(self.all[*index].available),
                )
            });
        }
        let indices: Vec<usize> = scored.into_iter().map(|(_, index)| index).collect();
        *self.filter_cache.borrow_mut() =
            Some((query, harness_key, indices.clone()));
        indices
            .iter()
            .filter_map(|index| self.all.get(*index))
            .collect()
    }

    fn clamp_selection(&mut self) {
        let len = self.filtered().len();
        if len == 0 {
            self.selected = 0;
        } else if self.selected >= len {
            self.selected = len - 1;
        }
    }
}

enum SessionIndexMsg {
    Seed(Vec<ResumableSession>),
    Item(ResumableSession),
    Done(Vec<ResumableSession>),
}

struct SessionIndex {
    sessions: Vec<ResumableSession>,
    by_path: HashMap<PathBuf, usize>,
    scanning: bool,
    pending_refresh: bool,
    dirty_sort: bool,
    version: u64,
    rx: Option<Receiver<SessionIndexMsg>>,
}

impl SessionIndex {
    fn start(workspace_dir: &std::path::Path, host: &str) -> Self {
        let mut idx = Self {
            sessions: Vec::new(),
            by_path: HashMap::new(),
            scanning: false,
            pending_refresh: false,
            dirty_sort: false,
            version: 0,
            rx: None,
        };
        idx.spawn_scan(workspace_dir, host, true);
        idx
    }

    /// Incrementally rescan Morpheus tabs and foreign sessions without
    /// clearing the currently visible session list. Safe to call whenever
    /// a tab is created, a turn completes, or `/resume` opens.
    fn refresh(&mut self, workspace_dir: &std::path::Path, host: &str) {
        if self.scanning {
            self.pending_refresh = true;
            return;
        }
        self.pending_refresh = false;
        self.spawn_scan(workspace_dir, host, false);
    }

    fn spawn_scan(&mut self, workspace_dir: &std::path::Path, host: &str, seed_from_disk: bool) {
        let cache_path = workspace_dir.join(".morpheus").join("sessions_cache.json");
        let (tx, rx) = mpsc::channel();
        let dir = workspace_dir.to_path_buf();
        let host = host.to_string();
        let existing = if seed_from_disk {
            None
        } else {
            Some(self.sessions.clone())
        };
        std::thread::spawn(move || {
            // Load the cached index off the UI thread so startup never stalls
            // parsing hundreds of KB of cached JSON before the first frame.
            let cached: Vec<ResumableSession> = match existing {
                Some(prev) => prev,
                None => std::fs::read_to_string(&cache_path)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Vec<ResumableSession>>(&raw).ok())
                    .unwrap_or_default(),
            };
            let cached_map: HashMap<PathBuf, ResumableSession> = cached
                .iter()
                .map(|s| (s.path.clone(), s.clone()))
                .collect();
            if seed_from_disk
                && !cached.is_empty()
                && tx.send(SessionIndexMsg::Seed(cached)).is_err()
            {
                return;
            }
            let mut collected = Vec::with_capacity(cached_map.len());
            discover_resumable_sessions_streaming_with_cache(&dir, &host, &cached_map, |session| {
                let unchanged = cached_map
                    .get(&session.path)
                    .is_some_and(|prev| prev == &session);
                collected.push(session.clone());
                if unchanged {
                    true
                } else {
                    tx.send(SessionIndexMsg::Item(session)).is_ok()
                }
            });
            collected.sort_by_key(|a| std::cmp::Reverse(a.updated_unix_ms));
            // Persist the cache on the background thread (atomic rename) so the
            // TUI thread never stalls writing JSON and readers never see a
            // half-written cache file.
            if let Some(parent) = cache_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(json) = serde_json::to_string(&collected) {
                let tmp = cache_path.with_extension(format!("json.tmp.{}", std::process::id()));
                if std::fs::write(&tmp, json).is_ok() {
                    let _ = std::fs::rename(&tmp, &cache_path);
                }
            }
            let _ = tx.send(SessionIndexMsg::Done(collected));
        });

        self.scanning = true;
        self.rx = Some(rx);
    }

    fn poll(&mut self, sort_now: bool) -> bool {
        let mut finished: Option<Vec<ResumableSession>> = None;
        let mut disconnected = false;
        let mut changed = false;
        if let Some(rx) = &self.rx {
            // Drain newly discovered sessions in O(1) per item via `by_path`.
            for _ in 0..256 {
                match rx.try_recv() {
                    Ok(SessionIndexMsg::Seed(seeded)) => {
                        self.by_path = seeded
                            .iter()
                            .enumerate()
                            .map(|(idx, s)| (s.path.clone(), idx))
                            .collect();
                        self.sessions = seeded;
                        self.dirty_sort = false;
                        self.version = self.version.wrapping_add(1);
                        changed = true;
                    }
                    Ok(SessionIndexMsg::Item(item)) => {
                        if let Some(&idx) = self.by_path.get(&item.path) {
                            self.sessions[idx] = item;
                        } else {
                            let idx = self.sessions.len();
                            self.by_path.insert(item.path.clone(), idx);
                            self.sessions.push(item);
                        }
                        self.dirty_sort = true;
                        self.version = self.version.wrapping_add(1);
                        changed = true;
                    }
                    Ok(SessionIndexMsg::Done(full)) => {
                        finished = Some(full);
                        changed = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }

        if let Some(full) = finished {
            if self.sessions != full {
                self.by_path = full
                    .iter()
                    .enumerate()
                    .map(|(idx, s)| (s.path.clone(), idx))
                    .collect();
                self.sessions = full;
                self.version = self.version.wrapping_add(1);
            }
            self.scanning = false;
            self.dirty_sort = false;
            self.rx = None;
        } else if disconnected {
            self.scanning = false;
            self.rx = None;
        }

        if sort_now && self.dirty_sort {
            self.sessions
                .sort_by_key(|a| std::cmp::Reverse(a.updated_unix_ms));
            self.by_path = self
                .sessions
                .iter()
                .enumerate()
                .map(|(idx, s)| (s.path.clone(), idx))
                .collect();
            self.dirty_sort = false;
            self.version = self.version.wrapping_add(1);
        }
        changed
    }
}

const RESUME_SOURCES: &[(SessionSource, &str)] = &[
    (SessionSource::MorpheusTab, "morpheus"),
    (SessionSource::Agy, "agy"),
    (SessionSource::Pi, "pi"),
    (SessionSource::Claude, "claude"),
    (SessionSource::Codex, "codex"),
    (SessionSource::Reasonix, "reasonix"),
];

struct ResumePicker {
    source_filter: Option<usize>,
    query: String,
    cursor: usize,
    selected: usize,
    cached_key: Option<(u64, Option<usize>, String)>,
    cached_indices: Vec<usize>,
}

impl ResumePicker {
    fn open(initial_query: String) -> Self {
        let cursor = initial_query.len();
        Self {
            source_filter: None,
            query: initial_query,
            cursor,
            selected: 0,
            cached_key: None,
            cached_indices: Vec::new(),
        }
    }

    /// Return cached filtered session indexes, recomputing only when the
    /// session index version, source filter, or query string changes.
    fn filtered_indices_cached<'a>(
        &'a mut self,
        all: &[ResumableSession],
        index_version: u64,
    ) -> &'a [usize] {
        let cache_hit = self.cached_key.as_ref().is_some_and(|(v, f, q)| {
            *v == index_version && *f == self.source_filter && q == &self.query
        });
        if !cache_hit {
            let src_filter = self.active_source_filter();
            let q = self.query.trim();
            if q.is_empty() {
                self.cached_indices = all
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| src_filter.is_none_or(|f| &s.source == f))
                    .map(|(i, _)| i)
                    .collect();
            } else {
                let mut scored: Vec<(i32, usize)> = all
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| src_filter.is_none_or(|f| &s.source == f))
                    .filter_map(|(i, s)| {
                        let hay = format!("{} {}", s.full_label(), s.title);
                        fuzzy_score(q, &hay).map(|score| (score, i))
                    })
                    .collect();
                scored.sort_by_key(|a| std::cmp::Reverse(a.0));
                self.cached_indices = scored.into_iter().map(|(_, i)| i).collect();
            }
            self.cached_key = Some((index_version, self.source_filter, self.query.clone()));
        }
        &self.cached_indices
    }

    fn insert_char(&mut self, c: char, all: &[ResumableSession]) {
        self.cursor = self.cursor.min(self.query.len());
        self.query.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.selected = 0;
        self.clamp_selection(all);
    }

    fn insert_str(&mut self, s: &str, all: &[ResumableSession]) {
        self.cursor = self.cursor.min(self.query.len());
        self.query.insert_str(self.cursor, s);
        self.cursor += s.len();
        self.selected = 0;
        self.clamp_selection(all);
    }

    fn backspace(&mut self, all: &[ResumableSession]) {
        self.cursor = self.cursor.min(self.query.len());
        if self.cursor == 0 {
            return;
        }
        let prev = self.query[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0);
        self.query.drain(prev..self.cursor);
        self.cursor = prev;
        self.clamp_selection(all);
    }

    fn delete_forward(&mut self, all: &[ResumableSession]) {
        self.cursor = self.cursor.min(self.query.len());
        if self.cursor >= self.query.len() {
            return;
        }
        if let Some(ch) = self.query[self.cursor..].chars().next() {
            self.query.drain(self.cursor..self.cursor + ch.len_utf8());
            self.clamp_selection(all);
        }
    }

    fn delete_word_back(&mut self, all: &[ResumableSession]) {
        self.cursor = self.cursor.min(self.query.len());
        if self.cursor == 0 {
            return;
        }
        let before = &self.query[..self.cursor];
        let trimmed_len = before.trim_end().len();
        let cut = prev_word_boundary(&before[..trimmed_len]);
        self.query.drain(cut..self.cursor);
        self.cursor = cut;
        self.clamp_selection(all);
    }

    fn kill_to_start(&mut self, all: &[ResumableSession]) {
        self.cursor = self.cursor.min(self.query.len());
        if self.cursor == 0 {
            return;
        }
        self.query.drain(..self.cursor);
        self.cursor = 0;
        self.clamp_selection(all);
    }

    fn move_left(&mut self) {
        self.cursor = self.cursor.min(self.query.len());
        if self.cursor == 0 {
            return;
        }
        self.cursor = self.query[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0);
    }

    fn move_right(&mut self) {
        self.cursor = self.cursor.min(self.query.len());
        if self.cursor >= self.query.len() {
            return;
        }
        if let Some(ch) = self.query[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    fn move_home(&mut self) {
        self.cursor = 0;
    }

    fn move_end(&mut self) {
        self.cursor = self.query.len();
    }

    fn set_cursor_col(&mut self, target_col: usize) {
        self.cursor = display_col_to_byte(&self.query, target_col);
    }

    fn active_source_filter(&self) -> Option<&'static SessionSource> {
        self.source_filter
            .and_then(|idx| RESUME_SOURCES.get(idx))
            .map(|(src, _)| src)
    }

    fn cycle_source_filter(&mut self) {
        self.source_filter = match self.source_filter {
            None => Some(0),
            Some(i) if i + 1 < RESUME_SOURCES.len() => Some(i + 1),
            Some(_) => None,
        };
        self.selected = 0;
    }

    fn filtered<'a>(&self, all: &'a [ResumableSession]) -> Vec<&'a ResumableSession> {
        let src_filter = self.active_source_filter();
        let q = self.query.trim();
        let mut scored: Vec<(i32, &'a ResumableSession)> = all
            .iter()
            .filter(|s| src_filter.is_none_or(|f| &s.source == f))
            .filter_map(|s| {
                if q.is_empty() {
                    Some((0, s))
                } else {
                    let hay = format!("{} {}", s.full_label(), s.title);
                    fuzzy_score(q, &hay).map(|score| (score, s))
                }
            })
            .collect();
        if !q.is_empty() {
            scored.sort_by_key(|a| std::cmp::Reverse(a.0));
        }
        scored.into_iter().map(|(_, s)| s).collect()
    }

    fn clamp_selection(&mut self, all: &[ResumableSession]) {
        let len = self.filtered(all).len();
        if len == 0 {
            self.selected = 0;
        } else if self.selected >= len {
            self.selected = len - 1;
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct RoleBinding {
    harness: String,
    model: String,
    model_tier: String,
    #[serde(default)]
    provider: Option<String>,
}

impl RoleBinding {
    fn label(&self) -> String {
        format!("{}/{}", self.harness, self.model)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TeamSlot {
    Supervisor,
    Implementer,
    Reviewer,
}

impl TeamSlot {
    const ALL: [TeamSlot; 3] = [
        TeamSlot::Supervisor,
        TeamSlot::Implementer,
        TeamSlot::Reviewer,
    ];

    fn from_index(idx: usize) -> Self {
        Self::ALL[idx % Self::ALL.len()]
    }

    fn index(self) -> usize {
        match self {
            TeamSlot::Supervisor => 0,
            TeamSlot::Implementer => 1,
            TeamSlot::Reviewer => 2,
        }
    }

    fn name(self) -> &'static str {
        match self {
            TeamSlot::Supervisor => "supervisor",
            TeamSlot::Implementer => "implementer",
            TeamSlot::Reviewer => "reviewer",
        }
    }

    fn description(self) -> &'static str {
        match self {
            TeamSlot::Supervisor => "read-only; plans, dispatches & synthesizes (active model in orchestrator role)",
            TeamSlot::Implementer => "writes code & runs tests when dispatched by the supervisor",
            TeamSlot::Reviewer => "adversarial audit & repro when dispatched (read-only, barricaded verdict)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TeamAction {
    PickModel,
    UseCurrent,
    ClearSlot,
    ActivateOrchestrator,
}

struct TeamModal {
    selected: usize,
    status_line: Option<(String, bool)>,
}

impl TeamModal {
    fn open() -> Self {
        Self {
            selected: 0,
            status_line: None,
        }
    }

    fn open_at(slot: TeamSlot) -> Self {
        Self {
            selected: slot.index(),
            status_line: None,
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct OrchestratorTeam {
    #[serde(default)]
    supervisor: Option<RoleBinding>,
    #[serde(default)]
    implementer: Option<RoleBinding>,
    #[serde(default)]
    reviewer: Option<RoleBinding>,
}

impl OrchestratorTeam {
    fn get(&self, slot: TeamSlot) -> Option<&RoleBinding> {
        match slot {
            TeamSlot::Supervisor => self.supervisor.as_ref(),
            TeamSlot::Implementer => self.implementer.as_ref(),
            TeamSlot::Reviewer => self.reviewer.as_ref(),
        }
    }

    fn set(&mut self, slot: TeamSlot, binding: Option<RoleBinding>) {
        match slot {
            TeamSlot::Supervisor => self.supervisor = binding,
            TeamSlot::Implementer => self.implementer = binding,
            TeamSlot::Reviewer => self.reviewer = binding,
        }
    }

    fn configured_count(&self) -> usize {
        usize::from(self.supervisor.is_some())
            + usize::from(self.implementer.is_some())
            + usize::from(self.reviewer.is_some())
    }

    fn delegation_active(&self) -> bool {
        self.implementer.is_some() || self.reviewer.is_some()
    }

    fn settings_summary(&self) -> String {
        let n = self.configured_count();
        if n == 0 {
            "profile defaults · Enter to override".into()
        } else if self.delegation_active() {
            format!("{n}/3 slots · delegation active · Enter to edit")
        } else {
            "supervisor only · Enter to add implementer/reviewer".into()
        }
    }
}

/// Resolve the bounded dispatch targets the orchestrator may call. Configured
/// /team slots win; unset slots fall back to the role profile's harness and
/// that harness's *current default model*, so the supervisor works before the
/// user opens the team modal without hardcoding a stale model id.
fn dispatch_config_for_team(
    team: &OrchestratorTeam,
    profiles: &[RoleProfile],
    tab: &str,
    permission: PermissionPosture,
    workspace: &Path,
    home: Option<&Path>,
) -> DispatchConfig {
    let target = |binding: Option<&RoleBinding>, role: &str| {
        if let Some(binding) = binding {
            return Some(DispatchTarget {
                harness: binding.harness.clone(),
                model: binding.model.clone(),
                provider: binding.provider.clone(),
            });
        }
        let profile = profiles.iter().find(|profile| profile.role == role)?;
        let picked = default_model_with(&profile.harness, Some(workspace), home, false);
        let model = picked
            .as_ref()
            .map(|model| model.id.clone())
            .unwrap_or_else(|| profile.model.clone());
        let provider = picked
            .and_then(|model| model.provider)
            .or_else(|| (!profile.provider.trim().is_empty()).then(|| profile.provider.clone()));
        Some(DispatchTarget {
            harness: profile.harness.clone(),
            model,
            provider,
        })
    };
    DispatchConfig {
        implementer: target(team.implementer.as_ref(), "implementer"),
        reviewer: target(team.reviewer.as_ref(), "reviewer"),
        tab: tab.to_string(),
        permission: Some(permission),
        ..DispatchConfig::default()
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct TuiPrefs {
    harness: Option<String>,
    model: Option<String>,
    model_tier: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    role: Option<String>,
    #[serde(default)]
    role_models: HashMap<String, RoleBinding>,
    #[serde(default)]
    orchestrator_team: OrchestratorTeam,
    #[serde(default)]
    dir_profiles: HashMap<String, String>,
    theme: Option<String>,
    freehand: Option<bool>,
    #[serde(default)]
    naked: Option<bool>,
    #[serde(default)]
    naked_archive: Option<bool>,
    #[serde(default)]
    show_hints: Option<bool>,
    #[serde(default)]
    auto_failover: Option<bool>,
    #[serde(default)]
    mouse_capture: Option<bool>,
    /// True only once the user has explicitly chosen a mouse-capture mode.
    /// Older builds persisted `mouse_capture: false` before capture was on by
    /// default; without this marker that stale value silently killed wheel
    /// scrolling. Missing marker means "stale, use the default".
    #[serde(default)]
    mouse_capture_explicit: bool,
    /// Persisted tool-authority posture: `reject`, `ask`, or `allow`.
    #[serde(default)]
    permission: Option<String>,
    thinking: Option<String>,
}

enum PersistTask {
    SavePrefs(PathBuf, String),
    AppendHistory(PathBuf, String),
}

fn persist_sender() -> &'static Sender<PersistTask> {
    static TX: OnceLock<Sender<PersistTask>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<PersistTask>();
        std::thread::spawn(move || {
            let pid = std::process::id();
            while let Ok(task) = rx.recv() {
                match task {
                    PersistTask::SavePrefs(path, json) => {
                        if let Some(parent) = path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        let tmp = path.with_extension(format!("json.tmp.{pid}"));
                        if std::fs::write(&tmp, json).is_ok() {
                            let _ = std::fs::rename(&tmp, &path);
                        }
                    }
                    PersistTask::AppendHistory(path, entry) => {
                        append_prompt_history_to(&path, &entry);
                    }
                }
            }
        });
        tx
    })
}

/// UTF-8-safe byte offset right after the last whitespace character in `trimmed`.
/// Avoids the classic `idx + 1` panic when `trimmed` contains multi-byte Unicode
/// whitespace (e.g. U+00A0 NBSP or U+3000 ideographic space).
fn prev_word_boundary(trimmed: &str) -> usize {
    trimmed
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map(|(idx, c)| idx + c.len_utf8())
        .unwrap_or(0)
}

impl TuiPrefs {
    fn path() -> Option<PathBuf> {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.trim().is_empty() {
                return Some(PathBuf::from(xdg).join("morpheus").join("prefs.json"));
            }
        }
        std::env::var("HOME")
            .ok()
            .filter(|h| !h.trim().is_empty())
            .map(|h| PathBuf::from(h).join(".config").join("morpheus").join("prefs.json"))
    }

    fn load() -> Self {
        Self::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    /// Mouse capture (wheel/touchpad scroll + clicks) is on unless explicitly
    /// turned off. Defaulting it off silently killed trackpad scrolling for
    /// anyone who had never run `/mouse on`; `/mouse off` remains the escape
    /// hatch for native terminal text selection.
    ///
    /// `mouse_capture: false` without `mouse_capture_explicit` is a stale value
    /// written by an older build, so it is ignored. Only an explicit `/mouse`
    /// (or settings) choice can disable capture.
    fn mouse_capture_enabled(&self) -> bool {
        if self.mouse_capture_explicit {
            self.mouse_capture.unwrap_or(true)
        } else {
            true
        }
    }

    fn save(&self) {
        if let Some(path) = Self::path() {
            if let Ok(json) = serde_json::to_string_pretty(self) {
                let _ = persist_sender().send(PersistTask::SavePrefs(path, json));
            }
        }
    }
}

#[derive(Debug, Clone)]
struct PastedBlock {
    tag: String,
    content: String,
}

#[derive(Debug, Clone)]
struct AttachedImage {
    tag: String,
    path: PathBuf,
    media_type: String,
    base64_data: String,
    bytes: usize,
}

impl AttachedImage {
    fn to_image_part(&self) -> ImagePart {
        ImagePart::new(&self.media_type, &self.base64_data)
    }
}

#[derive(Debug, Clone)]
struct QueuedPrompt {
    display: String,
    text: String,
    images: Vec<AttachedImage>,
}

const AUTH_HARNESSES: &[&str] = &[
    "agy", "claude", "codex", "pi", "opencode", "reasonix", "morpheus",
];

const PI_COMMON_PROVIDERS: &[&str] = &[
    "anthropic",
    "openai-codex",
    "google-gemini-cli",
    "openrouter",
    "openai",
    "google",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthStatusKind {
    Checking,
    SignedIn,
    QuotaExhausted,
    SignedOut,
    NotInstalled,
    ApiKeyReady,
    ApiKeyMissing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QuotaBucketInfo {
    group: String,
    remaining_pct: u8,
    reset_hint: Option<String>,
}

#[derive(Debug, Clone)]
struct HarnessAuthEntry {
    harness: String,
    display: String,
    installed: bool,
    status: AuthStatusKind,
    account: String,
    detail: String,
    quota_buckets: Vec<QuotaBucketInfo>,
    pi_providers: Vec<String>,
    can_login: bool,
    can_logout: bool,
    can_switch: bool,
}

impl HarnessAuthEntry {
    fn placeholder(harness: &str) -> Self {
        let installed = harness_is_available(harness);
        let (can_login, can_logout, can_switch) = match harness {
            "agy" | "claude" | "codex" | "pi" | "opencode" | "reasonix" => {
                (installed, installed, installed)
            }
            "morpheus" => (true, false, false),
            _ => (false, false, false),
        };
        Self {
            harness: harness.to_string(),
            display: theme::harness_display(harness).to_string(),
            installed,
            status: if installed {
                AuthStatusKind::Checking
            } else {
                AuthStatusKind::NotInstalled
            },
            account: if installed {
                "checking…".to_string()
            } else {
                "not installed".to_string()
            },
            detail: String::new(),
            quota_buckets: Vec::new(),
            pi_providers: Vec::new(),
            can_login,
            can_logout,
            can_switch,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthAction {
    Login,
    Logout,
    SwitchAccount,
    UseHarness,
    Refresh,
    CancelLogin,
    OpenLoginUrl,
    CopyLoginUrl,
    CopyDeviceCode,
}

const MORPHEUS_API_KEY_ENVS: &[(&str, &str)] = &[
    ("ANTHROPIC_API_KEY", "Anthropic"),
    ("OPENAI_API_KEY", "OpenAI"),
    ("DEEPSEEK_API_KEY", "DeepSeek"),
    ("GEMINI_API_KEY", "Gemini"),
    ("OPENROUTER_API_KEY", "OpenRouter"),
];

struct ApiKeyPrompt {
    env_idx: usize,
    value: String,
}

struct ActiveAuthLogin {
    harness: String,
    title: String,
    command_label: String,
    session: crate::pty_login::PtyLoginSession,
    reopen_auth_modal: bool,
    last_url: Option<String>,
    last_device_code: Option<String>,
}

struct AuthModal {
    selected: usize,
    pi_provider_idx: usize,
    busy_label: Option<String>,
    status_line: Option<(String, bool)>,
    active_login: Option<ActiveAuthLogin>,
    api_key_prompt: Option<ApiKeyPrompt>,
}

impl AuthModal {
    fn open_for(active_harness: &str) -> Self {
        let selected = AUTH_HARNESSES
            .iter()
            .position(|&h| h == active_harness)
            .unwrap_or(0);
        Self {
            selected,
            pi_provider_idx: 0,
            busy_label: None,
            status_line: None,
            active_login: None,
            api_key_prompt: None,
        }
    }
}

struct PendingForegroundAction {
    harness: String,
    title: String,
    banner: String,
    program: String,
    args: Vec<String>,
    reopen_auth_modal: bool,
}

enum AuthHubMsg {
    Entry(HarnessAuthEntry),
    ActionDone {
        harness: String,
        action: AuthAction,
        ok: bool,
        message: String,
        follow_up_login: Option<PendingForegroundAction>,
    },
}

struct AuthHub {
    entries: Vec<HarnessAuthEntry>,
    probing: bool,
    startup_notified: bool,
    tx: Sender<AuthHubMsg>,
    rx: Receiver<AuthHubMsg>,
}

impl AuthHub {
    fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let entries = AUTH_HARNESSES
            .iter()
            .map(|h| HarnessAuthEntry::placeholder(h))
            .collect();
        Self {
            entries,
            probing: false,
            startup_notified: false,
            tx,
            rx,
        }
    }

    fn entry(&self, harness: &str) -> Option<&HarnessAuthEntry> {
        self.entries.iter().find(|e| e.harness == harness)
    }

    fn probe_one(&mut self, harness: &str, provider: Option<String>, dir: PathBuf) {
        if let Some(slot) = self.entries.iter_mut().find(|e| e.harness == harness) {
            if slot.installed {
                slot.status = AuthStatusKind::Checking;
                slot.account = "checking…".into();
            }
        }
        self.probing = true;
        let tx = self.tx.clone();
        let h = harness.to_string();
        std::thread::spawn(move || {
            let entry = probe_harness_auth(&h, provider.as_deref(), &dir);
            let _ = tx.send(AuthHubMsg::Entry(entry));
        });
    }

    fn probe_all(&mut self, provider: Option<String>, dir: PathBuf) {
        for slot in &mut self.entries {
            slot.installed = harness_is_available(&slot.harness);
            if slot.installed {
                slot.status = AuthStatusKind::Checking;
                slot.account = "checking…".into();
            } else {
                slot.status = AuthStatusKind::NotInstalled;
                slot.account = "not installed".into();
                slot.detail.clear();
            }
        }
        self.probing = true;
        for &h in AUTH_HARNESSES {
            let tx = self.tx.clone();
            let harness = h.to_string();
            let prov = provider.clone();
            let cwd = dir.clone();
            std::thread::spawn(move || {
                let entry = probe_harness_auth(&harness, prov.as_deref(), &cwd);
                let _ = tx.send(AuthHubMsg::Entry(entry));
            });
        }
    }

    fn any_checking(&self) -> bool {
        self.entries
            .iter()
            .any(|e| e.status == AuthStatusKind::Checking)
    }
}

#[derive(Default)]
struct UiHitMap {
    composer_inner: Option<Rect>,
    slash_hints_area: Option<Rect>,
    slash_cmds: Vec<String>,
    modal_rect: Option<Rect>,
    modal_search_inner: Option<Rect>,
    modal_filter_pills: Vec<(Rect, Option<usize>)>,
    modal_list_area: Option<Rect>,
    modal_scroll_offset: usize,
    auth_action_buttons: Vec<(Rect, AuthAction)>,
    team_action_buttons: Vec<(Rect, TeamAction)>,
    orchestrator_strip_slots: Vec<(Rect, Option<TeamSlot>)>,
    top_bar_team_pill: Option<Rect>,
    top_bar_auth_pill: Option<Rect>,
}

const MAX_PROMPT_HISTORY: usize = 500;

fn prompt_history_path() -> Option<PathBuf> {
    TuiPrefs::path().and_then(|p| p.parent().map(|dir| dir.join("history.jsonl")))
}

fn load_prompt_history() -> Vec<String> {
    let Some(path) = prompt_history_path() else {
        return Vec::new();
    };
    load_prompt_history_from(&path)
}

fn load_prompt_history_from(path: &std::path::Path) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed = serde_json::from_str::<String>(trimmed).ok().unwrap_or_else(|| trimmed.to_string());
        if !parsed.trim().is_empty() && out.last().map(String::as_str) != Some(parsed.as_str()) {
            out.push(parsed);
        }
    }
    if out.len() > MAX_PROMPT_HISTORY {
        let excess = out.len() - MAX_PROMPT_HISTORY;
        out.drain(..excess);
    }
    out
}

fn append_prompt_history(entry: &str) {
    if entry.trim().is_empty() {
        return;
    }
    if let Some(path) = prompt_history_path() {
        let _ = persist_sender().send(PersistTask::AppendHistory(path, entry.to_string()));
    }
}

fn append_prompt_history_to(path: &std::path::Path, entry: &str) {
    use std::io::Write;
    if entry.trim().is_empty() {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(encoded) = serde_json::to_string(entry) else {
        return;
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{encoded}");
    }
}

struct MetaRefreshResult {
    gen: u64,
    profiles: Vec<RoleProfile>,
    max_fuel: Option<u64>,
    profile_freehand: Option<FreehandMode>,
    adapter_tier: Option<AdapterTier>,
    mark: Option<MarkState>,
    inspector: Option<InspectorSnapshot>,
}

struct TuiState {
    dir: PathBuf,
    state_dir: PathBuf,
    memory_profile: String,
    dir_profiles: HashMap<String, String>,
    host: String,
    tab: String,
    palette: TuiPalette,
    role: String,
    role_models: HashMap<String, RoleBinding>,
    orchestrator_team: OrchestratorTeam,
    harness: String,
    provider: Option<String>,
    base_url: Option<String>,
    freehand_override: Option<FreehandMode>,
    profile_freehand: FreehandMode,
    cached_profiles: Vec<RoleProfile>,
    model_catalog: ModelCatalog,
    inspector: InspectorSnapshot,
    meta_tx: Sender<MetaRefreshResult>,
    meta_rx: Receiver<MetaRefreshResult>,
    meta_gen: u64,
    naked_mode: bool,
    naked_archive: bool,
    show_hints: bool,
    auto_failover: bool,
    mouse_capture: bool,
    mouse_capture_explicit: bool,
    permission: PermissionPosture,
    failover_used_for_turn: bool,
    harness_commands: Vec<(String, String)>,
    thinking_level: Option<String>,
    dry_run: bool,
    show_inspector: bool,
    expand_tools: bool,
    history_view: HistoryViewMode,
    resumed_meta: Option<ResumedSessionMeta>,
    model_picker: Option<ModelPicker>,
    resume_picker: Option<ResumePicker>,
    tree_modal: Option<TreeModal>,
    settings_modal: Option<SettingsModal>,
    approval_modal: Option<ApprovalModal>,
    auth_modal: Option<AuthModal>,
    team_modal: Option<TeamModal>,
    auth_hub: AuthHub,
    branches: Vec<SavedBranch>,
    pending_foreground: Option<PendingForegroundAction>,
    hit_map: UiHitMap,
    session_index: SessionIndex,
    mcp_rx: Option<Receiver<McpProbeMsg>>,
    resumed_context: Option<String>,
    /// Handoff block taken for the in-flight turn; restored when nothing was
    /// actually dispatched (dry-run, refusal, error).
    pending_handoff: Option<String>,
    /// Skill queued for the next prompt (`(name, prompt block)`), and the copy
    /// taken for the in-flight turn.
    pending_skill: Option<(String, String)>,
    skill_for_turn: Option<(String, String)>,
    role_toast: Option<String>,
    toast_seen: Option<(String, Instant)>,
    /// First Ctrl+C with a non-empty draft warns instead of discarding it.
    quit_armed: bool,
    fuel: u64,
    max_fuel: u64,
    model: String,
    model_tier: ModelTier,
    adapter_tier: AdapterTier,
    mark: MarkState,
    entries: Vec<EntryKind>,
    /// Approximate raw bytes held in `entries`, used to bound in-memory history.
    transcript_bytes: usize,
    /// Turns dropped from `entries` (displayed as a single archive marker).
    archived_turns: usize,
    /// Rendered transcript lines. `None` means the entry was evicted from the
    /// cache and will be re-rendered on demand; `Some(vec![])` means it renders
    /// to nothing in the active view.
    rendered_entries: Vec<Option<Vec<Line<'static>>>>,
    /// Per-entry `(width, wrapped_rows_including_separator)` height cache for
    /// O(1) scroll height summation and viewport culling.
    rendered_entry_heights: Vec<(u16, usize)>,
    /// `(width, height, role, wrapped_rows)` of the title page. Its height is
    /// time-invariant, so a scrolled-away title page never needs the emblem
    /// projected again just to know how many rows to skip.
    welcome_rows_cache: Option<(u16, u16, String, usize)>,
    /// Whether the pentachoron emblem intersects the transcript viewport.
    /// Updated by `draw_transcript`; drives the idle animation so an
    /// off-screen pentachoron stops rendering (and ticking) entirely.
    emblem_visible: bool,
    queued_prompts: VecDeque<QueuedPrompt>,
    live_tools: Vec<ToolPill>,
    live_text: String,
    live_text_version: u64,
    cached_live_version: u64,
    /// Bytes of `live_text` (always ending at a `\n` boundary) already parsed
    /// into `cached_live_complete_lines`, plus the fenced-code state at that point.
    cached_live_bytes: usize,
    cached_live_in_code: bool,
    cached_live_complete_lines: Vec<Line<'static>>,
    /// Per-line wrapped heights of `cached_live_complete_lines` for `cached_live_width`.
    cached_live_complete_heights: Vec<usize>,
    cached_live_complete_rows: usize,
    cached_live_width: u16,
    /// Rendered trailing incomplete line (after the last `\n`), if any.
    cached_live_tail_line: Option<Line<'static>>,
    live_thought: String,
    live_thought_version: u64,
    cached_thought_key: (u64, usize),
    cached_thought_tail: Vec<String>,
    live_thought_chars: usize,
    live_stream_chars: usize,
    live_steps: usize,
    live_last_event_at: Option<Instant>,
    live_phase_thought: bool,
    live_status: Option<String>,
    warm_acp: Arc<Mutex<Option<WarmAcp>>>,
    warm_acp_gen: Arc<AtomicU64>,
    active_cancel: Arc<Mutex<Option<ActiveCancel>>>,
    cli_session: Arc<Mutex<Option<(String, String)>>>,
    next_turn_id: u64,
    input: String,
    /// Highlighted row in the live slash-command palette. Reset whenever the
    /// composer query changes; the palette wraps Up/Down over every match.
    slash_selection: usize,
    cursor: usize,
    composer_scroll: usize,
    composer_wrap_width: usize,
    desired_col: Option<usize>,
    pasted_blocks: Vec<PastedBlock>,
    next_paste_id: usize,
    attached_images: Vec<AttachedImage>,
    next_image_id: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
    history_draft: Option<String>,
    history_nav_pure: bool,
    last_prompt: Option<String>,
    last_prompt_images: Vec<AttachedImage>,
    scroll: usize,
    auto_scroll: bool,
    last_max_scroll: usize,
    busy_since: Option<Instant>,
    started_at: Instant,
    worker_rx: Option<Receiver<WorkerMsg>>,
    tick: usize,
    should_quit: bool,
    should_suspend: bool,
}

/// Whether appending `entry` should re-engage follow mode. Only the user's own
/// prompt jumps to the bottom; assistant text, tool results, and system notices
/// must leave a reader's viewport where they put it.
fn follows_new_entry(auto_scroll: bool, is_user_prompt: bool) -> bool {
    auto_scroll || is_user_prompt
}

/// Cycle REJECT -> ASK -> ALLOW -> REJECT for `/permission` and settings.
fn next_permission(posture: PermissionPosture) -> PermissionPosture {
    match posture {
        PermissionPosture::Reject => PermissionPosture::Ask,
        PermissionPosture::Ask => PermissionPosture::Allow,
        PermissionPosture::Allow => PermissionPosture::Reject,
    }
}

/// Whether a `session/request_permission` must block for the operator.
///
/// `Ask` surfaces every request. `Allow` is YOLO for *tool approvals*, but an
/// `ask` question is the agent asking the human to decide; auto-selecting the
/// first option would fabricate an answer and cancelling would hide the
/// question. Questions therefore still surface a card under `Allow`.
fn permission_needs_operator(posture: PermissionPosture, request: &AcpPermissionRequest) -> bool {
    match posture {
        PermissionPosture::Ask => true,
        PermissionPosture::Allow => request.is_question(),
        PermissionPosture::Reject => false,
    }
}

/// Build the documented `acp` argv for a harness under a permission posture.
fn acp_command_args(harness: &str, posture: PermissionPosture) -> Vec<String> {
    if let Some((_, args)) = acp_command_for(harness, posture) {
        return args;
    }
    let mut args = vec!["acp".to_string()];
    args.extend(acp_permission_args_for(harness, posture));
    args
}

impl TuiState {
    fn new(
        app: &App,
        engine: &MorpheusEngine,
        role: Option<String>,
        harness: Option<String>,
        provider: Option<String>,
        base_url: Option<String>,
    ) -> Result<Self, CliError> {
        let prefs = TuiPrefs::load();

        let requested_theme = app
            .tui_theme_name
            .as_deref()
            .or(prefs.theme.as_deref());
        let palette = TuiPalette::resolve(&app.dir, requested_theme)
            .unwrap_or_else(|_| TuiPalette::morpheus());

        // Default interactive TUI role is `free` (full access, zero friction);
        // `Tab` cycles through stricter roles (`orchestrator`, `implementer`, `reviewer`).
        let default_role = engine
            .profiles()
            .iter()
            .find(|profile| profile.role == "free")
            .or_else(|| engine.profiles().first())
            .map(|p| p.role.clone())
            .unwrap_or_else(|| "free".to_string());
        let role = role
            .or_else(|| {
                prefs
                    .role
                    .clone()
                    .filter(|r| engine.profile(r).is_ok())
            })
            .unwrap_or(default_role);
        let profile = engine.profile(&role)?.clone();

        let resolved_harness = harness
            .or_else(|| {
                prefs
                    .harness
                    .clone()
                    .filter(|h| adapter_for(h).is_ok())
            })
            .unwrap_or_else(|| profile.harness.clone());
        let spec = adapter_for(&resolved_harness)?;
        let mark = engine.latest_mark_state()?;

        let same_saved_harness = prefs
            .harness
            .as_deref()
            .and_then(|h| adapter_for(h).ok())
            .map(|s| s.name)
            == Some(spec.name);
        let provider = provider.or_else(|| {
            if same_saved_harness {
                prefs.provider.clone()
            } else {
                None
            }
        });
        let discovery_home = std::env::var_os("HOME").map(PathBuf::from);
        let (model, model_tier) = if let Some(saved_model) = prefs.model.clone().filter(|_| same_saved_harness) {
            let tier = match prefs.model_tier.as_deref() {
                Some("lower") => ModelTier::Lower,
                Some("frontier") => ModelTier::Frontier,
                _ => morpheus_runtime::models::resolve_model_tier(&saved_model, Some(&app.dir)),
            };
            (saved_model, tier)
        } else if let Some(discovered) = default_model_with(
            spec.name,
            Some(&app.dir),
            discovery_home.as_deref(),
            false,
        ) {
            (discovered.id, discovered.tier)
        } else {
            let tier = profile.model_tier();
            (profile.model.clone(), tier)
        };
        let freehand_override = prefs.freehand.map(|on| {
            if on {
                FreehandMode::On
            } else {
                FreehandMode::Off
            }
        });
        let naked_mode = prefs.naked.unwrap_or(false);
        let naked_archive = prefs.naked_archive.unwrap_or(false);
        let show_hints = prefs.show_hints.unwrap_or(true);
        let auto_failover = prefs.auto_failover.unwrap_or(false);
        let mouse_capture = prefs.mouse_capture_enabled();
        let mouse_capture_explicit = prefs.mouse_capture_explicit;
        let permission = app
            .permission
            .or_else(|| {
                prefs
                    .permission
                    .as_deref()
                    .and_then(PermissionPosture::parse)
            })
            .unwrap_or_default();
        let harness_commands = discover_harness_commands(&app.dir, spec.name);
        let thinking_level = prefs.thinking.clone();
        let host = crate::sanitize_segment(&crate::host_name(), "local");
        let dir_profiles = prefs.dir_profiles.clone();
        let (memory_profile, state_dir) = resolve_tui_profile_state_dir(&app.dir, &prefs);
        let session_index = SessionIndex::start(&state_dir, &host);
        let model_catalog = ModelCatalog::start(&app.dir);
        let cached_profiles = engine.profiles().to_vec();
        let profile_freehand = profile
            .policy_axes()
            .map(|a| a.freehand)
            .unwrap_or(FreehandMode::Off);
        let role_models = prefs.role_models.clone();
        let orchestrator_team = prefs.orchestrator_team.clone();
        let (meta_tx, meta_rx) = mpsc::channel();
        let mut state = Self {
            dir: app.dir.clone(),
            state_dir,
            memory_profile,
            dir_profiles,
            host,
            tab: crate::sanitize_segment(&app.tab, "main"),
            palette,
            role,
            role_models,
            orchestrator_team,
            harness: spec.name.to_string(),
            provider,
            base_url,
            freehand_override,
            profile_freehand,
            cached_profiles,
            model_catalog,
            inspector: InspectorSnapshot::default(),
            meta_tx,
            meta_rx,
            meta_gen: 0,
            naked_mode,
            naked_archive,
            show_hints,
            auto_failover,
            mouse_capture,
            mouse_capture_explicit,
            permission,
            failover_used_for_turn: false,
            harness_commands,
            thinking_level,
            dry_run: false,
            show_inspector: false,
            expand_tools: false,
            history_view: HistoryViewMode::Full,
            resumed_meta: None,
            model_picker: None,
            resume_picker: None,
            tree_modal: None,
            settings_modal: None,
            approval_modal: None,
            auth_modal: None,
            team_modal: None,
            auth_hub: AuthHub::new(),
            branches: Vec::new(),
            pending_foreground: None,
            hit_map: UiHitMap::default(),
            session_index,
            mcp_rx: None,
            resumed_context: None,
            pending_handoff: None,
            pending_skill: None,
            skill_for_turn: None,
            role_toast: None,
            toast_seen: None,
            quit_armed: false,
            fuel: profile.max_fuel,
            max_fuel: profile.max_fuel,
            model,
            model_tier,
            adapter_tier: spec.tier,
            mark,
            entries: Vec::new(),
            transcript_bytes: 0,
            archived_turns: 0,
            rendered_entries: Vec::new(),
            rendered_entry_heights: Vec::new(),
            welcome_rows_cache: None,
            emblem_visible: true,
            queued_prompts: VecDeque::new(),
            live_tools: Vec::new(),
            live_text: String::new(),
            live_text_version: 0,
            cached_live_version: 0,
            cached_live_bytes: 0,
            cached_live_in_code: false,
            cached_live_complete_lines: Vec::new(),
            cached_live_complete_heights: Vec::new(),
            cached_live_complete_rows: 0,
            cached_live_width: 0,
            cached_live_tail_line: None,
            live_thought: String::new(),
            live_thought_version: 0,
            cached_thought_key: (0, 0),
            cached_thought_tail: Vec::new(),
            live_thought_chars: 0,
            live_stream_chars: 0,
            live_steps: 0,
            live_last_event_at: None,
            live_phase_thought: false,
            live_status: None,
            warm_acp: Arc::new(Mutex::new(None)),
            warm_acp_gen: Arc::new(AtomicU64::new(0)),
            active_cancel: Arc::new(Mutex::new(None)),
            cli_session: Arc::new(Mutex::new(None)),
            next_turn_id: 0,
            input: String::new(),
            slash_selection: 0,
            cursor: 0,
            composer_scroll: 0,
            composer_wrap_width: 76,
            desired_col: None,
            pasted_blocks: Vec::new(),
            next_paste_id: 1,
            attached_images: Vec::new(),
            next_image_id: 1,
            history: load_prompt_history(),
            history_idx: None,
            history_draft: None,
            history_nav_pure: false,
            last_prompt: None,
            last_prompt_images: Vec::new(),
            scroll: 0,
            auto_scroll: true,
            last_max_scroll: 0,
            busy_since: None,
            started_at: Instant::now(),
            worker_rx: None,
            tick: 0,
            should_quit: false,
            should_suspend: false,
        };
        state.auth_hub.probe_one(
            &state.harness.clone(),
            state.provider.clone(),
            state.dir.clone(),
        );
        // Bring the tab's persisted conversation back into the viewport on
        // launch, so `/tree` shows the same history the transcript already has
        // instead of starting at the launch point.
        state.restore_tab_history();
        if state.harness != "agy" {
            state.prewarm_acp();
        }
        Ok(state)
    }

    fn open_engine(&self) -> Result<MorpheusEngine, CliError> {        Ok(MorpheusEngine::open_with_profile(
            &self.dir,
            &self.state_dir,
            &self.memory_profile,
            &self.host,
            &self.tab,
        )?)
    }

    fn effective_freehand(&self) -> FreehandMode {
        self.freehand_override.unwrap_or(self.profile_freehand)
    }

    fn current_binding(&self) -> RoleBinding {
        RoleBinding {
            harness: self.harness.clone(),
            model: self.model.clone(),
            model_tier: theme::model_tier_label(self.model_tier).to_string(),
            provider: self.provider.clone(),
        }
    }

    fn apply_role_binding(&mut self, binding: &RoleBinding) {
        if let Ok(spec) = adapter_for(&binding.harness) {
            let changed = self.harness != spec.name || self.model != binding.model;
            self.harness = spec.name.to_string();
            self.adapter_tier = spec.tier;
            self.model = binding.model.clone();
            self.model_tier = match binding.model_tier.as_str() {
                "lower" => ModelTier::Lower,
                "frontier" => ModelTier::Frontier,
                _ => morpheus_runtime::models::resolve_model_tier(&binding.model, Some(&self.dir)),
            };
            if binding.provider.is_some() {
                self.provider = binding.provider.clone();
            }
            if changed {
                self.reset_cli_session();
                self.refresh_harness_commands();
                self.prewarm_acp();
            }
        }
    }

    /// Apply the role profile's default harness/model when the user has not
    /// bound that role to a specific model. This is what makes `orchestrator`
    /// switch to the built-in `morpheus` harness (and therefore expose the
    /// `dispatch` tool) instead of silently inheriting the previous role.
    fn apply_profile_default(&mut self, profile: &RoleProfile) {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let picked =
            default_model_with(&profile.harness, Some(&self.dir), home.as_deref(), false);
        let model = picked
            .as_ref()
            .map(|model| model.id.clone())
            .unwrap_or_else(|| profile.model.clone());
        let model_tier = picked
            .as_ref()
            .map(|model| theme::model_tier_label(model.tier).to_string())
            .unwrap_or_else(|| match profile.model_tier() {
                ModelTier::Lower => "lower".into(),
                ModelTier::Frontier => "frontier".into(),
            });
        let provider = picked
            .and_then(|model| model.provider)
            .or_else(|| (!profile.provider.trim().is_empty()).then(|| profile.provider.clone()));
        let binding = RoleBinding {
            harness: profile.harness.clone(),
            model,
            model_tier,
            provider,
        };
        self.apply_role_binding(&binding);
    }

    fn record_current_role_binding(&mut self) {
        // Saves the active harness/model for the current role only; never
        // mutates `orchestrator_team` when working in another role.
        let binding = self.current_binding();
        self.role_models.insert(self.role.clone(), binding);
    }

    fn cycle_role(&mut self) {
        // Order interactive roles cleanly: free -> orchestrator -> implementer -> reviewer
        const ORDER: &[&str] = &["free", "orchestrator", "implementer", "reviewer"];
        let mut profiles: Vec<RoleProfile> = self
            .cached_profiles
            .iter()
            .filter(|p| p.role != "verifier")
            .cloned()
            .collect();
        profiles.sort_by_key(|p| {
            ORDER
                .iter()
                .position(|&name| name == p.role)
                .unwrap_or(ORDER.len())
        });
        if profiles.is_empty() {
            return;
        }
        let cur_idx = profiles
            .iter()
            .position(|p| p.role == self.role)
            .unwrap_or(0);
        let next = &profiles[(cur_idx + 1) % profiles.len()];
        self.role = next.role.clone();
        self.max_fuel = next.max_fuel;
        self.fuel = next.max_fuel;
        self.profile_freehand = next
            .policy_axes()
            .map(|a| a.freehand)
            .unwrap_or(FreehandMode::Off);
        // Restore this role's independent binding (if configured) without
        // touching `orchestrator_team` or any other role's binding. With no
        // saved binding, fall back to the profile's declared harness/model so
        // e.g. the orchestrator actually lands on the built-in `morpheus`
        // harness (and its `dispatch` tool).
        let binding = if self.role == "orchestrator" {
            self.orchestrator_team
                .supervisor
                .clone()
                .or_else(|| self.role_models.get("orchestrator").cloned())
        } else {
            self.role_models.get(&self.role).cloned()
        };
        if let Some(binding) = binding {
            self.apply_role_binding(&binding);
        } else {
            self.apply_profile_default(next);
        }
        self.save_prefs();
        if self.show_inspector {
            self.refresh_meta();
        }
        let tools = next.effective_toolset_names().join(", ");
        let bar = if next.barricade { " · barricaded" } else { "" };
        if self.role == "orchestrator" {
            // Clear any prior toast so the persistent, clickable orchestrator
            // team strip (with live sup/imp/rev slots and Ctrl+G shortcut)
            // appears immediately above the composer.
            self.role_toast = None;
        } else {
            self.role_toast = Some(format!(
                "{} · {}  [tools: {tools} · fuel {}{bar}]",
                self.role,
                role_description(&self.role),
                self.max_fuel
            ));
        }
    }

    fn refresh_meta(&mut self) {
        self.meta_gen = self.meta_gen.wrapping_add(1);
        let gen = self.meta_gen;
        let tx = self.meta_tx.clone();
        let dir = self.dir.clone();
        let state_dir = self.state_dir.clone();
        let memory_profile = self.memory_profile.clone();
        let host = self.host.clone();
        let tab = self.tab.clone();
        let role = self.role.clone();
        let harness = self.harness.clone();
        let model_tier = self.model_tier;
        let show_inspector = self.show_inspector;
        let model_catalog = self.model_catalog.clone();
        std::thread::spawn(move || {
            let Ok(engine) =
                MorpheusEngine::open_with_profile(&dir, &state_dir, &memory_profile, &host, &tab)
            else {
                return;
            };
            let profiles = engine.profiles().to_vec();
            let mut max_fuel = None;
            let mut profile_freehand = None;
            let mut snap = InspectorSnapshot::default();
            if let Ok(profile) = engine.profile(&role) {
                max_fuel = Some(profile.max_fuel);
                let axes = profile.policy_axes().ok();
                profile_freehand = axes.as_ref().map(|a| a.freehand);
                snap.axes = axes;
                snap.barricade = profile.barricade;
                snap.grant = workspace_mask(&profile.workspaces).ok().and_then(|wm| {
                    engine
                        .grant_for_role(engine.operator_grant(), &role, model_tier, wm)
                        .ok()
                });
            }
            let adapter_tier = adapter_for(&harness).ok().map(|spec| spec.tier);
            let mark = engine.latest_mark_state().ok();
            let inspector = if show_inspector {
                match engine.ledger().verify_chain_with_recent(6) {
                    Ok((report, recent)) => {
                        snap.chain_ok = report.verified;
                        snap.row_count = report.rows as usize;
                        snap.recent_rows = recent;
                    }
                    Err(_) => {
                        snap.chain_ok = false;
                        let rows = engine.ledger().rows().unwrap_or_default();
                        snap.row_count = rows.len();
                        snap.recent_rows = rows
                            .iter()
                            .rev()
                            .take(6)
                            .map(|r| (r.seq, r.kind))
                            .collect();
                    }
                }
                snap.models = model_catalog.models_for_harness(&harness);
                snap.workspace_trusted = morpheus_runtime::is_workspace_trusted(&dir);
                snap.git_branch = morpheus_runtime::git_branch_label(&dir);
                snap.instructions = morpheus_runtime::discover_project_instructions(&dir)
                    .into_iter()
                    .map(|f| format!("{} ({} B)", f.relative_path, f.bytes))
                    .collect();
                Some(snap)
            } else {
                None
            };
            let _ = tx.send(MetaRefreshResult {
                gen,
                profiles,
                max_fuel,
                profile_freehand,
                adapter_tier,
                mark,
                inspector,
            });
        });
    }

    fn poll_meta(&mut self) -> bool {
        let mut latest: Option<MetaRefreshResult> = None;
        while let Ok(res) = self.meta_rx.try_recv() {
            if res.gen == self.meta_gen {
                latest = Some(res);
            }
        }
        let Some(res) = latest else {
            return false;
        };
        self.cached_profiles = res.profiles;
        if let Some(max_fuel) = res.max_fuel {
            self.max_fuel = max_fuel;
            if self.fuel > self.max_fuel {
                self.fuel = self.max_fuel;
            }
        }
        if let Some(fh) = res.profile_freehand {
            self.profile_freehand = fh;
        }
        if let Some(tier) = res.adapter_tier {
            self.adapter_tier = tier;
        }
        if let Some(mark) = res.mark {
            self.mark = mark;
        }
        if let Some(inspector) = res.inspector {
            self.inspector = inspector;
        }
        true
    }

    /// Clear any warm ACP session without ever blocking the UI thread on
    /// `warm_acp.lock()` or `AcpSession::drop` (`child.kill()` + `wait()`).
    fn reset_warm_acp(&self) {
        self.warm_acp_gen.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut guard) = self.warm_acp.try_lock() {
            if let Some(old) = guard.take() {
                std::thread::spawn(move || drop(old));
            }
            return;
        }
        let warm_acp = Arc::clone(&self.warm_acp);
        let gen_ref = Arc::clone(&self.warm_acp_gen);
        let expected_gen = gen_ref.load(Ordering::Acquire);
        std::thread::spawn(move || {
            if let Ok(mut guard) = warm_acp.lock() {
                if gen_ref.load(Ordering::Acquire) == expected_gen {
                    guard.take();
                }
            }
        });
    }

    fn is_busy(&self) -> bool {
        self.worker_rx.is_some()
    }

    fn push_entry(&mut self, entry: EntryKind) {
        let mut rendered = Vec::new();
        render_entry(
            &mut rendered,
            &entry,
            &self.palette,
            self.expand_tools,
            self.history_view,
        );
        // Only the user's own prompt re-engages follow mode. Assistant text,
        // tool results, and system notices must never steal the viewport while
        // the user is reading earlier turns during a running turn.
        let is_user_prompt = matches!(&entry, EntryKind::User { .. });
        self.rendered_entries.push(Some(rendered));
        self.rendered_entry_heights.push((0, 0));
        self.transcript_bytes = self.transcript_bytes.saturating_add(entry_size(&entry));
        self.entries.push(entry);
        self.trim_render_cache(None);
        self.auto_scroll = follows_new_entry(self.auto_scroll, is_user_prompt);
        self.compact_transcript_if_needed();
    }

    /// Bound in-memory history. Only runs while the user is following the
    /// bottom, so a reader scrolled up never has content yanked away. Dropped
    /// turns collapse into one marker; the full transcript remains on disk.
    fn compact_transcript_if_needed(&mut self) {
        if !self.auto_scroll
            || (self.entries.len() <= MAX_TRANSCRIPT_ENTRIES
                && self.transcript_bytes <= MAX_TRANSCRIPT_BYTES)
        {
            return;
        }
        let marker_present = self.archived_turns > 0;
        let start = usize::from(marker_present);
        let mut cut = start;
        let mut remaining_bytes = self.transcript_bytes;
        while cut + 1 < self.entries.len()
            && (self.entries.len() - cut > COMPACT_TRANSCRIPT_ENTRIES
                || remaining_bytes > COMPACT_TRANSCRIPT_BYTES)
        {
            remaining_bytes = remaining_bytes.saturating_sub(entry_size(&self.entries[cut]));
            cut += 1;
        }
        if cut <= start {
            return;
        }
        let dropped = cut - start;
        self.entries.drain(start..cut);
        self.rendered_entries.drain(start..cut);
        self.rendered_entry_heights.drain(start..cut);
        self.transcript_bytes = self.entries.iter().map(entry_size).sum();
        self.archived_turns = self.archived_turns.saturating_add(dropped);

        let marker = EntryKind::System {
            title: "history archived".into(),
            body: format!(
                "{} earlier turns released from memory\nthe saved transcript is still available through /resume",
                self.archived_turns
            ),
            tone: SystemTone::Accent,
        };
        self.transcript_bytes = self.transcript_bytes.saturating_add(entry_size(&marker));
        if marker_present {
            self.entries[0] = marker;
            self.rendered_entries[0] = None;
            self.rendered_entry_heights[0] = (0, 0);
        } else {
            self.entries.insert(0, marker);
            self.rendered_entries.insert(0, None);
            self.rendered_entry_heights.insert(0, (0, 0));
        }
    }

    /// Drop rendered lines for entries far from the viewport (and older than
    /// the tail window). Heights stay cached, so scrolling math is unchanged;
    /// an evicted entry is re-rendered only if it re-enters the viewport.
    fn trim_render_cache(&mut self, focus: Option<(usize, usize)>) {
        const KEEP_RECENT_ENTRIES: usize = 200;
        const KEEP_AROUND_VIEWPORT: usize = 40;
        let len = self.rendered_entries.len();
        if len == 0 {
            return;
        }
        let recent_from = len.saturating_sub(KEEP_RECENT_ENTRIES);
        let focus_range = focus.map(|(first, last)| {
            (
                first.saturating_sub(KEEP_AROUND_VIEWPORT),
                last.saturating_add(KEEP_AROUND_VIEWPORT).min(len),
            )
        });
        for (index, rendered) in self.rendered_entries.iter_mut().enumerate() {
            let keep = index >= recent_from
                || focus_range
                    .as_ref()
                    .is_some_and(|(from, to)| *from <= index && index < *to);
            if !keep {
                *rendered = None;
            }
        }
    }

    fn rebuild_rendered_entries(&mut self) {
        self.transcript_bytes = self.entries.iter().map(entry_size).sum();
        self.rendered_entries.clear();
        self.rendered_entry_heights.clear();
        const KEEP_RECENT_ENTRIES: usize = 200;
        let recent_from = self.entries.len().saturating_sub(KEEP_RECENT_ENTRIES);
        for (index, entry) in self.entries.iter().enumerate() {
            // Only the tail is eager-rendered. Older entries keep a `None`
            // slot and are rendered on demand (or measured once for scroll
            // height) instead of duplicating the whole transcript in RAM.
            let rendered = if index >= recent_from {
                let mut lines = Vec::new();
                render_entry(
                    &mut lines,
                    entry,
                    &self.palette,
                    self.expand_tools,
                    self.history_view,
                );
                Some(lines)
            } else {
                None
            };
            self.rendered_entries.push(rendered);
            self.rendered_entry_heights.push((0, 0));
        }
        self.invalidate_live_cache();
        self.live_text_version = self.live_text_version.wrapping_add(1);
    }

    fn invalidate_live_cache(&mut self) {
        self.cached_live_bytes = 0;
        self.cached_live_in_code = false;
        self.cached_live_complete_lines.clear();
        self.cached_live_complete_heights.clear();
        self.cached_live_complete_rows = 0;
        self.cached_live_width = 0;
        self.cached_live_tail_line = None;
    }

    fn toggle_history_view(&mut self, target: Option<HistoryViewMode>) {
        let next = target.unwrap_or(match self.history_view {
            HistoryViewMode::Full => HistoryViewMode::AgentContext,
            HistoryViewMode::AgentContext => HistoryViewMode::Full,
        });
        self.history_view = next;
        self.rebuild_rendered_entries();
        self.auto_scroll = true;
        self.role_toast = Some(match next {
            HistoryViewMode::Full => {
                if let Some(meta) = &self.resumed_meta {
                    format!(
                        "view: full conversation ({} turns · {} tools) · Ctrl+T agent context",
                        meta.turns, meta.tools
                    )
                } else {
                    "view: full conversation · Ctrl+T agent context".into()
                }
            }
            HistoryViewMode::AgentContext => {
                "view: agent wire context (hiding display-only history) · Ctrl+T full conversation"
                    .into()
            }
        });
    }

    fn mark_resumed_handoff_delivered(&mut self) {
        let mut changed = false;
        if let Some(meta) = &mut self.resumed_meta {
            if !meta.delivered {
                meta.delivered = true;
                changed = true;
            }
        }
        for entry in &mut self.entries {
            if let EntryKind::ContextBoundary { delivered, .. } = entry {
                if !*delivered {
                    *delivered = true;
                    changed = true;
                }
            }
        }
        if changed {
            self.rebuild_rendered_entries();
        }
    }

    fn clear_entries(&mut self) {
        self.entries.clear();
        self.transcript_bytes = 0;
        self.archived_turns = 0;
        self.rendered_entries.clear();
        self.rendered_entry_heights.clear();
        self.resumed_meta = None;
        self.history_view = HistoryViewMode::Full;
        self.scroll = 0;
        self.last_max_scroll = 0;
        self.auto_scroll = true;
    }

    /// Clear every pending resume/swap artifact when the session scope changes.
    fn reset_pending_session_context(&mut self) {
        self.resumed_context = None;
        self.pending_handoff = None;
        self.pending_skill = None;
        self.skill_for_turn = None;
        self.last_prompt = None;
        self.last_prompt_images.clear();
        self.queued_prompts.clear();
    }

    fn restore_pending_handoff(&mut self) {
        if let Some(context) = self.pending_handoff.take() {
            self.resumed_context = Some(context);
        }
        if let Some(skill) = self.skill_for_turn.take() {
            self.pending_skill = Some(skill);
        }
    }

    fn reset_live_stream(&mut self) {
        self.live_text.clear();
        self.live_text_version = self.live_text_version.wrapping_add(1);
        self.invalidate_live_cache();
        self.cached_live_version = self.live_text_version;
        self.live_thought.clear();
        self.live_thought_version = self.live_thought_version.wrapping_add(1);
        self.cached_thought_key = (self.live_thought_version, 0);
        self.cached_thought_tail.clear();
        self.live_thought_chars = 0;
        self.live_stream_chars = 0;
        self.live_steps = 0;
        self.live_last_event_at = None;
        self.live_phase_thought = false;
    }

    /// Cancel the in-flight worker turn cleanly: sends ACP `session/cancel`
    /// (with an async fallback terminate if the process refuses to release the
    /// warm session lock), kills any active shell child, preserves partial
    /// streamed text/tools, and clears the busy state immediately.
    fn cancel_active_turn(&mut self, preserve_partial: bool, reason: &str) {
        // Drop the card first: the worker's reply channel closes and its
        // resolver answers `cancelled` instead of blocking forever.
        self.approval_modal = None;
        let elapsed = self
            .busy_since
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        let partial_text = std::mem::take(&mut self.live_text);
        let mut partial_tools = std::mem::take(&mut self.live_tools);
        for t in &mut partial_tools {
            if t.running {
                t.running = false;
                t.duration_ms = t.started_at.map(|s| s.elapsed().as_millis() as u64);
            }
        }
        if preserve_partial && (!partial_text.trim().is_empty() || !partial_tools.is_empty()) {
            self.push_entry(EntryKind::Assistant {
                harness: self.harness.clone(),
                text: partial_text,
                tools: partial_tools,
                footer: format!("{reason} · {elapsed:.1}s"),
            });
        }

        if let Some(cancel) = self.active_cancel.lock().ok().and_then(|mut g| g.take()) {
            match cancel {
                ActiveCancel::Acp { handle, token } => {
                    token.mark_cancelled();
                    handle.cancel();
                    // Only force-terminate if *this* turn is still running. The
                    // warm ACP child is shared across turns, so a blind
                    // `warm_acp` try-lock check here could kill a replacement
                    // turn that legitimately acquired the session after this
                    // one finished its cancel — the "force-send closed the
                    // adapter" failure. `done` is set by the turn itself.
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(450));
                        if !token.is_done() {
                            handle.terminate();
                        }
                    });
                }
                ActiveCancel::Pid { pid, token } => {
                    token.mark_cancelled();
                    #[cfg(unix)]
                    if !token.is_done() {
                        let _ = Command::new("kill")
                            .args(["-TERM", &pid.to_string()])
                            .stdin(Stdio::null())
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                    }
                }
            }
        }

        self.worker_rx = None;
        self.busy_since = None;
        self.live_status = None;
        self.reset_live_stream();
    }

    /// Interrupt any active turn and immediately dispatch either the current
    /// composer text or the front queued prompt.
    fn force_send(&mut self) {
        let raw_display = self.input.trim().to_string();
        if !raw_display.is_empty() || !self.attached_images.is_empty() {
            let raw = self.expand_pasted_blocks(raw_display.clone());
            let (clean_prompt, images) = self.extract_attached_images(raw.clone());
            self.record_history(&raw_display, true);
            self.input.clear();
            self.cursor = 0;
            self.composer_scroll = 0;
            self.desired_col = None;

            if self.is_busy() {
                self.cancel_active_turn(true, "steered");
                self.role_toast = Some("interrupted active turn · force-sent message".into());
            }
            self.failover_used_for_turn = false;
            self.dispatch_prompt_with_images(raw_display, clean_prompt, images);
            return;
        }

        if let Some(queued) = self.queued_prompts.pop_front() {
            if self.is_busy() {
                self.cancel_active_turn(true, "force-sent queued");
            }
            self.role_toast = Some("interrupted active turn · force-sent queued message".into());
            self.failover_used_for_turn = false;
            self.dispatch_prompt_with_images(queued.display, queued.text, queued.images);
            return;
        }

        self.role_toast = Some(
            "nothing to force-send · type a message and press Ctrl+S or Alt+Enter".into(),
        );
    }

    fn push_system(&mut self, title: impl Into<String>, body: impl Into<String>, tone: SystemTone) {
        self.push_entry(EntryKind::System {
            title: title.into(),
            body: body.into(),
            tone,
        });
    }

    fn insert_str(&mut self, s: &str) {
        self.role_toast = None;
        self.desired_col = None;
        self.history_idx = None;
        self.history_nav_pure = false;
        self.slash_selection = 0;
        self.input.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    fn handle_paste(&mut self, raw: String) {
        let raw = raw.replace('\t', "    ");
        let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
        if let Some(paths) = extract_pasted_image_paths(&normalized, &self.dir) {
            let mut attached_any = false;
            let mut last_err = None;
            for path in paths {
                match self.attach_image_from_path(&path) {
                    Ok(()) => attached_any = true,
                    Err(err) => last_err = Some(err),
                }
            }
            if attached_any {
                return;
            }
            if let Some(err) = last_err {
                self.role_toast = Some(err);
                return;
            }
        }
        let line_count = normalized.lines().count();
        if line_count > 10 || normalized.chars().count() > 600 {
            let id = self.next_paste_id;
            self.next_paste_id += 1;
            let tag = format!("[pasted text #{id} · {line_count} lines]");
            self.pasted_blocks.push(PastedBlock {
                tag: tag.clone(),
                content: normalized,
            });
            self.insert_str(&tag);
        } else {
            self.insert_str(&normalized);
        }
    }

    fn paste_from_clipboard(&mut self) {
        match read_clipboard_image() {
            Ok(Some((media_type, bytes))) => {
                match persist_clipboard_image(&self.state_dir, &media_type, &bytes) {
                    Ok(path) => {
                        self.attach_image_bytes(media_type, bytes, path);
                    }
                    Err(err) => {
                        self.role_toast = Some(format!("clipboard image error: {err}"));
                    }
                }
                return;
            }
            Ok(None) => {}
            Err(err) => {
                if let Some(text) = read_clipboard_text() {
                    if !text.is_empty() {
                        self.handle_paste(text);
                        return;
                    }
                }
                self.role_toast = Some(err);
                return;
            }
        }

        if let Some(text) = read_clipboard_text() {
            if !text.is_empty() {
                self.handle_paste(text);
                return;
            }
        }
        self.role_toast = Some("clipboard is empty (copy an image or text, or drag an image file)".into());
    }

    fn attach_image_bytes(&mut self, media_type: String, bytes: Vec<u8>, path: PathBuf) {
        let id = self.next_image_id;
        self.next_image_id += 1;
        let ext = image_extension_for_mime(&media_type);
        let size_label = format_image_bytes(bytes.len());
        let tag = format!("[image #{id} · {ext} · {size_label}]");
        let base64_data = encode_base64(&bytes);
        let byte_len = bytes.len();
        self.attached_images.push(AttachedImage {
            tag: tag.clone(),
            path,
            media_type,
            base64_data,
            bytes: byte_len,
        });
        let needs_leading_space = self.cursor > 0
            && self.input[..self.cursor]
                .chars()
                .last()
                .is_some_and(|c| !c.is_whitespace());
        if needs_leading_space {
            self.insert_str(" ");
        }
        self.insert_str(&tag);
        self.insert_str(" ");
        self.role_toast = Some(format!("attached image #{id} ({ext} · {size_label})"));
    }

    fn attach_image_from_path(&mut self, path: &std::path::Path) -> Result<(), String> {
        let meta = std::fs::metadata(path)
            .map_err(|e| format!("cannot read image {}: {e}", path.display()))?;
        if meta.len() as usize > MAX_IMAGE_ATTACHMENT_BYTES {
            return Err(format!(
                "image {} is too large ({} > {} max)",
                path.display(),
                format_image_bytes(meta.len() as usize),
                format_image_bytes(MAX_IMAGE_ATTACHMENT_BYTES),
            ));
        }
        let bytes = std::fs::read(path)
            .map_err(|e| format!("cannot read image {}: {e}", path.display()))?;
        let Some(media_type) = detect_image_media_type(&bytes) else {
            return Err(format!(
                "not a supported image (png/jpg/webp/gif): {}",
                path.display()
            ));
        };
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        self.attach_image_bytes(media_type.to_string(), bytes, canonical);
        Ok(())
    }

    fn extract_attached_images(&mut self, mut text: String) -> (String, Vec<AttachedImage>) {
        let mut active = Vec::new();
        for img in self.attached_images.drain(..) {
            if text.contains(&img.tag) {
                text = text.replacen(&img.tag, "", 1);
                active.push(img);
            }
        }
        (text.trim().to_string(), active)
    }

    fn expand_pasted_blocks(&mut self, mut text: String) -> String {
        for block in self.pasted_blocks.drain(..) {
            if text.contains(&block.tag) {
                text = text.replacen(&block.tag, &block.content.replace('\t', "    "), 1);
            } else {
                // The tag was edited or deleted; never drop the pasted payload.
                text.push_str("\n\n");
                text.push_str(&block.content.replace('\t', "    "));
            }
        }
        text
    }

    fn delete_forward(&mut self) {
        self.desired_col = None;
        self.history_idx = None;
        self.history_nav_pure = false;
        self.slash_selection = 0;
        if self.cursor >= self.input.len() {
            return;
        }
        if let Some(ch) = self.input[self.cursor..].chars().next() {
            self.input.drain(self.cursor..self.cursor + ch.len_utf8());
        }
    }

    fn kill_to_end(&mut self) {
        self.desired_col = None;
        self.history_idx = None;
        self.history_nav_pure = false;
        self.slash_selection = 0;
        if self.cursor >= self.input.len() {
            return;
        }
        let end = self.input[self.cursor..]
            .find('\n')
            .map(|offset| self.cursor + offset)
            .unwrap_or(self.input.len());
        if end == self.cursor {
            self.delete_forward();
        } else {
            self.input.drain(self.cursor..end);
        }
    }

    fn kill_to_start(&mut self) {
        self.desired_col = None;
        self.history_idx = None;
        self.history_nav_pure = false;
        self.slash_selection = 0;
        if self.cursor == 0 {
            return;
        }
        let start = self.input[..self.cursor]
            .rfind('\n')
            .map(|idx| idx + 1)
            .unwrap_or(0);
        self.input.drain(start..self.cursor);
        self.cursor = start;
    }

    fn move_word_left(&mut self) {
        self.desired_col = None;
        self.history_nav_pure = false;
        if self.cursor == 0 {
            return;
        }
        let before = &self.input[..self.cursor];
        let trimmed = before.trim_end();
        self.cursor = prev_word_boundary(trimmed);
    }

    fn move_word_right(&mut self) {
        self.desired_col = None;
        self.history_nav_pure = false;
        if self.cursor >= self.input.len() {
            return;
        }
        let after = &self.input[self.cursor..];
        let ws_skip = after
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(after.len());
        let rest = &after[ws_skip..];
        let word_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
        self.cursor += ws_skip + word_len;
    }

    fn save_prefs(&self) {
        if cfg!(test) {
            return;
        }
        let prefs = TuiPrefs {
            harness: Some(self.harness.clone()),
            model: Some(self.model.clone()),
            model_tier: Some(theme::model_tier_label(self.model_tier).to_string()),
            provider: self.provider.clone(),
            role: Some(self.role.clone()),
            role_models: self.role_models.clone(),
            orchestrator_team: self.orchestrator_team.clone(),
            dir_profiles: self.dir_profiles.clone(),
            theme: Some(self.palette.name.clone()),
            freehand: self.freehand_override.map(|fh| fh == FreehandMode::On),
            naked: Some(self.naked_mode),
            naked_archive: Some(self.naked_archive),
            show_hints: Some(self.show_hints),
            auto_failover: Some(self.auto_failover),
            mouse_capture: Some(self.mouse_capture),
            mouse_capture_explicit: self.mouse_capture_explicit,
            permission: Some(self.permission.label().to_string()),
            thinking: self.thinking_level.clone(),
        };
        prefs.save();
    }

    /// Apply a posture change, persist it, and respawn the warm ACP session so
    /// its permission flags match the new posture on the next turn.
    fn set_permission(&mut self, next: PermissionPosture) {
        if self.permission == next {
            return;
        }
        self.permission = next;
        self.save_prefs();
        self.reset_warm_acp();
        self.prewarm_acp();
        self.role_toast = Some(match next {
            PermissionPosture::Reject => {
                "permission: reject (read-only · approvals refused)".into()
            }
            PermissionPosture::Ask => {
                "permission: ask (approval cards; CLIs fail closed)".into()
            }
            PermissionPosture::Allow => {
                "permission: allow (YOLO · auto-approves tools · still asks questions)".into()
            }
        });
    }

    fn reset_cli_session(&self) {
        if let Ok(mut guard) = self.cli_session.lock() {
            *guard = None;
        }
    }

    fn set_cli_session(&self, harness: &str, session_id: &str) {
        if let Ok(mut guard) = self.cli_session.lock() {
            *guard = Some((harness.to_string(), session_id.to_string()));
        }
    }

    fn refresh_harness_commands(&mut self) {
        self.harness_commands = discover_harness_commands(&self.dir, &self.harness);
    }

    fn merge_acp_commands(&mut self, harness: &str, commands: Vec<(String, String)>) {
        if harness != self.harness {
            return;
        }
        let mut merged = discover_harness_commands(&self.dir, harness);
        for (name, desc) in commands {
            let slash = format!("/{name}");
            if is_morpheus_command(&slash) {
                continue;
            }
            if !merged.iter().any(|(existing, _)| existing == &name) {
                merged.push((name, desc));
            }
        }
        self.harness_commands = merged;
    }

    fn try_quota_failover(&mut self, failed_harness: &str) -> bool {
        if !self.auto_failover || self.failover_used_for_turn {
            return false;
        }
        let Some(prompt) = self.last_prompt.clone() else {
            return false;
        };
        let candidates: Vec<&'static str> = all_harness_specs()
            .into_iter()
            .filter(|h| {
                h.name != "hashmal-py"
                    && h.name != failed_harness
                    && harness_is_available(h.name)
            })
            .map(|h| h.name)
            .collect();
        let Some(&next_harness) = candidates.first() else {
            return false;
        };
        let Ok(spec) = adapter_for(next_harness) else {
            return false;
        };
        self.failover_used_for_turn = true;
        if self.naked_mode {
            if let Some((dump, _)) = self.build_full_context_dump(failed_harness, spec.name) {
                self.resumed_context = Some(dump);
            }
        }
        self.harness = spec.name.to_string();
        self.adapter_tier = spec.tier;
        if let Some(m) = default_model_for_harness(spec.name) {
            self.model = m.id;
            self.model_tier = m.tier;
            if let Some(prov) = m.provider {
                self.provider = Some(prov);
            }
        }
        self.reset_cli_session();
        self.refresh_harness_commands();
        self.record_current_role_binding();
        self.save_prefs();
        self.prewarm_acp();
        let switch_note = if login_command_for_harness(failed_harness, self.provider.as_deref()).is_some() {
            format!(" · or run /login {failed_harness} if you have another account to switch to")
        } else {
            String::new()
        };
        self.push_system(
            "⚡ quota failover",
            format!(
                "{failed_harness} -> {} ({}) · retrying automatically{switch_note}",
                theme::harness_display(&self.harness),
                self.model
            ),
            SystemTone::Warning,
        );
        let images = self.last_prompt_images.clone();
        self.dispatch_prompt_with_images(prompt.clone(), prompt, images);
        true
    }

    fn maybe_emit_failure_hint(&mut self, harness: &str, text: &str, footer_failed: bool) -> bool {
        let Some(kind) = classify_harness_failure(text, footer_failed) else {
            return false;
        };
        match kind {
            HarnessFailure::Auth => {
                if self.show_hints {
                    let hint = format_harness_failure_hint(harness, self.provider.as_deref(), kind);
                    self.push_system("hint", hint, SystemTone::Warning);
                }
                false
            }
            HarnessFailure::Quota => {
                self.auth_hub.probe_one(
                    harness,
                    self.provider.clone(),
                    self.dir.clone(),
                );
                if self.try_quota_failover(harness) {
                    return true;
                }
                if self.show_hints {
                    let msg = format_harness_failure_hint(harness, self.provider.as_deref(), kind);
                    self.push_system("hint", msg, SystemTone::Warning);
                }
                false
            }
        }
    }

    fn prewarm_acp(&mut self) {
        if !is_acp_harness(self.harness.as_str()) {
            return;
        }
        let warm_acp = Arc::clone(&self.warm_acp);
        let warm_acp_gen = Arc::clone(&self.warm_acp_gen);
        let my_gen = warm_acp_gen.load(Ordering::Acquire);
        let harness = self.harness.clone();
        let model = self.model.clone();
        let effort = self.thinking_level.clone();
        let dir = self.dir.clone();
        let permission = self.permission;
        std::thread::spawn(move || {
            // Brief check without holding the mutex across `AcpSession::spawn()`,
            // so the UI thread and replacement turns never stall on cold spawn.
            if let Ok(mut guard) = warm_acp.try_lock() {
                let already_warm = guard.as_mut().is_some_and(|w| {
                    w.harness == harness
                        && w.model == model
                        && w.permission == permission
                        && w.session.is_alive()
                });
                if already_warm {
                    return;
                }
            }
            let (program, args): (&str, Vec<String>) = if harness == "reasonix" {
                let mut a = acp_command_args("reasonix", permission);
                if !model.is_empty() {
                    a.push("-model".into());
                    a.push(model.clone());
                }
                ("reasonix", a)
            } else if let Some((prog, a)) = acp_command_for(&harness, permission) {
                (prog, a)
            } else {
                ("agy", acp_command_args("agy", permission))
            };
            let Ok(mut session) = AcpSession::spawn(program, &args, &dir) else {
                return;
            };
            if warm_acp_gen.load(Ordering::Acquire) != my_gen {
                drop(session);
                return;
            }
            if harness != "reasonix" && !model.is_empty() && model != "default" {
                if let Some(lvl) = effort.as_deref() {
                    let _ = session.set_model(&format!("{model}-{lvl}"))
                        || session.set_model(&model);
                } else {
                    let _ = session.set_model(&model);
                }
            }
            if warm_acp_gen.load(Ordering::Acquire) != my_gen {
                drop(session);
                return;
            }
            if let Ok(mut guard) = warm_acp.lock() {
                let already_warm = guard.as_mut().is_some_and(|w| {
                    w.harness == harness
                        && w.model == model
                        && w.permission == permission
                        && w.session.is_alive()
                });
                if !already_warm && warm_acp_gen.load(Ordering::Acquire) == my_gen {
                    *guard = Some(WarmAcp {
                        harness,
                        model,
                        effort,
                        permission,
                        session,
                    });
                }
            }
        });
    }

    fn build_full_context_dump(&self, from_harness: &str, to_harness: &str) -> Option<(String, usize)> {
        build_full_context_dump_from_entries(&self.entries, from_harness, to_harness)
    }

    fn cycle_thinking(&mut self) {
        self.thinking_level = match self.thinking_level.as_deref() {
            None => Some("low".into()),
            Some("low") => Some("medium".into()),
            Some("medium") => Some("high".into()),
            Some("high") => Some("xhigh".into()),
            _ => None,
        };
        self.save_prefs();
        let label = self.thinking_level.as_deref().unwrap_or("off");
        self.role_toast = Some(format!("thinking effort · {label}"));
    }

    fn insert_char(&mut self, c: char) {
        if c == '\t' {
            self.insert_str("    ");
            return;
        }
        self.quit_armed = false;
        self.role_toast = None;
        self.desired_col = None;
        self.history_idx = None;
        self.history_nav_pure = false;
        self.slash_selection = 0;
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    fn backspace(&mut self) {
        self.quit_armed = false;
        self.desired_col = None;
        self.history_idx = None;
        self.history_nav_pure = false;
        self.slash_selection = 0;
        if self.cursor == 0 {
            return;
        }
        let prev = self.input[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(idx, _)| idx)
            .unwrap_or(0);
        self.input.drain(prev..self.cursor);
        self.cursor = prev;
    }

    fn delete_word_back(&mut self) {
        self.desired_col = None;
        self.history_idx = None;
        self.history_nav_pure = false;
        self.slash_selection = 0;
        if self.cursor == 0 {
            return;
        }
        let before = &self.input[..self.cursor];
        let trimmed_len = before.trim_end().len();
        let cut = prev_word_boundary(&before[..trimmed_len]);
        self.input.drain(cut..self.cursor);
        self.cursor = cut;
    }

    fn delete_word_forward(&mut self) {
        self.desired_col = None;
        self.history_idx = None;
        self.history_nav_pure = false;
        self.slash_selection = 0;
        if self.cursor >= self.input.len() {
            return;
        }
        let rest = &self.input[self.cursor..];
        let leading = rest.len() - rest.trim_start().len();
        let word = rest.trim_start();
        let word_len = word
            .find(char::is_whitespace)
            .unwrap_or(word.len());
        let mut cut = self.cursor + leading + word_len;
        // Collapse the separator so word-forward leaves no double space.
        if self.input[cut..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace)
        {
            cut += self.input[cut..]
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(0);
        }
        if cut > self.cursor {
            self.input.drain(self.cursor..cut);
        } else {
            self.delete_forward();
        }
    }

    fn move_left(&mut self) {
        self.desired_col = None;
        self.history_nav_pure = false;
        if self.cursor == 0 {
            return;
        }
        self.cursor = self.input[..self.cursor]
            .char_indices()
            .next_back()
            .map(|(idx, _)| idx)
            .unwrap_or(0);
    }

    fn move_right(&mut self) {
        self.desired_col = None;
        self.history_nav_pure = false;
        if self.cursor >= self.input.len() {
            return;
        }
        if let Some(ch) = self.input[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    fn move_line_start(&mut self) {
        self.desired_col = None;
        self.history_nav_pure = false;
        let lines = layout_input(&self.input, self.composer_wrap_width);
        let (row, _) = cursor_to_visual(&lines, &self.input, self.cursor);
        let line_start = lines[row].start;
        if self.cursor == line_start {
            self.cursor = 0;
        } else {
            self.cursor = line_start;
        }
    }

    fn move_line_end(&mut self) {
        self.desired_col = None;
        self.history_nav_pure = false;
        let lines = layout_input(&self.input, self.composer_wrap_width);
        let (row, _) = cursor_to_visual(&lines, &self.input, self.cursor);
        let line = &lines[row];
        let line_end = if line.soft_wrapped && line.end > line.start {
            self.input[line.start..line.end]
                .char_indices()
                .next_back()
                .map(|(rel, _)| line.start + rel)
                .unwrap_or(line.start)
        } else {
            line.end
        };
        if self.cursor == line_end {
            self.cursor = self.input.len();
        } else {
            self.cursor = line_end;
        }
    }

    fn record_history(&mut self, entry: &str, persist: bool) {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.last().map(String::as_str) != Some(trimmed) {
            self.history.push(trimmed.to_string());
            if self.history.len() > MAX_PROMPT_HISTORY {
                let excess = self.history.len() - MAX_PROMPT_HISTORY;
                self.history.drain(..excess);
            }
            if persist {
                append_prompt_history(trimmed);
            }
        }
        self.history_idx = None;
        self.history_draft = None;
        self.history_nav_pure = false;
    }

    fn move_up(&mut self) {
        let lines = layout_input(&self.input, self.composer_wrap_width);
        let (row, col) = cursor_to_visual(&lines, &self.input, self.cursor);
        if row > 0 {
            let target_col = self.desired_col.unwrap_or(col);
            self.desired_col = Some(target_col);
            self.cursor = visual_to_cursor(&lines, &self.input, row - 1, target_col);
            return;
        }
        // On visual row 0: browse history if input is empty, already browsing
        // history, or a single-line prompt; never clobber a multi-line draft.
        if self.input.is_empty() || self.history_idx.is_some() || lines.len() == 1 {
            self.desired_col = None;
            self.history_up();
        } else {
            self.desired_col = None;
            self.cursor = 0;
        }
    }

    fn move_down(&mut self) {
        let lines = layout_input(&self.input, self.composer_wrap_width);
        let (row, col) = cursor_to_visual(&lines, &self.input, self.cursor);
        if row + 1 < lines.len() {
            let target_col = self.desired_col.unwrap_or(col);
            self.desired_col = Some(target_col);
            self.cursor = visual_to_cursor(&lines, &self.input, row + 1, target_col);
            return;
        }
        if self.history_idx.is_some() {
            self.desired_col = None;
            self.history_down();
        } else {
            self.desired_col = None;
            self.cursor = self.input.len();
        }
    }

    fn slash_matches(&self) -> Vec<SlashMatch> {
        matching_slash_commands(&self.input, &self.harness, &self.harness_commands)
    }

    fn selected_slash_command(&self) -> Option<String> {
        let matches = self.slash_matches();
        if matches.is_empty() {
            return None;
        }
        matches
            .get(self.slash_selection.min(matches.len() - 1))
            .map(|m| m.cmd.clone())
    }

    /// Move the palette highlight, wrapping at both ends. Returns false when
    /// there is no palette to move through.
    fn cycle_slash_selection(&mut self, forward: bool) -> bool {
        match next_slash_selection(self.slash_selection, self.slash_matches().len(), forward) {
            Some(next) => {
                self.slash_selection = next;
                true
            }
            None => false,
        }
    }

    /// Accept a palette row: open the picker for command-driven modals, or
    /// insert the command plus a trailing space so arguments can be typed.
    fn complete_slash_command(&mut self, cmd: &str) {
        self.slash_selection = 0;
        self.desired_col = None;
        self.history_idx = None;
        self.history_nav_pure = false;
        match cmd {
            "/model" => {
                self.input.clear();
                self.cursor = 0;
                self.composer_scroll = 0;
                self.model_picker =
                    Some(ModelPicker::open_from(&self.model_catalog, String::new()));
            }
            "/resume" => {
                self.input.clear();
                self.cursor = 0;
                self.composer_scroll = 0;
                self.open_resume_picker(String::new());
            }
            "/auth" => {
                self.input.clear();
                self.cursor = 0;
                self.composer_scroll = 0;
                self.open_auth_modal();
            }
            "/team" => {
                self.input.clear();
                self.cursor = 0;
                self.composer_scroll = 0;
                self.open_team_modal();
            }
            _ => {
                self.input = format!("{cmd} ");
                self.cursor = self.input.len();
                self.composer_scroll = 0;
            }
        }
    }

    fn history_up(&mut self) {
        if self.history.is_empty() {
            return;
        }
        if self.history_idx.is_none() {
            self.history_draft = Some(self.input.clone());
        }
        let next = match self.history_idx {
            None => self.history.len() - 1,
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_idx = Some(next);
        self.history_nav_pure = true;
        self.slash_selection = 0;
        self.input = self.history[next].clone();
        self.cursor = self.input.len();
        self.composer_scroll = 0;
    }

    fn history_down(&mut self) {
        let Some(idx) = self.history_idx else {
            return;
        };
        if idx + 1 >= self.history.len() {
            self.history_idx = None;
            self.history_nav_pure = false;
            self.slash_selection = 0;
            self.input = self.history_draft.take().unwrap_or_default();
            self.cursor = self.input.len();
            self.composer_scroll = 0;
        } else {
            self.history_idx = Some(idx + 1);
            self.history_nav_pure = true;
            self.slash_selection = 0;
            self.input = self.history[idx + 1].clone();
            self.cursor = self.input.len();
            self.composer_scroll = 0;
        }
    }

    fn poll_toast_expiry(&mut self) -> bool {
        let Some(current) = self.role_toast.as_ref() else {
            self.toast_seen = None;
            return false;
        };
        let ttl = if current.contains("quota 0%") || current.contains("signed out") {
            Duration::from_secs(10)
        } else {
            Duration::from_secs(4)
        };
        match &self.toast_seen {
            Some((seen, since)) if seen == current => {
                if since.elapsed() >= ttl {
                    self.role_toast = None;
                    self.toast_seen = None;
                    true
                } else {
                    false
                }
            }
            _ => {
                self.toast_seen = Some((current.clone(), Instant::now()));
                false
            }
        }
    }

    fn open_resume_picker(&mut self, query: String) {
        self.session_index.refresh(&self.state_dir, &self.host);
        self.resume_picker = Some(ResumePicker::open(query));
    }

    fn open_auth_modal(&mut self) {
        self.auth_modal = Some(AuthModal::open_for(&self.harness));
        self.auth_hub.probe_all(self.provider.clone(), self.dir.clone());
    }

    fn open_team_modal(&mut self) {
        self.team_modal = Some(TeamModal::open());
    }

    fn open_team_modal_slot(&mut self, slot: TeamSlot) {
        self.team_modal = Some(TeamModal::open_at(slot));
    }

    fn apply_team_slot_choice(&mut self, slot: TeamSlot, choice: ModelChoice) {
        if !choice.available {
            self.push_system(
                "team model unavailable",
                format!(
                    "{} is not usable: {}. Fix the provider key/endpoint or add a model in ~/.config/morpheus/models.toml.",
                    choice.full_label(),
                    choice.note.as_deref().unwrap_or("provider unavailable")
                ),
                SystemTone::Warning,
            );
            self.team_modal = Some(TeamModal::open_at(slot));
            return;
        }
        let binding = RoleBinding {
            harness: choice.harness.clone(),
            model: choice.model_id.clone(),
            model_tier: theme::model_tier_label(choice.tier).to_string(),
            provider: choice.provider.clone(),
        };
        let label = binding.label();
        self.orchestrator_team.set(slot, Some(binding.clone()));
        if slot == TeamSlot::Supervisor && self.role == "orchestrator" {
            self.apply_role_binding(&binding);
        }
        self.save_prefs();
        let mut modal = self.team_modal.take().unwrap_or_else(TeamModal::open);
        modal.selected = slot.index();
        modal.status_line = Some((format!("{} -> {label}", slot.name()), true));
        self.team_modal = Some(modal);
    }

    fn activate_orchestrator_role(&mut self) {
        let profile = self
            .cached_profiles
            .iter()
            .find(|p| p.role == "orchestrator")
            .cloned();
        if let Some(profile) = profile.as_ref() {
            self.role = profile.role.clone();
            self.max_fuel = profile.max_fuel;
            self.fuel = profile.max_fuel;
            self.profile_freehand = profile
                .policy_axes()
                .map(|a| a.freehand)
                .unwrap_or(FreehandMode::Off);
        } else {
            self.role = "orchestrator".into();
        }
        if let Some(sup) = self.orchestrator_team.supervisor.clone() {
            self.apply_role_binding(&sup);
        } else if let Some(profile) = profile.as_ref() {
            self.apply_profile_default(profile);
        }
        self.save_prefs();
        if self.show_inspector {
            self.refresh_meta();
        }
        self.team_modal = None;
        self.role_toast = Some(if self.orchestrator_team.delegation_active() {
            format!(
                "orchestrator active · {} team slot(s) configured",
                self.orchestrator_team.configured_count()
            )
        } else {
            "orchestrator active · using role-profile defaults · /team to override".into()
        });
    }

    fn poll_auth_hub(&mut self) -> bool {
        let mut changed = false;
        let mut follow_ups: Vec<PendingForegroundAction> = Vec::new();
        while let Ok(msg) = self.auth_hub.rx.try_recv() {
            changed = true;
            match msg {
                AuthHubMsg::Entry(entry) => {
                    let harness_name = entry.harness.clone();
                    let status = entry.status;
                    let buckets = entry.quota_buckets.clone();
                    if let Some(slot) = self
                        .auth_hub
                        .entries
                        .iter_mut()
                        .find(|e| e.harness == harness_name)
                    {
                        *slot = entry;
                    }
                    if harness_name == self.harness {
                        if harness_name == "agy" {
                            match status {
                                AuthStatusKind::SignedOut => {
                                    self.reset_warm_acp();
                                    if !self.auth_hub.startup_notified {
                                        self.auth_hub.startup_notified = true;
                                        self.role_toast = Some(
                                            "agy is signed out · run /login agy or /auth to sign in, or Ctrl+P to switch harness".into(),
                                        );
                                    }
                                }
                                AuthStatusKind::SignedIn | AuthStatusKind::QuotaExhausted => {
                                    self.prewarm_acp();
                                    if !self.auth_hub.startup_notified {
                                        self.auth_hub.startup_notified = true;
                                        if let Some(exhausted) =
                                            agy_model_bucket_exhausted(&buckets, &self.model)
                                        {
                                            let alt = buckets
                                                .iter()
                                                .find(|b| b.remaining_pct > 0)
                                                .map(|b| {
                                                    format!(" ({} {}%)", b.group, b.remaining_pct)
                                                })
                                                .unwrap_or_default();
                                            self.role_toast = Some(format!(
                                                "agy {} quota 0%{alt} · run /login agy or /auth (press s) if you have another account to switch to, or Ctrl+P",
                                                exhausted.group
                                            ));
                                        }
                                    }
                                }
                                _ => {}
                            }
                        } else if !self.auth_hub.startup_notified {
                            self.auth_hub.startup_notified = true;
                            if status == AuthStatusKind::SignedOut {
                                let msg = if login_command_for_harness(
                                    &harness_name,
                                    self.provider.as_deref(),
                                )
                                .is_some()
                                {
                                    format!(
                                        "{harness_name} is signed out · run /login {harness_name} or /auth to sign in, or Ctrl+P to switch harness"
                                    )
                                } else {
                                    format!(
                                        "{harness_name} is signed out · run /auth to sign in, or Ctrl+P to switch harness"
                                    )
                                };
                                self.role_toast = Some(msg);
                            }
                        }
                    }
                }
                AuthHubMsg::ActionDone {
                    harness,
                    action,
                    ok,
                    message,
                    follow_up_login,
                } => {
                    if let Some(modal) = self.auth_modal.as_mut() {
                        modal.busy_label = None;
                        modal.status_line = Some((message.clone(), ok));
                    }
                    if matches!(action, AuthAction::Logout | AuthAction::SwitchAccount)
                        && harness == self.harness
                    {
                        self.reset_cli_session();
                        self.reset_warm_acp();
                    }
                    if let Some(next) = follow_up_login {
                        follow_ups.push(next);
                    } else {
                        self.auth_hub.probe_one(
                            &harness,
                            self.provider.clone(),
                            self.dir.clone(),
                        );
                        self.model_catalog.refresh();
                        self.role_toast = Some(message);
                    }
                }
            }
        }
        if !self.auth_hub.any_checking() {
            self.auth_hub.probing = false;
        }
        if let Some(next) = follow_ups.into_iter().next() {
            self.start_in_modal_login(
                &next.harness,
                next.title,
                next.banner,
                next.program,
                next.args,
                next.reopen_auth_modal,
            );
        }
        changed
    }

    fn selected_pi_provider(&self, explicit: Option<&str>) -> String {
        if let Some(p) = explicit.filter(|s| !s.trim().is_empty()) {
            return p.to_string();
        }
        let stored = self
            .auth_hub
            .entry("pi")
            .map(|e| e.pi_providers.clone())
            .unwrap_or_default();
        let mut pool = stored;
        for &common in PI_COMMON_PROVIDERS {
            if !pool.iter().any(|p| p == common) {
                pool.push(common.to_string());
            }
        }
        let idx = self
            .auth_modal
            .as_ref()
            .map(|m| m.pi_provider_idx)
            .unwrap_or(0);
        pool.get(idx % pool.len().max(1))
            .cloned()
            .or_else(|| self.provider.clone())
            .unwrap_or_else(|| "anthropic".to_string())
    }

    fn trigger_auth_login(
        &mut self,
        harness: &str,
        pi_provider: Option<&str>,
        reopen_modal: bool,
    ) {
        if harness == "morpheus" {
            let mut modal = self
                .auth_modal
                .take()
                .unwrap_or_else(|| AuthModal::open_for("morpheus"));
            if let Some(idx) = AUTH_HARNESSES.iter().position(|&h| h == "morpheus") {
                modal.selected = idx;
            }
            modal.active_login = None;
            modal.api_key_prompt = Some(ApiKeyPrompt {
                env_idx: 0,
                value: String::new(),
            });
            modal.status_line = None;
            self.auth_modal = Some(modal);
            return;
        }
        let resolved_prov = if harness == "pi" {
            Some(self.selected_pi_provider(pi_provider))
        } else {
            self.provider.clone()
        };
        let Some((program, args)) = login_command_for_harness(harness, resolved_prov.as_deref()) else {
            let msg = format!(
                "no interactive login for '{harness}' · configure API keys in env or run /provider"
            );
            if let Some(m) = self.auth_modal.as_mut() {
                m.status_line = Some((msg.clone(), false));
            } else {
                self.push_system("auth", msg, SystemTone::Warning);
            }
            return;
        };
        let banner = format!(
            "signing into {} (`{} {}`) — returning to Morpheus automatically",
            theme::harness_display(harness),
            program,
            args.join(" ")
        );
        self.start_in_modal_login(
            harness,
            format!("login · {harness}"),
            banner,
            program,
            args,
            reopen_modal,
        );
    }

    fn start_in_modal_login(
        &mut self,
        harness: &str,
        title: String,
        banner: String,
        program: String,
        args: Vec<String>,
        reopen_auth_modal: bool,
    ) {
        let command_label = format!("{program} {}", args.join(" "));
        match crate::pty_login::PtyLoginSession::spawn(&program, &args, &self.dir, 12, 76) {
            Ok(session) => {
                let mut modal = self
                    .auth_modal
                    .take()
                    .unwrap_or_else(|| AuthModal::open_for(harness));
                if let Some(idx) = AUTH_HARNESSES.iter().position(|&h| h == harness) {
                    modal.selected = idx;
                }
                modal.busy_label = None;
                modal.api_key_prompt = None;
                modal.status_line = None;
                modal.active_login = Some(ActiveAuthLogin {
                    harness: harness.to_string(),
                    title,
                    command_label,
                    session,
                    reopen_auth_modal,
                    last_url: None,
                    last_device_code: None,
                });
                self.auth_modal = Some(modal);
            }
            Err(_) => {
                // Fallback for platforms without POSIX PTY support.
                self.pending_foreground = Some(PendingForegroundAction {
                    harness: harness.to_string(),
                    title,
                    banner,
                    program,
                    args,
                    reopen_auth_modal,
                });
            }
        }
    }

    fn poll_active_auth_login(&mut self) -> bool {
        let (dirty, exited) = {
            let Some(modal) = self.auth_modal.as_mut() else {
                return false;
            };
            let Some(login) = modal.active_login.as_mut() else {
                return false;
            };
            let outcome = login.session.poll();
            (outcome.dirty, outcome.exited)
        };

        let Some(exit_code) = exited else {
            return dirty;
        };

        let Some(login) = self
            .auth_modal
            .as_mut()
            .and_then(|m| m.active_login.take())
        else {
            return dirty;
        };
        let snap = login.session.snapshot(self.palette.text, self.palette.surface_alt);
        let ok = exit_code == Some(0);
        let msg = if ok {
            format!("signed into {} (`{}`)", login.harness, login.command_label)
        } else {
            let code_str = exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "signal".into());
            let tail = truncate_single_line(&snap.plain_tail, 60);
            if tail.is_empty() {
                format!("`{}` exited with code {code_str}", login.command_label)
            } else {
                format!("`{}` exited ({code_str}): {tail}", login.command_label)
            }
        };

        if login.harness == self.harness {
            self.reset_cli_session();
            self.reset_warm_acp();
        }
        self.model_catalog.refresh();
        self.auth_hub.startup_notified = false;
        self.auth_hub.probe_one(
            &login.harness,
            self.provider.clone(),
            self.dir.clone(),
        );
        if login.harness == self.harness && ok {
            self.prewarm_acp();
        }

        if login.reopen_auth_modal || !ok {
            if let Some(m) = self.auth_modal.as_mut() {
                m.busy_label = None;
                m.status_line = Some((msg.clone(), ok));
            }
        } else {
            self.auth_modal = None;
            self.push_system(login.title, msg.clone(), SystemTone::Success);
            self.role_toast = Some(msg);
        }
        true
    }

    fn cancel_active_auth_login(&mut self) {
        let Some(mut login) = self
            .auth_modal
            .as_mut()
            .and_then(|m| m.active_login.take())
        else {
            return;
        };
        login.session.cancel();
        let msg = format!("cancelled {} login", login.harness);
        if login.reopen_auth_modal {
            if let Some(m) = self.auth_modal.as_mut() {
                m.status_line = Some((msg, false));
            }
        } else {
            self.auth_modal = None;
            self.role_toast = Some(msg);
        }
    }

    fn trigger_auth_logout(
        &mut self,
        harness: &str,
        pi_provider: Option<&str>,
        reopen_modal: bool,
        follow_up_login: bool,
    ) {
        if harness == "opencode" {
            let args = if follow_up_login {
                vec!["auth".into(), "switch".into()]
            } else {
                vec!["auth".into(), "logout".into()]
            };
            let title = if follow_up_login {
                "switch account · opencode".to_string()
            } else {
                "logout · opencode".to_string()
            };
            self.start_in_modal_login(
                harness,
                title,
                format!(
                    "managing opencode accounts (`opencode {}`) — returning to Morpheus automatically",
                    args.join(" ")
                ),
                "opencode".into(),
                args,
                reopen_modal,
            );
            return;
        }

        if harness == "morpheus" {
            let msg = "built-in morpheus uses API keys from env (e.g. ANTHROPIC_API_KEY / DEEPSEEK_API_KEY) — nothing to log out".to_string();
            if let Some(m) = self.auth_modal.as_mut() {
                m.status_line = Some((msg, false));
            } else {
                self.push_system("logout", msg, SystemTone::Warning);
            }
            return;
        }

        let resolved_prov = if harness == "pi" {
            Some(self.selected_pi_provider(pi_provider))
        } else {
            self.provider.clone()
        };

        // Immediately drop any warm ACP / CLI session for this harness.
        if harness == self.harness {
            self.reset_cli_session();
            self.reset_warm_acp();
        }

        let follow_up = if follow_up_login {
            login_command_for_harness(harness, resolved_prov.as_deref()).map(|(program, args)| {
                let banner = format!(
                    "switched out old session · now signing into {} (`{} {}`) — returning to Morpheus when done",
                    theme::harness_display(harness),
                    program,
                    args.join(" ")
                );
                PendingForegroundAction {
                    harness: harness.to_string(),
                    title: format!("switch account · {harness}"),
                    banner,
                    program,
                    args,
                    reopen_auth_modal: reopen_modal,
                }
            })
        } else {
            None
        };

        if let Some(m) = self.auth_modal.as_mut() {
            m.busy_label = Some(if follow_up_login {
                format!("signing out of {harness} before account switch…")
            } else {
                format!("signing out of {harness}…")
            });
            m.status_line = None;
        } else {
            self.role_toast = Some(if follow_up_login {
                format!("signing out of {harness} to switch account…")
            } else {
                format!("signing out of {harness}…")
            });
        }

        let tx = self.auth_hub.tx.clone();
        let h = harness.to_string();
        let dir = self.dir.clone();
        let action = if follow_up_login {
            AuthAction::SwitchAccount
        } else {
            AuthAction::Logout
        };
        std::thread::spawn(move || {
            let (ok, message) = run_background_logout(&h, resolved_prov.as_deref(), &dir);
            let _ = tx.send(AuthHubMsg::ActionDone {
                harness: h,
                action,
                ok,
                message,
                follow_up_login: if ok || follow_up_login { follow_up } else { None },
            });
        });
    }

    fn switch_harness_from_auth(&mut self, harness: &str) {
        let Ok(spec) = adapter_for(harness) else {
            return;
        };
        let default_m = default_model_for_harness(spec.name);
        let choice = ModelChoice {
            harness: spec.name.to_string(),
            adapter_tier: spec.tier,
            model_id: default_m
                .as_ref()
                .map(|m| m.id.clone())
                .unwrap_or_else(|| self.model.clone()),
            provider: default_m.as_ref().and_then(|m| m.provider.clone()),
            tier: default_m
                .as_ref()
                .map(|m| m.tier)
                .unwrap_or(self.model_tier),
            source: "auth-hub".to_string(),
            display_name: default_m.as_ref().and_then(|m| m.display_name.clone()),
            available: default_m.as_ref().is_none_or(|m| m.available),
            note: default_m.as_ref().and_then(|m| m.note.clone()),
        };
        self.apply_model_choice(choice);
        self.auth_hub.startup_notified = false;
        self.auth_hub.probe_one(
            &self.harness.clone(),
            self.provider.clone(),
            self.dir.clone(),
        );
    }

    fn poll_worker(&mut self) -> bool {
        let mut done: Option<WorkerResult> = None;
        let mut disconnected = false;
        let mut changed = false;
        let mut pending_cmds: Vec<(String, Vec<(String, String)>)> = Vec::new();

        if let Some(rx) = &self.worker_rx {
            loop {
                match rx.try_recv() {
                    Ok(WorkerMsg::BuiltinEvent(ev)) => {
                        changed = true;
                        match ev {
                            BuiltinEvent::TurnStarted {
                                turn,
                                remaining_fuel,
                            } => {
                                self.fuel = remaining_fuel;
                                self.live_status = Some(format!("turn {turn} · fuel {remaining_fuel}"));
                            }
                            BuiltinEvent::ToolCall {
                                tool, arguments, ..
                            } => {
                                let summary = compact_tool_args(&tool, &arguments);
                                self.live_status = Some(format!("running {tool}"));
                                self.live_tools.push(ToolPill {
                                    tool,
                                    summary,
                                    elided: None,
                                    is_error: false,
                                    running: true,
                                    started_at: Some(Instant::now()),
                                    duration_ms: None,
                                });
                            }
                            BuiltinEvent::ToolResult {
                                tool,
                                is_error,
                                elided,
                                ..
                            } => {
                                let target_idx = self
                                    .live_tools
                                    .iter()
                                    .rposition(|t| t.tool == tool && t.running)
                                    .or_else(|| self.live_tools.iter().rposition(|t| t.tool == tool));
                                if let Some(idx) = target_idx {
                                    let last = &mut self.live_tools[idx];
                                    last.running = false;
                                    last.is_error = is_error;
                                    last.elided = elided;
                                    last.duration_ms =
                                        last.started_at.map(|s| s.elapsed().as_millis() as u64);
                                }
                            }
                            BuiltinEvent::AssistantDelta { text, .. } => {
                                if self.live_text.is_empty() {
                                    reap_stale_running_tools(&mut self.live_tools);
                                }
                                self.live_stream_chars = self
                                    .live_stream_chars
                                    .saturating_add(text.chars().count());
                                self.live_text.push_str(&text);
                                self.live_text_version =
                                    self.live_text_version.wrapping_add(1);
                                self.live_phase_thought = false;
                                self.live_last_event_at = Some(Instant::now());
                                self.live_status = Some("streaming".into());
                            }
                            BuiltinEvent::Fuel { remaining_fuel, .. } => {
                                self.fuel = remaining_fuel;
                            }
                            BuiltinEvent::Truncated {
                                turn,
                                stop_reason,
                                retry,
                                max_retries,
                            } => {
                                self.live_status = Some(format!(
                                    "turn {turn} truncated ({stop_reason}) · continuing {retry}/{max_retries}"
                                ));
                            }
                            BuiltinEvent::AssistantText { .. } | BuiltinEvent::Refused { .. } => {}
                        }
                    }
                    Ok(WorkerMsg::Status(status)) => {
                        self.live_status = Some(status);
                        self.live_last_event_at = Some(Instant::now());
                        changed = true;
                    }
                    Ok(WorkerMsg::TextChunk(chunk)) => {
                        if self.live_text.is_empty() {
                            reap_stale_running_tools(&mut self.live_tools);
                        }
                        self.live_stream_chars =
                            self.live_stream_chars.saturating_add(chunk.chars().count());
                        self.live_text.push_str(&chunk);
                        self.live_text_version = self.live_text_version.wrapping_add(1);
                        self.live_phase_thought = false;
                        self.live_last_event_at = Some(Instant::now());
                        self.live_status = Some("streaming".into());
                        changed = true;
                    }
                    Ok(WorkerMsg::ThoughtChunk(chunk)) => {
                        if !self.live_phase_thought {
                            // Starting a fresh thinking step after tool execution:
                            // reap any unclosed tools and reset stale thought text
                            // so the live view reflects the current step immediately.
                            reap_stale_running_tools(&mut self.live_tools);
                            self.live_thought.clear();
                            self.live_thought_chars = 0;
                            self.live_steps = self.live_steps.saturating_add(1);
                        }
                        let added = chunk.chars().count();
                        self.live_thought_chars = self.live_thought_chars.saturating_add(added);
                        self.live_stream_chars = self.live_stream_chars.saturating_add(added);
                        self.live_thought.push_str(&chunk);
                        self.live_thought_version = self.live_thought_version.wrapping_add(1);
                        self.live_phase_thought = true;
                        self.live_last_event_at = Some(Instant::now());
                        // Keep live_thought bounded to the trailing 3 KB for fast rendering.
                        if self.live_thought.len() > 3072 {
                            let mut start = self.live_thought.len() - 2048;
                            while !self.live_thought.is_char_boundary(start) {
                                start += 1;
                            }
                            self.live_thought.drain(..start);
                        }
                        self.live_status = Some("thinking".into());
                        changed = true;
                    }
                    Ok(WorkerMsg::ToolStart { tool, summary }) => {
                        self.live_status = Some(format!("running {tool}"));
                        self.live_phase_thought = false;
                        self.live_last_event_at = Some(Instant::now());
                        self.live_tools.push(ToolPill {
                            tool,
                            summary,
                            elided: None,
                            is_error: false,
                            running: true,
                            started_at: Some(Instant::now()),
                            duration_ms: None,
                        });
                        changed = true;
                    }
                    Ok(WorkerMsg::ToolEnd { tool, is_error }) => {
                        let target_idx = self
                            .live_tools
                            .iter()
                            .rposition(|t| t.tool == tool && t.running)
                            .or_else(|| {
                                if tool == "tool" {
                                    self.live_tools.iter().position(|t| t.running)
                                } else {
                                    None
                                }
                            })
                            .or_else(|| self.live_tools.iter().rposition(|t| t.tool == tool));
                        if let Some(idx) = target_idx {
                            let last = &mut self.live_tools[idx];
                            last.running = false;
                            last.is_error = is_error;
                            last.duration_ms =
                                last.started_at.map(|s| s.elapsed().as_millis() as u64);
                        }
                        self.live_last_event_at = Some(Instant::now());
                        changed = true;
                    }
                    Ok(WorkerMsg::HarnessCommands { harness, commands }) => {
                        pending_cmds.push((harness, commands));
                    }
                    Ok(WorkerMsg::Permission { request, reply }) => {
                        self.live_status = Some(if request.is_question() {
                            "waiting for your answer".into()
                        } else {
                            "waiting for your approval".into()
                        });
                        self.live_last_event_at = Some(Instant::now());
                        self.approval_modal = Some(ApprovalModal {
                            request,
                            selected: 0,
                            reply: Some(reply),
                        });
                        changed = true;
                    }
                    Ok(WorkerMsg::Finished(res)) => {
                        done = Some(*res);
                        changed = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        changed = true;
                        break;
                    }
                }
            }
        }

        for (h, cmds) in pending_cmds {
            self.merge_acp_commands(&h, cmds);
        }

        if let Some(result) = done {
            self.worker_rx = None;
            self.busy_since = None;
            self.live_status = None;
            self.approval_modal = None;
            self.reset_live_stream();
            let mut streamed_tools = std::mem::take(&mut self.live_tools);
            for tool in &mut streamed_tools {
                if tool.running {
                    tool.running = false;
                    if tool.duration_ms.is_none() {
                        tool.duration_ms = tool.started_at.map(|s| s.elapsed().as_millis() as u64);
                    }
                }
            }
            let mut failovered = false;
            match result {
                WorkerResult::Assistant {
                    harness,
                    text,
                    tools,
                    footer,
                    next_fuel,
                } => {
                    if let Some(f) = next_fuel {
                        self.fuel = f;
                    }
                    let footer_failed = footer.starts_with("exit ") || footer.starts_with("terminated");
                    let check_text = text.clone();
                    let check_harness = harness.clone();
                    let final_tools = if tools.is_empty() { streamed_tools } else { tools };
                    let transcript_tools: Vec<ReplayToolCall> = final_tools
                        .iter()
                        .map(|t| ReplayToolCall {
                            tool: t.tool.clone(),
                            summary: t.summary.clone(),
                            is_error: t.is_error,
                            duration_ms: t.duration_ms,
                        })
                        .collect();
                    let transcript_footer = footer.clone();
                    self.push_entry(EntryKind::Assistant {
                        harness,
                        text,
                        tools: final_tools,
                        footer,
                    });
                    self.pending_handoff = None;
                    self.skill_for_turn = None;
                    self.mark_resumed_handoff_delivered();
                    if !check_harness.starts_with("$ ") {
                        self.record_visual_transcript(
                            PreviewRole::Assistant,
                            Some(check_harness.clone()),
                            check_text.clone(),
                            transcript_tools,
                            Some(transcript_footer),
                        );
                        failovered = self.maybe_emit_failure_hint(
                            &check_harness,
                            &check_text,
                            footer_failed,
                        );
                    }
                }
                WorkerResult::DryRun { title, body } => {
                    self.restore_pending_handoff();
                    self.push_system(title, body, SystemTone::Warning);
                }
                WorkerResult::Refused {
                    reason,
                    detail,
                    ledger,
                } => {
                    self.restore_pending_handoff();
                    self.push_entry(EntryKind::Refusal {
                        reason: refusal_code(reason).to_string(),
                        detail,
                        ledger,
                        hint: theme::refusal_hint(reason).to_string(),
                    });
                }
                WorkerResult::Error(err) => {
                    self.restore_pending_handoff();
                    let check_err = err.clone();
                    let active_harness = self.harness.clone();
                    self.push_system("error", err, SystemTone::Error);
                    failovered = self.maybe_emit_failure_hint(&active_harness, &check_err, true);
                }
            }
            if self.show_inspector {
                self.refresh_meta();
            }
            // The resume picker refreshes on open; don't rescan every harness
            // home after every single turn.
            if !failovered {
                if let Some(next_prompt) = self.queued_prompts.pop_front() {
                    self.role_toast = None;
                    self.toast_seen = None;
                    self.failover_used_for_turn = false;
                    self.dispatch_prompt_with_images(
                        next_prompt.display,
                        next_prompt.text,
                        next_prompt.images,
                    );
                } else if self
                    .role_toast
                    .as_deref()
                    .is_some_and(|t| t.contains("force-sen") || t.starts_with("queued ("))
                {
                    self.role_toast = None;
                    self.toast_seen = None;
                }
            }
        } else if disconnected {
            self.worker_rx = None;
            self.busy_since = None;
            self.live_status = None;
            self.approval_modal = None;
            self.reset_live_stream();
            self.live_tools.clear();
            self.restore_pending_handoff();
            self.push_system("cancelled", "worker stopped", SystemTone::Warning);
        }
        changed
    }

    fn submit(&mut self) {
        let raw_display = self.input.trim().to_string();
        if raw_display.is_empty() {
            return;
        }
        let raw = self.expand_pasted_blocks(raw_display.clone());
        let (clean_prompt, images) = self.extract_attached_images(raw.clone());
        self.record_history(&raw_display, true);
        self.input.clear();
        self.cursor = 0;
        self.composer_scroll = 0;
        self.desired_col = None;

        if images.is_empty() {
            if let Some(cmd) = raw.strip_prefix('/') {
                self.handle_slash(cmd);
                return;
            }
            if let Some(shell_cmd) = raw.strip_prefix('!') {
                self.run_shell_passthrough(shell_cmd.trim());
                return;
            }
        }

        if self.is_busy() {
            self.queued_prompts.push_back(QueuedPrompt {
                display: raw_display,
                text: clean_prompt,
                images,
            });
            // Clear any stale toast; the live `queued_prompts` bar in `draw()`
            // shows the exact queue count and vanishes immediately once drained.
            self.role_toast = None;
            self.toast_seen = None;
        } else {
            self.role_toast = None;
            self.toast_seen = None;
            self.failover_used_for_turn = false;
            self.dispatch_prompt_with_images(raw_display, clean_prompt, images);
        }
    }

    fn mcp_registry(&self) -> McpRegistry {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        McpRegistry::discover(
            Some(&self.dir),
            home.as_deref(),
            morpheus_runtime::is_workspace_trusted(&self.dir),
        )
    }

    fn mcp_config_path(&self, workspace: bool) -> Option<PathBuf> {
        if workspace {
            Some(morpheus_runtime::mcp::workspace_mcp_config_path(&self.dir))
        } else {
            morpheus_runtime::mcp::user_mcp_config_path(
                std::env::var_os("HOME").map(PathBuf::from).as_deref(),
            )
        }
    }

    fn spawn_mcp_task<F>(&mut self, title: impl Into<String>, job: F)
    where
        F: FnOnce() -> (String, SystemTone) + Send + 'static,
    {
        if self.mcp_rx.is_some() {
            self.role_toast = Some("mcp: a probe is already running".into());
            return;
        }
        let title = title.into();
        let (tx, rx) = mpsc::channel();
        self.mcp_rx = Some(rx);
        self.role_toast = Some(format!("mcp: {title} ..."));
        std::thread::spawn(move || {
            let (body, tone) = job();
            let _ = tx.send(McpProbeMsg { title, body, tone });
        });
    }

    fn poll_mcp(&mut self) -> bool {
        let Some(rx) = self.mcp_rx.take() else {
            return false;
        };
        match rx.try_recv() {
            Ok(msg) => {
                self.push_system(msg.title, msg.body, msg.tone);
                true
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.mcp_rx = Some(rx);
                false
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.role_toast = Some("mcp: probe failed".into());
                true
            }
        }
    }

    fn handle_diff(&mut self, rest: &[&str]) {
        use morpheus_runtime::DiffMode;
        let mode = match rest.first().copied() {
            None | Some("") => DiffMode::WorkingTree,
            Some("staged") | Some("--staged") | Some("cached") | Some("--cached") => {
                DiffMode::Staged
            }
            Some("stat") | Some("--stat") => DiffMode::Stat,
            Some("checkpoint") | Some("cp") => {
                let target = rest.get(1).map(|s| (*s).to_string());
                DiffMode::Checkpoint(target)
            }
            Some(other) => DiffMode::Ref(other.to_string()),
        };
        match morpheus_runtime::git_diff(&self.dir, &self.tab, mode) {
            Ok(report) => {
                let tone = if report.empty {
                    SystemTone::Success
                } else {
                    SystemTone::Accent
                };
                self.push_system(report.title, report.body, tone);
            }
            Err(err) => {
                self.push_system("git diff", err.to_string(), SystemTone::Error);
            }
        }
    }

    fn handle_undo(&mut self, rest: &[&str]) {
        if rest.first().copied() == Some("list") {
            match morpheus_runtime::list_checkpoints(&self.dir, &self.tab) {
                Ok(cps) if cps.is_empty() => {
                    self.push_system(
                        "checkpoints",
                        "no checkpoints recorded for this tab yet (checkpoints are captured automatically before each non-read-only turn)",
                        SystemTone::Accent,
                    );
                }
                Ok(cps) => {
                    let lines: Vec<String> = cps
                        .iter()
                        .take(20)
                        .enumerate()
                        .map(|(idx, cp)| {
                            let short = &cp.commit_oid[..8.min(cp.commit_oid.len())];
                            format!("{:>2}. {}  {}  {}", idx + 1, short, cp.id, cp.label)
                        })
                        .collect();
                    let body = format!(
                        "{}\n\nUse `/undo` for the latest, or `/undo <n|sha>` to jump to any checkpoint. `/diff checkpoint [n]` previews changes first.",
                        lines.join("\n")
                    );
                    self.push_system(
                        format!("checkpoints ({}, tab {})", cps.len(), self.tab),
                        body,
                        SystemTone::Accent,
                    );
                }
                Err(err) => {
                    self.push_system("undo", err.to_string(), SystemTone::Error);
                }
            }
            return;
        }
        let target = rest.first().copied();
        match morpheus_runtime::restore_checkpoint(&self.dir, &self.tab, target) {
            Ok(outcome) => {
                let short = &outcome.restored.commit_oid[..8.min(outcome.restored.commit_oid.len())];
                let mut body = format!(
                    "restored   {} ({})\nremoved    {} newer file(s)\nlabel      {}",
                    short, outcome.restored.id, outcome.files_removed, outcome.restored.label
                );
                if let Some(safety) = outcome.safety_checkpoint {
                    let s_short = &safety.commit_oid[..8.min(safety.commit_oid.len())];
                    body.push_str(&format!(
                        "\nsafety     saved pre-undo checkpoint {s_short} (run `/undo {s_short}` to redo)"
                    ));
                }
                self.push_system("undo complete", body, SystemTone::Success);
                self.role_toast = Some(format!("restored checkpoint {short}"));
            }
            Err(err) => {
                self.push_system("undo failed", err.to_string(), SystemTone::Error);
            }
        }
    }

    fn switch_workspace_dir(&mut self, next_dir: PathBuf, next_tab: String) {
        self.dir = next_dir;
        self.tab = next_tab;
        self.reset_cli_session();
        self.reset_warm_acp();
        self.refresh_meta();
        self.prewarm_acp();
    }

    fn handle_worktree(&mut self, rest: &[&str]) {
        let sub = rest.first().copied().unwrap_or("list");
        match sub {
            "" | "list" => match morpheus_runtime::list_worktrees(&self.dir) {
                Ok(worktrees) => {
                    let cur = std::fs::canonicalize(&self.dir).unwrap_or_else(|_| self.dir.clone());
                    let lines: Vec<String> = worktrees
                        .iter()
                        .map(|w| {
                            let w_canon = std::fs::canonicalize(&w.path).unwrap_or_else(|_| w.path.clone());
                            let marker = if w_canon == cur { "▸ " } else { "  " };
                            let role = if w.is_main { "main" } else { "worktree" };
                            let branch = w.branch.as_deref().unwrap_or("(detached)");
                            format!("{marker}{branch:<24} [{role:<8}]  {}", w.path.display())
                        })
                        .collect();
                    let body = format!(
                        "{}\n\nCommands:\n  /worktree new <name> [base]     create & switch to isolated branch morpheus/<name>\n  /worktree switch <name|main>    switch active workspace directory\n  /worktree remove <name> [--force]",
                        lines.join("\n")
                    );
                    self.push_system(
                        format!("git worktrees ({})", worktrees.len()),
                        body,
                        SystemTone::Accent,
                    );
                }
                Err(err) => self.push_system("worktree", err.to_string(), SystemTone::Error),
            },
            "new" | "add" | "create" => {
                let Some(name) = rest.get(1).copied().filter(|s| !s.trim().is_empty()) else {
                    self.push_system(
                        "usage: /worktree new <name> [base]",
                        "creates an isolated git worktree on branch morpheus/<name>",
                        SystemTone::Warning,
                    );
                    return;
                };
                let base = rest.get(2).copied();
                match morpheus_runtime::create_worktree(&self.dir, &self.state_dir, name, base) {
                    Ok(wt) => {
                        let tab = crate::sanitize_segment(&format!("wt-{name}"), "wt");
                        let branch = wt.branch.clone().unwrap_or_else(|| format!("morpheus/{name}"));
                        let path_display = wt.path.display().to_string();
                        self.switch_workspace_dir(wt.path, tab);
                        self.push_system(
                            format!("worktree active: {branch}"),
                            format!(
                                "path   {path_display}\ntab    {}\n\nActive workspace switched. Use `/worktree switch main` to return.",
                                self.tab
                            ),
                            SystemTone::Success,
                        );
                        self.role_toast = Some(format!("worktree {branch} active"));
                    }
                    Err(err) => self.push_system("worktree new failed", err.to_string(), SystemTone::Error),
                }
            }
            "switch" | "use" | "cd" => {
                let Some(target) = rest.get(1).copied().filter(|s| !s.trim().is_empty()) else {
                    self.push_system(
                        "usage: /worktree switch <name|main>",
                        "run `/worktree` to list worktrees",
                        SystemTone::Warning,
                    );
                    return;
                };
                match morpheus_runtime::resolve_worktree(&self.dir, target) {
                    Ok(wt) => {
                        let next_tab = if wt.is_main {
                            "main".to_string()
                        } else {
                            crate::sanitize_segment(
                                &format!("wt-{}", wt.path.file_name().and_then(|n| n.to_str()).unwrap_or(target)),
                                "wt",
                            )
                        };
                        let branch = wt.branch.clone().unwrap_or_else(|| "(detached)".into());
                        let path_display = wt.path.display().to_string();
                        self.switch_workspace_dir(wt.path, next_tab);
                        self.push_system(
                            format!("switched worktree: {branch}"),
                            format!("path   {path_display}\ntab    {}", self.tab),
                            SystemTone::Success,
                        );
                        self.role_toast = Some(format!("workspace -> {branch}"));
                    }
                    Err(err) => self.push_system("worktree switch", err.to_string(), SystemTone::Error),
                }
            }
            "remove" | "rm" | "delete" => {
                let Some(target) = rest.get(1).copied().filter(|s| !s.trim().is_empty()) else {
                    self.push_system(
                        "usage: /worktree remove <name> [--force]",
                        "refuses dirty worktrees unless --force is passed",
                        SystemTone::Warning,
                    );
                    return;
                };
                let force = rest.iter().skip(2).any(|a| *a == "--force" || *a == "-f");
                // If currently standing inside the worktree being removed, step back to main first.
                if let Ok(resolved) = morpheus_runtime::resolve_worktree(&self.dir, target) {
                    let cur = std::fs::canonicalize(&self.dir).unwrap_or_else(|_| self.dir.clone());
                    let tgt = std::fs::canonicalize(&resolved.path).unwrap_or(resolved.path);
                    if cur == tgt {
                        if let Ok(main_wt) = morpheus_runtime::resolve_worktree(&self.dir, "main") {
                            self.switch_workspace_dir(main_wt.path, "main".into());
                        }
                    }
                }
                match morpheus_runtime::remove_worktree(&self.dir, target, force) {
                    Ok(removed) => {
                        self.push_system(
                            "worktree removed",
                            format!("removed {}", removed.display()),
                            SystemTone::Success,
                        );
                    }
                    Err(err) => self.push_system("worktree remove failed", err.to_string(), SystemTone::Error),
                }
            }
            other => {
                self.push_system(
                    format!("unknown /worktree subcommand: {other}"),
                    "use /worktree [list|new <name> [base]|switch <name|main>|remove <name> [--force]]",
                    SystemTone::Warning,
                );
            }
        }
    }

    fn handle_mcp(&mut self, rest: &[&str]) {
        let sub = rest.first().copied().unwrap_or("list");
        match sub {
            "" | "list" => {
                let registry = self.mcp_registry();
                let query = rest.iter().skip(1).copied().collect::<Vec<_>>().join(" ");
                let mut body = if registry.is_empty() {
                    "No MCP servers found in ~/.config/morpheus, Claude Code, Codex, OpenCode, Pi, Antigravity, Reasonix, Copilot, Cursor, or the workspace.\n\nAdd one with:\n  /mcp add <name> -- <command> [args...]\n  /mcp add <name> --url https://example.test/mcp".to_string()
                } else {
                    let mut lines = registry.catalog(&query);
                    if lines.is_empty() {
                        lines.push(format!("no servers matched {query:?}"));
                    }
                    if lines.len() > 40 {
                        lines.truncate(40);
                        lines.push("... (filter with /mcp list <query>)".into());
                    }
                    lines.join("\n")
                };
                body.push_str(&format!(
                    "\n\n{} enabled · /mcp tools [server] for live tools · /mcp show <name> · /mcp import <name>\nThe default `free` role grants the `mcp` toolset; add `mcp` to another role's toolsets to expose these tools there.",
                    registry.enabled().count()
                ));
                if !morpheus_runtime::is_workspace_trusted(&self.dir) {
                    body.push_str("\nworkspace is untrusted: workspace MCP configs are ignored (run `morpheus trust`)");
                }
                self.push_system(
                    format!("mcp servers ({})", registry.len()),
                    body,
                    SystemTone::Accent,
                );
            }
            "show" => {
                let name = rest[1..].join(" ");
                if name.trim().is_empty() {
                    self.push_system("usage: /mcp show <name>", "list names with /mcp", SystemTone::Warning);
                    return;
                }
                let registry = self.mcp_registry();
                let Some(server) = registry.get(name.trim()) else {
                    self.push_system(
                        "unknown MCP server",
                        format!("no server named {:?}; /mcp lists {} discovered servers", name.trim(), registry.len()),
                        SystemTone::Error,
                    );
                    return;
                };
                let mut lines = vec![
                    format!("transport  {}", server.effective_transport().label()),
                    format!("endpoint   {}", server.display_endpoint()),
                    format!("enabled    {}", if server.enabled { "yes" } else { "no" }),
                    format!("sources    {}", server.source_label()),
                    format!("config     {}", server.source_path.display()),
                ];
                if let Some(cwd) = &server.cwd {
                    lines.push(format!("cwd        {}", cwd.display()));
                }
                if !server.env.is_empty() {
                    lines.push(format!(
                        "env        {}",
                        server.env.keys().cloned().collect::<Vec<_>>().join(", ")
                    ));
                }
                if !server.headers.is_empty() {
                    lines.push(format!(
                        "headers    {}",
                        server.headers.keys().cloned().collect::<Vec<_>>().join(", ")
                    ));
                }
                self.push_system(
                    format!("mcp · {}", server.name),
                    lines.join("\n"),
                    SystemTone::Accent,
                );
            }
            "tools" | "probe" => {
                let server = rest.get(1).map(|server| (*server).to_string());
                let dir = self.dir.clone();
                let home = std::env::var_os("HOME").map(PathBuf::from);
                let trusted = morpheus_runtime::is_workspace_trusted(&dir);
                let title = match server.as_deref() {
                    Some(server) => format!("mcp tools · {server}"),
                    None => "mcp tools".into(),
                };
                self.spawn_mcp_task(title, move || {
                    let manager = McpManager::new(McpRegistry::discover(
                        Some(&dir),
                        home.as_deref(),
                        trusted,
                    ));
                    let probes = match server.as_deref() {
                        Some(server) => match manager.list_server_tools(server) {
                            Ok(tools) => vec![(server.to_string(), Ok(tools))],
                            Err(error) => vec![(server.to_string(), Err(error))],
                        },
                        None => manager.probe_tools(),
                    };
                    let mut lines = Vec::new();
                    let mut total = 0usize;
                    let mut failures = 0usize;
                    for (server, result) in probes {
                        match result {
                            Ok(tools) => {
                                total += tools.len();
                                for tool in tools {
                                    let kind = if tool.read_only { "read-only" } else { "write" };
                                    let description = if tool.description.trim().is_empty() {
                                        "(no description)".to_string()
                                    } else {
                                        truncate_chars(tool.description.trim(), 160)
                                    };
                                    lines.push(format!(
                                        "{server} · {:<26} {kind:<9} {description}",
                                        tool.name
                                    ));
                                }
                            }
                            Err(error) => {
                                failures += 1;
                                lines.push(format!("{server} · ERROR {error}"));
                            }
                        }
                    }
                    let tone = if total > 0 {
                        SystemTone::Success
                    } else if failures > 0 {
                        SystemTone::Error
                    } else {
                        SystemTone::Warning
                    };
                    let body = if lines.is_empty() {
                        "No enabled MCP servers returned tools. Check /mcp and /mcp show <name>.".to_string()
                    } else {
                        if lines.len() > 120 {
                            lines.truncate(120);
                            lines.push("... (tool list truncated; /mcp tools <server> narrows it)".into());
                        }
                        lines.join("\n")
                    };
                    (body, tone)
                });
            }
            "call" => {
                let Some(server) = rest.get(1).copied() else {
                    self.push_system(
                        "usage: /mcp call <server> <tool> [json-args]",
                        "Example: /mcp call context7 resolve-library-id {\"libraryName\":\"tokio\"}",
                        SystemTone::Warning,
                    );
                    return;
                };
                let Some(tool) = rest.get(2).copied() else {
                    self.push_system("usage: /mcp call <server> <tool> [json-args]", "missing tool name", SystemTone::Warning);
                    return;
                };
                let args = if rest.len() > 3 {
                    rest[3..].join(" ")
                } else {
                    "{}".to_string()
                };
                let arguments: serde_json::Value = match serde_json::from_str::<serde_json::Value>(&args) {
                    Ok(value) if value.is_object() => value,
                    Ok(_) => {
                        self.push_system("mcp call", "arguments must be a JSON object", SystemTone::Warning);
                        return;
                    }
                    Err(error) => {
                        self.push_system("mcp call", format!("invalid JSON arguments: {error}"), SystemTone::Warning);
                        return;
                    }
                };
                let dir = self.dir.clone();
                let home = std::env::var_os("HOME").map(PathBuf::from);
                let trusted = morpheus_runtime::is_workspace_trusted(&dir);
                let server_owned = server.to_string();
                let tool_owned = tool.to_string();
                let title = format!("mcp call · {server} {tool}");
                self.spawn_mcp_task(title, move || {
                    let manager = McpManager::new(McpRegistry::discover(
                        Some(&dir),
                        home.as_deref(),
                        trusted,
                    ));
                    match manager.call_raw(&server_owned, &tool_owned, arguments) {
                        Ok(result) => {
                            let mut body = truncate_chars(&result.content, 8_000);
                            if !result.images.is_empty() {
                                body.push_str(&format!("\n[{} image(s) returned]", result.images.len()));
                            }
                            (
                                body,
                                if result.is_error { SystemTone::Error } else { SystemTone::Success },
                            )
                        }
                        Err(error) => (error.to_string(), SystemTone::Error),
                    }
                });
            }
            "add" => {
                let mut name: Option<String> = None;
                let mut url: Option<String> = None;
                let mut transport: Option<McpTransport> = None;
                let mut env = BTreeMap::new();
                let mut headers = BTreeMap::new();
                let mut workspace = false;
                let mut command: Vec<String> = Vec::new();
                let mut index = 1usize;
                while index < rest.len() {
                    match rest[index] {
                        "--url" => {
                            index += 1;
                            url = rest.get(index).map(|value| (*value).to_string());
                        }
                        "--transport" => {
                            index += 1;
                            transport = rest.get(index).and_then(|value| match value.to_ascii_lowercase().as_str() {
                                "stdio" => Some(McpTransport::Stdio),
                                "http" | "streamable-http" => Some(McpTransport::Http),
                                "sse" => Some(McpTransport::Sse),
                                _ => None,
                            });
                        }
                        "--env" | "--header" => {
                            let header = rest[index] == "--header";
                            index += 1;
                            if let Some(pair) = rest.get(index) {
                                if let Some((key, value)) = pair.split_once('=') {
                                    if header {
                                        headers.insert(key.to_string(), value.to_string());
                                    } else {
                                        env.insert(key.to_string(), value.to_string());
                                    }
                                } else {
                                    let flag = if header { "--header" } else { "--env" };
                                    self.push_system(
                                        "mcp add",
                                        format!("{flag} expects KEY=VALUE, got {pair:?}"),
                                        SystemTone::Warning,
                                    );
                                    return;
                                }
                            }
                        }
                        "--workspace" => workspace = true,
                        "--" => {
                            command.extend(rest[index + 1..].iter().map(|value| (*value).to_string()));
                            break;
                        }
                        value if name.is_none() => name = Some(value.to_string()),
                        value => command.push(value.to_string()),
                    }
                    index += 1;
                }
                let Some(name) = name else {
                    self.push_system(
                        "usage: /mcp add <name> -- <command> [args...]",
                        "or: /mcp add <name> --url https://example.test/mcp [--transport http|sse]",
                        SystemTone::Warning,
                    );
                    return;
                };
                if command.is_empty() && url.is_none() {
                    self.push_system(
                        "mcp add",
                        "provide a command after `--` (stdio) or a --url (http/sse)",
                        SystemTone::Warning,
                    );
                    return;
                }
                let inferred = transport.or_else(|| {
                    if url.is_some() {
                        Some(McpTransport::Http)
                    } else if !command.is_empty() {
                        Some(McpTransport::Stdio)
                    } else {
                        None
                    }
                });
                let mut command = command.into_iter();
                let server = McpServer {
                    name: name.clone(),
                    transport: inferred,
                    command: command.next(),
                    args: command.collect(),
                    env,
                    cwd: None,
                    url,
                    headers,
                    enabled: true,
                    startup_timeout_ms: None,
                    call_timeout_ms: None,
                    source: String::new(),
                    sources: Vec::new(),
                    source_path: PathBuf::new(),
                };
                let Some(path) = self.mcp_config_path(workspace) else {
                    self.push_system("mcp add", "cannot resolve the Morpheus config directory", SystemTone::Error);
                    return;
                };
                let mut config = match McpConfigFile::load(&path) {
                    Ok(config) => config,
                    Err(error) => {
                        self.push_system("mcp add", error.to_string(), SystemTone::Error);
                        return;
                    }
                };
                config.upsert(server);
                match config.save(&path) {
                    Ok(()) => {
                        morpheus_runtime::clear_mcp_caches();
                        let mut body = format!("saved to {}", path.display());
                        if workspace && !morpheus_runtime::is_workspace_trusted(&self.dir) {
                            body.push_str("\nworkspace is not trusted; run `morpheus trust` before it loads");
                        }
                        self.push_system(format!("mcp · {name}"), body, SystemTone::Success);
                    }
                    Err(error) => self.push_system("mcp add failed", error.to_string(), SystemTone::Error),
                }
            }
            "remove" | "import" | "enable" | "disable" | "reload" => {
                if sub == "reload" {
                    morpheus_runtime::clear_mcp_caches();
                    self.role_toast = Some("mcp: cleared live sessions and tool cache".into());
                    return;
                }
                let name = rest[1..].join(" ");
                if name.trim().is_empty() {
                    self.push_system(
                        format!("usage: /mcp {sub} <name>"),
                        "list names with /mcp",
                        SystemTone::Warning,
                    );
                    return;
                }
                let workspace = rest.contains(&"--workspace");
                let name = name.replace("--workspace", "");
                let name = name.trim().to_string();
                if sub == "import" {
                    let registry = self.mcp_registry();
                    let Some(server) = registry.get(&name).cloned() else {
                        self.push_system(
                            "unknown MCP server",
                            format!("no server named {name:?}; /mcp lists what is available"),
                            SystemTone::Error,
                        );
                        return;
                    };
                    let Some(path) = self.mcp_config_path(workspace) else {
                        self.push_system("mcp import", "cannot resolve the Morpheus config directory", SystemTone::Error);
                        return;
                    };
                    let mut config = match McpConfigFile::load(&path) {
                        Ok(config) => config,
                        Err(error) => {
                            self.push_system("mcp import", error.to_string(), SystemTone::Error);
                            return;
                        }
                    };
                    config.upsert(server);
                    match config.save(&path) {
                        Ok(()) => {
                            morpheus_runtime::clear_mcp_caches();
                            let mut body = format!("{name} -> {}", path.display());
                            if workspace && !morpheus_runtime::is_workspace_trusted(&self.dir) {
                                body.push_str("\nworkspace is not trusted; run `morpheus trust` before it loads");
                            }
                            self.push_system("mcp · imported", body, SystemTone::Success);
                        }
                        Err(error) => self.push_system("mcp import failed", error.to_string(), SystemTone::Error),
                    }
                    return;
                }
                let Some(path) = self.mcp_config_path(workspace) else {
                    self.push_system("mcp", "cannot resolve the Morpheus config directory", SystemTone::Error);
                    return;
                };
                let mut config = match McpConfigFile::load(&path) {
                    Ok(config) => config,
                    Err(error) => {
                        self.push_system("mcp", error.to_string(), SystemTone::Error);
                        return;
                    }
                };
                match sub {
                    "remove" => {
                        if !config.remove(&name) {
                            self.push_system(
                                "not in Morpheus config",
                                format!("{name:?} is not declared in {}; foreign harness configs are read-only", path.display()),
                                SystemTone::Warning,
                            );
                            return;
                        }
                    }
                    "enable" | "disable" => {
                        if self.mcp_registry().get(&name).is_none() {
                            self.push_system(
                                "unknown MCP server",
                                format!("no server named {name:?}; /mcp lists what is available"),
                                SystemTone::Error,
                            );
                            return;
                        }
                        config.set_enabled(&name, sub == "enable");
                    }
                    _ => {}
                }
                match config.save(&path) {
                    Ok(()) => {
                        morpheus_runtime::clear_mcp_caches();
                        self.push_system(
                            format!("mcp · {sub}"),
                            format!("{name} -> {}", path.display()),
                            SystemTone::Success,
                        );
                    }
                    Err(error) => self.push_system("mcp update failed", error.to_string(), SystemTone::Error),
                }
            }
            "help" | "?" => {
                self.push_system(
                    "mcp commands",
                    "/mcp [list]                      servers discovered in every harness\n/mcp show <name>                 transport, sources, and config path\n/mcp tools [server]              connect and list live tools\n/mcp call <server> <tool> [json]  invoke one tool\n/mcp add <name> -- <cmd...>       add a stdio server to ~/.config/morpheus/mcp.toml\n/mcp add <name> --url <url>       add a streamable-HTTP server\n/mcp import <name>                copy a foreign server into Morpheus config\n/mcp remove|enable|disable <name> edit Morpheus config\n/mcp reload                       drop live sessions and re-list tools",
                    SystemTone::Accent,
                );
            }
            other => {
                self.push_system(
                    "unknown mcp command",
                    format!("/mcp {other} is not a subcommand; use /mcp help"),
                    SystemTone::Warning,
                );
            }
        }
    }

    fn handle_slash(&mut self, raw: &str) {
        let mut parts = raw.split_whitespace();
        let cmd = parts.next().unwrap_or("");
        let rest: Vec<&str> = parts.collect();

        match cmd {
            "quit" | "exit" | "q" => {
                self.should_quit = true;
            }
            "new" => {
                let raw_name = rest.join("-");
                let next_tab = if raw_name.trim().is_empty() {
                    let secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    format!("tab-{:x}", secs & 0xfffff)
                } else {
                    crate::sanitize_segment(&raw_name, "tab")
                };
                self.tab = next_tab;
                self.clear_entries();
                self.resumed_context = None;
                self.last_prompt = None;
                self.last_prompt_images.clear();
                self.attached_images.clear();
                self.queued_prompts.clear();
                self.reset_cli_session();
                self.reset_warm_acp();
                self.fuel = self.max_fuel;
                self.refresh_meta();
                self.session_index.refresh(&self.state_dir, &self.host);
                self.prewarm_acp();
                self.role_toast = Some(format!("new session · tab {}", self.tab));
            }
            "fork" => {
                let raw_name = rest.join("-");
                let fork_tab = if raw_name.trim().is_empty() {
                    let secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    format!("{}-fork-{:x}", self.tab, secs & 0xfff)
                } else {
                    crate::sanitize_segment(&raw_name, "fork")
                };
                self.branches.push(SavedBranch {
                    tab: self.tab.clone(),
                    entries: self.entries.clone(),
                    archived_turns: self.archived_turns,
                });
                let old_tab = self.tab.clone();
                self.tab = fork_tab;
                let dump_note = if let Some((dump, turns)) =
                    self.build_full_context_dump(&self.harness, &self.harness)
                {
                    self.resumed_context = Some(dump);
                    format!(" ({turns} turns carried forward)")
                } else {
                    String::new()
                };
                self.reset_cli_session();
                self.reset_warm_acp();
                self.refresh_meta();
                self.prewarm_acp();
                self.push_system(
                    "forked session",
                    format!("{old_tab} -> {}{dump_note}\nUse /tree to switch back anytime.", self.tab),
                    SystemTone::Success,
                );
            }
            "tree" => {
                let rows = build_tree_rows(self);
                self.tree_modal = Some(TreeModal::open(&rows, &rest.join(" ")));
            }
            "settings" | "config" => {
                self.settings_modal = Some(SettingsModal { selected: 0 });
            }
            "mouse" => {
                self.mouse_capture = match rest.first().copied() {
                    Some("on") | Some("true") | Some("1") => true,
                    Some("off") | Some("false") | Some("0") => false,
                    _ => !self.mouse_capture,
                };
                self.mouse_capture_explicit = true;
                self.save_prefs();
                self.role_toast = Some(if self.mouse_capture {
                    "mouse capture: on (in-app wheel & click · hold Shift to select text)".into()
                } else {
                    "mouse capture: off (native terminal text select & copy/paste)".into()
                });
            }
            "permission" => {
                let requested = rest.first().copied().unwrap_or("");
                if requested.is_empty() {
                    self.push_system(
                        "permission",
                        format!(
                            "current  {}\n\nreject  read-only; approvals are refused\nask     surface approval cards where the harness supports them; native CLIs fail closed\nallow   YOLO: auto-approve tools and pass harness bypass flags; agent ask-questions still surface a card\n\nUse /permission reject|ask|allow",
                            self.permission.label()
                        ),
                        SystemTone::Accent,
                    );
                    return;
                }
                match PermissionPosture::parse(requested) {
                    Some(next) => {
                        self.set_permission(next);
                        self.push_system(
                            "permission",
                            format!(
                                "set to {}{}",
                                next.label(),
                                if next == PermissionPosture::Allow {
                                    "  (YOLO · tools auto-approve; ask-questions still surface)"
                                } else {
                                    ""
                                }
                            ),
                            if next == PermissionPosture::Allow {
                                SystemTone::Warning
                            } else {
                                SystemTone::Success
                            },
                        );
                    }
                    None => self.push_system(
                        "permission",
                        "usage: /permission reject|ask|allow",
                        SystemTone::Warning,
                    ),
                }
            }
            "profile" | "mem" => {
                let raw_name = rest.join("-");
                if raw_name.trim().is_empty() {
                    let profiles = list_memory_profiles();
                    let dir_key = canonical_dir_key(&self.dir);
                    let list: Vec<String> = profiles
                        .iter()
                        .map(|name| {
                            let marker = if name == &self.memory_profile { "▸ " } else { "  " };
                            let path = memory_profile_dir(name, &self.dir);
                            format!("{marker}{name:<18} {}", path.display())
                        })
                        .collect();
                    self.push_system(
                        format!("memory profiles (active: {})", self.memory_profile),
                        format!(
                            "dir  {dir_key}\n\n{}\n\nSwitch or create: /profile <name>  (or /profile default)\nRemembered automatically per directory.",
                            list.join("\n")
                        ),
                        SystemTone::Accent,
                    );
                    return;
                }
                let next_name = crate::sanitize_segment(&raw_name, "default");
                let prev = self.memory_profile.clone();
                self.memory_profile = next_name.clone();
                self.state_dir = memory_profile_dir(&next_name, &self.dir);
                let _ = std::fs::create_dir_all(&self.state_dir);
                let dir_key = canonical_dir_key(&self.dir);
                self.dir_profiles.insert(dir_key.clone(), next_name.clone());
                self.save_prefs();
                self.reset_cli_session();
                self.session_index = SessionIndex::start(&self.state_dir, &self.host);
                self.refresh_meta();
                self.push_system(
                    "memory profile switched",
                    format!(
                        "{prev} -> {next_name}\nstore  {}\npinned for {dir_key}\nresume index reloaded for this profile",
                        self.state_dir.display()
                    ),
                    SystemTone::Success,
                );
            }
            "team" => {
                let Some(slot_arg) = rest.first().copied() else {
                    self.open_team_modal();
                    return;
                };
                if matches!(slot_arg, "status" | "show" | "list") {
                    let sup = self
                        .orchestrator_team
                        .supervisor
                        .as_ref()
                        .map(RoleBinding::label)
                        .unwrap_or_else(|| format!("{}/{} (current)", self.harness, self.model));
                    let imp = self
                        .orchestrator_team
                        .implementer
                        .as_ref()
                        .map(RoleBinding::label)
                        .unwrap_or_else(|| "(unset · uses active harness/model)".into());
                    let rev = self
                        .orchestrator_team
                        .reviewer
                        .as_ref()
                        .map(RoleBinding::label)
                        .unwrap_or_else(|| "(unset · uses active harness/model)".into());
                    self.push_system(
                        "orchestrator team",
                        format!(
                            "supervisor   {sup}\nimplementer  {imp}\nreviewer     {rev}\n\nOpen interactive UI:               /team\nSet a slot to your current model:  /team <supervisor|implementer|reviewer>\nOr set explicitly:                 /team implementer reasonix/deepseek-flash\nClear a slot:                      /team <slot> clear"
                        ),
                        SystemTone::Accent,
                    );
                    return;
                }
                if slot_arg == "clear" {
                    let target = rest.get(1).copied();
                    match target {
                        Some("supervisor" | "orchestrator") => {
                            self.orchestrator_team.supervisor = None;
                            self.save_prefs();
                            self.push_system("orchestrator team", "cleared supervisor slot", SystemTone::Success);
                        }
                        Some("implementer") => {
                            self.orchestrator_team.implementer = None;
                            self.save_prefs();
                            self.push_system("orchestrator team", "cleared implementer slot", SystemTone::Success);
                        }
                        Some("reviewer") => {
                            self.orchestrator_team.reviewer = None;
                            self.save_prefs();
                            self.push_system("orchestrator team", "cleared reviewer slot", SystemTone::Success);
                        }
                        None | Some("all") => {
                            self.orchestrator_team = OrchestratorTeam::default();
                            self.save_prefs();
                            self.push_system("orchestrator team", "cleared all team slots", SystemTone::Success);
                        }
                        Some(other) => {
                            self.push_system(
                                "usage",
                                format!("unknown slot '{other}' · expected supervisor, implementer, reviewer, or all"),
                                SystemTone::Warning,
                            );
                        }
                    }
                    return;
                }
                let slot_enum = match slot_arg {
                    "supervisor" | "orchestrator" => TeamSlot::Supervisor,
                    "implementer" => TeamSlot::Implementer,
                    "reviewer" => TeamSlot::Reviewer,
                    _ => {
                        self.push_system(
                            "usage",
                            "/team [supervisor|implementer|reviewer] [harness/model|clear] (or /team for UI)",
                            SystemTone::Warning,
                        );
                        return;
                    }
                };
                if matches!(rest.get(1).copied(), Some("clear" | "unset" | "none")) {
                    self.orchestrator_team.set(slot_enum, None);
                    self.save_prefs();
                    self.push_system(
                        "orchestrator team updated",
                        format!("{} -> (unset)", slot_enum.name()),
                        SystemTone::Success,
                    );
                    return;
                }
                let binding = if let Some(spec_str) = rest.get(1) {
                    let Some((h, m)) = spec_str.split_once('/') else {
                        self.push_system(
                            "team",
                            "expected <harness>/<model>, e.g. /team implementer reasonix/deepseek-flash",
                            SystemTone::Warning,
                        );
                        return;
                    };
                    let Ok(spec) = adapter_for(h) else {
                        self.push_system("team", format!("unknown harness '{h}'"), SystemTone::Error);
                        return;
                    };
                    let tier = morpheus_runtime::models::resolve_model_tier(m, Some(&self.dir));
                    RoleBinding {
                        harness: spec.name.to_string(),
                        model: m.to_string(),
                        model_tier: theme::model_tier_label(tier).to_string(),
                        provider: None,
                    }
                } else {
                    self.current_binding()
                };
                let label = binding.label();
                self.orchestrator_team.set(slot_enum, Some(binding.clone()));
                if slot_enum == TeamSlot::Supervisor && self.role == "orchestrator" {
                    self.apply_role_binding(&binding);
                }
                self.save_prefs();
                self.push_system(
                    "orchestrator team updated",
                    format!("{} -> {label}", slot_enum.name()),
                    SystemTone::Success,
                );
            }
            "skills" => {
                if rest.first().copied() == Some("clear") {
                    let had = self.pending_skill.take().is_some();
                    self.role_toast = Some(if had {
                        "cleared queued skill".into()
                    } else {
                        "no skill was queued".into()
                    });
                    return;
                }
                if rest.first().copied() == Some("use") {
                    let name = rest[1..].join(" ");
                    if name.trim().is_empty() {
                        self.push_system(
                            "usage: /skills use <name>",
                            "list names with /skills",
                            SystemTone::Warning,
                        );
                        return;
                    }
                    let registry = morpheus_runtime::SkillRegistry::discover_for(Some(&self.dir));
                    match registry.get(name.trim()) {
                        Some(skill) => {
                            let label = format!("{} · {}", skill.name, skill.source);
                            self.pending_skill =
                                Some((skill.name.clone(), skill.prompt_block()));
                            self.role_toast = Some(format!(
                                "skill queued for next prompt: {label}"
                            ));
                        }
                        None => self.push_system(
                            "unknown skill",
                            format!(
                                "no skill named {:?}; /skills lists {} discovered skills",
                                name.trim(),
                                registry.len()
                            ),
                            SystemTone::Error,
                        ),
                    }
                    return;
                }
                if rest.first().copied() == Some("show") {
                    let name = rest[1..].join(" ");
                    let registry = morpheus_runtime::SkillRegistry::discover_for(Some(&self.dir));
                    match registry.get(name.trim()) {
                        Some(skill) => {
                            let body = truncate_chars(skill.body.trim(), 4_000);
                            self.push_system(
                                format!("skill · {}", skill.name),
                                format!(
                                    "source   {}\npath     {}\nsha256   {}\nallowed  {}\n\n{}",
                                    skill.source,
                                    skill.path.display(),
                                    skill.sha256,
                                    skill.allowed_tools.as_deref().unwrap_or("(none)"),
                                    body
                                ),
                                SystemTone::Accent,
                            );
                        }
                        None => self.push_system(
                            "unknown skill",
                            format!("no skill named {:?}", name.trim()),
                            SystemTone::Error,
                        ),
                    }
                    return;
                }
                let query = rest.join(" ").to_lowercase();
                let skills = discover_installed_skills(&self.dir);
                let filtered: Vec<&(String, String, String)> = skills
                    .iter()
                    .filter(|(name, desc, src)| {
                        query.is_empty()
                            || name.to_lowercase().contains(&query)
                            || desc.to_lowercase().contains(&query)
                            || src.to_lowercase().contains(&query)
                    })
                    .collect();
                if filtered.is_empty() {
                    self.push_system(
                        "skills",
                        if query.is_empty() {
                            "no SKILL.md skills found in ~/.agents/skills, ~/.claude/skills, ~/.pi/agent/skills, or ~/.gemini/".into()
                        } else {
                            format!("no skills matched '{query}'")
                        },
                        SystemTone::Warning,
                    );
                } else {
                    let mut lines: Vec<String> = filtered
                        .iter()
                        .take(30)
                        .map(|(name, desc, src)| format!("{name:<28} [{src}]  {desc}"))
                        .collect();
                    if filtered.len() > 30 {
                        lines.push(format!("... and {} more (filter with /skills <query>)", filtered.len() - 30));
                    }
                    self.push_system(
                        format!("skills ({})", filtered.len()),
                        lines.join("\n"),
                        SystemTone::Accent,
                    );
                }
            }
            "mcp" => {
                self.handle_mcp(&rest);
            }
            "rules" => {
                let files = morpheus_runtime::discover_project_instructions(&self.dir);
                let trusted = morpheus_runtime::is_workspace_trusted(&self.dir);
                if files.is_empty() {
                    self.push_system(
                        "project rules (0)",
                        "No AGENTS.md, CLAUDE.md, GEMINI.md, .cursorrules, or .github/copilot-instructions.md found in this workspace.",
                        SystemTone::Accent,
                    );
                } else {
                    let mut lines: Vec<String> = files
                        .iter()
                        .map(|f| {
                            let short = &f.sha256[..10.min(f.sha256.len())];
                            let trunc = if f.truncated { " (truncated)" } else { "" };
                            format!(
                                "{:<32} [{:<12}]  {:>6} B  sha256:{short}{trunc}",
                                f.relative_path, f.source, f.bytes
                            )
                        })
                        .collect();
                    lines.push(String::new());
                    if trusted {
                        lines.push(
                            "active: injected into the built-in `morpheus` system prompt (skipped under /freehand)."
                                .into(),
                        );
                    } else {
                        lines.push(
                            "workspace is untrusted: rules are listed only and NOT injected until you run `morpheus trust`."
                                .into(),
                        );
                    }
                    self.push_system(
                        format!("project rules ({})", files.len()),
                        lines.join("\n"),
                        if trusted { SystemTone::Success } else { SystemTone::Warning },
                    );
                }
            }
            "diff" => {
                self.handle_diff(&rest);
            }
            "undo" => {
                self.handle_undo(&rest);
            }
            "worktree" | "wt" => {
                self.handle_worktree(&rest);
            }
            "copy" => {
                let last_reply = self.entries.iter().rev().find_map(|e| match e {
                    EntryKind::Assistant { text, .. }
                    | EntryKind::ReplayedAssistant { text, .. } => {
                        let t = text.as_str();
                        (!t.trim().is_empty()).then_some(t)
                    }
                    _ => None,
                });
                let Some(text) = last_reply else {
                    self.push_system("copy", "no assistant reply to copy yet", SystemTone::Warning);
                    return;
                };
                let chars = text.chars().count();
                match copy_to_clipboard(text) {
                    Ok(method) => {
                        self.role_toast = Some(format!("copied {chars} chars via {method}"));
                    }
                    Err(err) => {
                        self.push_system("copy failed", err, SystemTone::Error);
                    }
                }
            }
            "image" | "attach" => {
                let arg = rest.join(" ");
                let trimmed = arg.trim();
                if trimmed.is_empty() {
                    self.push_system(
                        "attach image",
                        "Press Ctrl+V (or Alt+V) to paste an image directly from the clipboard,\ndrag-and-drop an image file into the terminal, or run:\n  /image <path>   attach a PNG/JPG/WebP/GIF file\n  /image clear    clear pending attached images",
                        SystemTone::Accent,
                    );
                    return;
                }
                if trimmed.eq_ignore_ascii_case("clear") {
                    for img in self.attached_images.drain(..) {
                        self.input = self.input.replace(&img.tag, "");
                    }
                    self.cursor = self.cursor.min(self.input.len());
                    self.role_toast = Some("cleared attached images".into());
                    return;
                }
                let Some(path) = resolve_user_path(trimmed, &self.dir) else {
                    self.push_system(
                        "attach image failed",
                        format!("file not found: {trimmed}"),
                        SystemTone::Error,
                    );
                    return;
                };
                if let Err(err) = self.attach_image_from_path(&path) {
                    self.push_system("attach image failed", err, SystemTone::Error);
                }
            }
            "export" => {
                let target = if rest.is_empty() {
                    self.dir.join(format!("morpheus-{}.md", self.tab))
                } else {
                    let p = PathBuf::from(rest.join(" "));
                    if p.is_absolute() { p } else { self.dir.join(p) }
                };
                let md = export_transcript_markdown(&self.tab, &self.harness, &self.model, &self.entries);
                match std::fs::write(&target, md) {
                    Ok(()) => {
                        self.push_system(
                            "exported",
                            format!("saved transcript to {}", target.display()),
                            SystemTone::Success,
                        );
                    }
                    Err(err) => {
                        self.push_system("export failed", err.to_string(), SystemTone::Error);
                    }
                }
            }
            "name" | "rename" => {
                let raw_name = rest.join("-");
                if raw_name.trim().is_empty() {
                    self.push_system(
                        "usage",
                        format!("/name <tab-name>  (current: {})", self.tab),
                        SystemTone::Warning,
                    );
                    return;
                }
                let prev = self.tab.clone();
                self.tab = crate::sanitize_segment(&raw_name, "main");
                self.refresh_meta();
                self.role_toast = Some(format!("tab renamed: {prev} -> {}", self.tab));
            }
            "compact" => {
                let focus = rest.join(" ");
                let Some((compacted, turns, before_chars)) =
                    build_compacted_context(&self.entries, &self.harness, &focus)
                else {
                    self.push_system("compact", "no conversation turns to compact yet", SystemTone::Warning);
                    return;
                };
                let after_chars = compacted.len();
                self.resumed_context = Some(compacted);
                self.reset_cli_session();
                self.reset_warm_acp();
                self.prewarm_acp();
                self.push_system(
                    "context compacted",
                    format!(
                        "{turns} turns compacted ({before_chars} -> {after_chars} chars) · warm session reset.\nYour next message will carry the compacted summary forward."
                    ),
                    SystemTone::Success,
                );
            }
            "reload" => {
                let custom_count = reload_custom_harnesses(Some(&self.dir));
                if let Ok(palette) = TuiPalette::resolve(&self.dir, Some(&self.palette.name)) {
                    self.palette = palette;
                }
                self.rebuild_rendered_entries();
                self.model_catalog.refresh();
                self.refresh_harness_commands();
                self.refresh_meta();
                self.role_toast = Some(if custom_count > 0 {
                    format!("reloaded profiles, theme, model catalog & {custom_count} custom harness(es)")
                } else {
                    "reloaded profiles, theme, and model catalog".into()
                });
            }
            "auth" => {
                match rest.first().copied() {
                    Some("login") => {
                        let target = rest.get(1).copied().unwrap_or(self.harness.as_str()).to_string();
                        let pi_prov = rest.get(2).copied().map(str::to_string);
                        self.trigger_auth_login(&target, pi_prov.as_deref(), false);
                    }
                    Some("logout") => {
                        let target = rest.get(1).copied().unwrap_or(self.harness.as_str()).to_string();
                        let pi_prov = rest.get(2).copied().map(str::to_string);
                        self.trigger_auth_logout(&target, pi_prov.as_deref(), false, false);
                    }
                    Some("switch") => {
                        let target = rest.get(1).copied().unwrap_or(self.harness.as_str()).to_string();
                        let pi_prov = rest.get(2).copied().map(str::to_string);
                        self.trigger_auth_logout(&target, pi_prov.as_deref(), true, true);
                    }
                    _ => self.open_auth_modal(),
                }
            }
            "login" => {
                if rest.is_empty() {
                    self.open_auth_modal();
                } else {
                    let target = rest[0].to_string();
                    let pi_prov = rest.get(1).copied().map(str::to_string);
                    self.trigger_auth_login(&target, pi_prov.as_deref(), false);
                }
            }
            "logout" => {
                if rest.is_empty() {
                    self.open_auth_modal();
                } else {
                    let target = rest[0].to_string();
                    let pi_prov = rest.get(1).copied().map(str::to_string);
                    self.trigger_auth_logout(&target, pi_prov.as_deref(), false, false);
                }
            }
            "switch-account" | "switch_account" | "account" => {
                let target = rest.first().copied().unwrap_or(self.harness.as_str()).to_string();
                let pi_prov = rest.get(1).copied().map(str::to_string);
                self.trigger_auth_logout(&target, pi_prov.as_deref(), true, true);
            }
            "clear" => {
                self.clear_entries();
                self.reset_cli_session();
            }
            "inspect" | "inspector" => {
                self.show_inspector = match rest.first().copied() {
                    Some("on") => true,
                    Some("off") => false,
                    _ => !self.show_inspector,
                };
                if self.show_inspector {
                    self.refresh_meta();
                }
            }
            "view" | "context-view" => {
                let target = match rest.first().copied() {
                    Some("full") | Some("history") | Some("all") => Some(HistoryViewMode::Full),
                    Some("agent") | Some("context") | Some("wire") | Some("handoff") => {
                        Some(HistoryViewMode::AgentContext)
                    }
                    _ => None,
                };
                self.toggle_history_view(target);
            }
            "steer" | "force" | "send" => {
                let msg = rest.join(" ");
                let trimmed = msg.trim();
                if !trimmed.is_empty() {
                    if self.is_busy() {
                        self.cancel_active_turn(true, "steered");
                        self.role_toast = Some("interrupted active turn · force-sent message".into());
                    }
                    self.failover_used_for_turn = false;
                    self.dispatch_prompt(trimmed.to_string());
                } else {
                    self.force_send();
                }
            }
            "dry-run" | "dry" => {
                self.dry_run = match rest.first().copied() {
                    Some("on") => true,
                    Some("off") => false,
                    _ => !self.dry_run,
                };
                self.push_system(
                    "dry-run",
                    if self.dry_run {
                        "enabled (gate & preview without dispatching)"
                    } else {
                        "disabled (live dispatch)"
                    },
                    SystemTone::Accent,
                );
            }
            "theme" => {
                if let Some(name) = rest.first() {
                    match TuiPalette::resolve(&self.dir, Some(name)) {
                        Ok(palette) => {
                            let loaded = palette.name.clone();
                            self.palette = palette;
                            self.rebuild_rendered_entries();
                            self.save_prefs();
                            self.push_system(
                                "theme",
                                format!("switched to {loaded}"),
                                SystemTone::Success,
                            );
                        }
                        Err(err) => self.push_system("theme", err, SystemTone::Error),
                    }
                } else {
                    let list = available_themes(&self.dir).join(" · ");
                    self.push_system(
                        format!("themes (active: {})", self.palette.name),
                        format!(
                            "{list}\n\nDrop any .toml palette into .morpheus/themes/ or ~/.config/morpheus/themes/ and run /theme <name>."
                        ),
                        SystemTone::Accent,
                    );
                }
            }
            "resume" => {
                let query = rest.join(" ");
                self.open_resume_picker(query);
            }
            "model" | "models" => {
                let query = rest.join(" ");
                let picker = ModelPicker::open_from(&self.model_catalog, query.clone());
                if !query.is_empty() {
                    let matches = picker.filtered();
                    if let Some(exact) = matches
                        .iter()
                        .find(|m| m.full_label().eq_ignore_ascii_case(&query) || m.model_id.eq_ignore_ascii_case(&query))
                    {
                        let choice = ModelChoice {
                            harness: exact.harness.clone(),
                            adapter_tier: exact.adapter_tier,
                            model_id: exact.model_id.clone(),
                            provider: exact.provider.clone(),
                            tier: exact.tier,
                            source: exact.source.clone(),
                            display_name: exact.display_name.clone(),
                            available: exact.available,
                            note: exact.note.clone(),
                        };
                        self.apply_model_choice(choice);
                        return;
                    }
                    if matches.len() == 1 {
                        let m = matches[0];
                        let choice = ModelChoice {
                            harness: m.harness.clone(),
                            adapter_tier: m.adapter_tier,
                            model_id: m.model_id.clone(),
                            provider: m.provider.clone(),
                            tier: m.tier,
                            source: m.source.clone(),
                            display_name: m.display_name.clone(),
                            available: m.available,
                            note: m.note.clone(),
                        };
                        self.apply_model_choice(choice);
                        return;
                    }
                }
                self.model_picker = Some(picker);
            }
            "role" => {
                let Some(role) = rest.first() else {
                    self.push_system("usage", "/role <role>", SystemTone::Warning);
                    return;
                };
                match self.open_engine().and_then(|e| Ok(e.profile(role)?.clone())) {
                    Ok(profile) => {
                        self.role = profile.role.clone();
                        self.fuel = profile.max_fuel;
                        self.max_fuel = profile.max_fuel;
                        self.profile_freehand = profile
                            .policy_axes()
                            .map(|a| a.freehand)
                            .unwrap_or(FreehandMode::Off);
                        if self.role == "orchestrator" {
                            let binding = self
                                .orchestrator_team
                                .supervisor
                                .clone()
                                .or_else(|| self.role_models.get("orchestrator").cloned());
                            if let Some(binding) = binding {
                                self.apply_role_binding(&binding);
                            } else {
                                self.apply_profile_default(&profile);
                            }
                            self.role_toast = None;
                        } else if let Some(saved) = self.role_models.get(&self.role).cloned() {
                            self.apply_role_binding(&saved);
                        } else {
                            self.apply_profile_default(&profile);
                        }
                        self.refresh_meta();
                        self.save_prefs();
                        if self.role == "orchestrator" {
                            if !self.orchestrator_team.delegation_active() {
                                // Open the team modal immediately when switching explicitly
                                // into orchestrator with no team configured yet.
                                self.open_team_modal();
                            } else {
                                self.push_system(
                                    "orchestrator active",
                                    format!(
                                        "{} · {} · {} ({})\nTeam configured ({}/3) · press Ctrl+G or click the team bar above the composer to edit.",
                                        self.role,
                                        theme::harness_display(&self.harness),
                                        self.model,
                                        theme::model_tier_label(self.model_tier),
                                        self.orchestrator_team.configured_count(),
                                    ),
                                    SystemTone::Success,
                                );
                            }
                        } else {
                            self.push_system(
                                "role switched",
                                format!(
                                    "{} · {} · {} ({})",
                                    self.role,
                                    theme::harness_display(&self.harness),
                                    self.model,
                                    theme::model_tier_label(self.model_tier)
                                ),
                                SystemTone::Success,
                            );
                        }
                    }
                    Err(err) => self.push_system("role", err.to_string(), SystemTone::Error),
                }
            }
            "swap" | "harness" => {
                if rest.first().copied() == Some("add") {
                    if rest.len() < 4 {
                        self.push_system(
                            "usage: /harness add <name> <acp|cli> <program> [prefix_args...]",
                            "Example:\n  /harness add gemini acp gemini --experimental-acp\n  /harness add goose cli goose run -t\n\nManifests are stored in ~/.config/morpheus/harnesses/<name>.toml (and <workspace>/.morpheus/harnesses/).",
                            SystemTone::Warning,
                        );
                        return;
                    }
                    let name = rest[1].to_string();
                    let transport = rest[2].to_ascii_lowercase();
                    if !matches!(transport.as_str(), "acp" | "cli" | "wire") {
                        self.push_system(
                            "harness add",
                            format!("unsupported transport '{transport}' (expected acp, cli, or wire)"),
                            SystemTone::Error,
                        );
                        return;
                    }
                    let program = rest[3].to_string();
                    let prefix_args: Vec<String> = rest[4..].iter().map(|s| (*s).to_string()).collect();
                    let manifest = HarnessManifest {
                        name: name.clone(),
                        aliases: Vec::new(),
                        transport: transport.clone(),
                        program: program.clone(),
                        prefix_args,
                        suffix_args: Vec::new(),
                        prompt_mode: None,
                        model_flag: (transport == "cli").then(|| "--model".to_string()),
                        thinking_flag: None,
                        allowed_tools_flag: None,
                        resume_flag: None,
                        models: Vec::new(),
                        permissions: HarnessPermissionsManifest::default(),
                    };
                    match save_user_harness_manifest(&manifest) {
                        Ok(path) => {
                            self.model_catalog.refresh();
                            self.push_system(
                                "harness absorbed",
                                format!(
                                    "{name} ({transport}) -> {program}\nsaved  {}\nRun /swap {name} or Ctrl+P to switch immediately.",
                                    path.display()
                                ),
                                SystemTone::Success,
                            );
                        }
                        Err(err) => self.push_system("harness add", err.to_string(), SystemTone::Error),
                    }
                    return;
                }
                let Some(target) = rest.first() else {
                    let list = all_harness_specs()
                        .into_iter()
                        .filter(|h| h.name != "hashmal-py")
                        .map(|h| h.name)
                        .collect::<Vec<_>>()
                        .join(" · ");
                    self.push_system(
                        "usage: /swap <harness>  or  /harness add <name> <acp|cli> <program> [args...]",
                        format!("available: {list}"),
                        SystemTone::Warning,
                    );
                    return;
                };
                let Ok(spec) = adapter_for(target) else {
                    self.push_system("swap", format!("unknown harness '{target}'"), SystemTone::Error);
                    return;
                };
                let from = self.harness.clone();
                let next_model = default_model_for_harness(spec.name);

                let handoff_note = match self.open_engine() {
                    Ok(engine) => self.queue_switch_handoff(&engine, &from, spec.name),
                    Err(_) => String::new(),
                };

                let naked_note = if self.naked_mode && from != spec.name {
                    if let Some((dump, turns)) = self.build_full_context_dump(&from, spec.name) {
                        let receipt_note = if self.naked_archive {
                            self.open_engine()
                                .ok()
                                .and_then(|e| e.memory().put_receipt(dump.as_bytes()).ok())
                                .map(|h| format!(" · archived sha256:{}", theme::short_hash(&h.sha256)))
                                .unwrap_or_default()
                        } else {
                            String::new()
                        };
                        self.resumed_context = Some(dump);
                        format!("\nnaked   full context queued ({turns} turns verbatim{receipt_note})")
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                };

                self.harness = spec.name.to_string();
                self.adapter_tier = spec.tier;
                if let Some(m) = next_model {
                    self.model = m.id;
                    self.model_tier = m.tier;
                    if let Some(prov) = m.provider {
                        self.provider = Some(prov);
                    }
                }
                self.reset_cli_session();
                self.refresh_harness_commands();
                self.record_current_role_binding();
                self.save_prefs();
                self.prewarm_acp();
                self.push_system(
                    if handoff_note.is_empty() && naked_note.is_empty() {
                        "harness switched"
                    } else {
                        "hotswap sealed"
                    },
                    format!(
                        "{} -> {} ({})\nmodel   {} ({}) · /model for the current catalog{handoff_note}{naked_note}",
                        from,
                        theme::harness_display(&self.harness),
                        execution_mode_label(&self.harness),
                        self.model,
                        theme::model_tier_label(self.model_tier),
                    ),
                    SystemTone::Success,
                );
            }
            "thinking" | "think" | "effort" => {
                const LEVELS: &[&str] = &["off", "low", "medium", "high", "xhigh"];
                let next = match rest.first().copied() {
                    Some("off" | "none") => None,
                    Some(lvl @ ("low" | "medium" | "high" | "xhigh")) => Some(lvl.to_string()),
                    None => match self.thinking_level.as_deref() {
                        None => Some("low".into()),
                        Some("low") => Some("medium".into()),
                        Some("medium") => Some("high".into()),
                        Some("high") => Some("xhigh".into()),
                        _ => None,
                    },
                    _ => {
                        self.push_system(
                            "usage",
                            format!("/thinking [{}] (or bare /thinking to cycle)", LEVELS.join("|")),
                            SystemTone::Warning,
                        );
                        return;
                    }
                };
                self.thinking_level = next;
                self.save_prefs();
                let label = self.thinking_level.as_deref().unwrap_or("off");
                self.role_toast = Some(format!("thinking effort · {label}"));
            }
            "freehand" => {
                let next = match rest.first().copied() {
                    Some("on") => FreehandMode::On,
                    Some("off") => FreehandMode::Off,
                    None => match self.effective_freehand() {
                        FreehandMode::On => FreehandMode::Off,
                        FreehandMode::Off => FreehandMode::On,
                    },
                    _ => {
                        self.push_system("usage", "/freehand [on|off]", SystemTone::Warning);
                        return;
                    }
                };
                self.freehand_override = Some(next);
                self.save_prefs();
                if next == FreehandMode::On {
                    if !harness_supports_freehand_in_tui(&self.harness) {
                        self.push_system(
                            "freehand on (harness warning)",
                            format!(
                                "✋ freehand requires wire-level tool collapse (built-in morpheus harness).\nCurrent harness {} ({}) does not support freehand and will refuse turns until you /freehand off or switch to morpheus.",
                                theme::harness_display(&self.harness),
                                execution_mode_label(&self.harness),
                            ),
                            SystemTone::Warning,
                        );
                    } else if self.model_tier == ModelTier::Lower {
                        self.push_system(
                            "freehand on (tier warning)",
                            format!(
                                "✋ freehand enabled, but {} is currently classified as lower-tier (Freehand empirically loses ~5pp on lower-tier models).\nRun /tier frontier to explicitly allow freehand on this model, or Ctrl+P to pick a frontier model.",
                                self.model
                            ),
                            SystemTone::Warning,
                        );
                    } else {
                        self.push_system(
                            "freehand on",
                            "✋ bash-only tool collapse active (minimal static prefix)",
                            SystemTone::Success,
                        );
                    }
                } else {
                    self.push_system(
                        "freehand off",
                        "full granted toolset active",
                        SystemTone::Accent,
                    );
                }
            }
            "naked" => {
                match rest.first().copied() {
                    Some("on") => {
                        self.naked_mode = true;
                        self.naked_archive = false;
                    }
                    Some("off") => {
                        self.naked_mode = false;
                        self.naked_archive = false;
                    }
                    Some("archive") => {
                        self.naked_mode = true;
                        self.naked_archive = true;
                    }
                    None => {
                        self.naked_mode = !self.naked_mode;
                        if !self.naked_mode {
                            self.naked_archive = false;
                        }
                    }
                    _ => {
                        self.push_system("usage", "/naked [on|off|archive]", SystemTone::Warning);
                        return;
                    }
                }
                self.save_prefs();
                if self.naked_archive {
                    self.push_system(
                        "naked mode on (archive opt-in)",
                        "⚡ full-context verbatim dump on hotswap + direct native session reuse.\nWarning: archiving full dumps to .morpheus/receipts/ grows disk O(N^2) across repeated swaps. Run /naked on to keep dumps in-memory only (Sight ledger still records every turn).",
                        SystemTone::Warning,
                    );
                } else if self.naked_mode {
                    self.push_system(
                        "naked mode on",
                        "⚡ in-memory full-context verbatim dump on hotswap + direct native session reuse (Sight ledger & Marks still active; no quadratic dump writes)",
                        SystemTone::Success,
                    );
                } else {
                    self.push_system(
                        "naked mode off",
                        "standard lean SHA-256 HandoffPacket mode active",
                        SystemTone::Accent,
                    );
                }
            }
            "tier" => {
                let next = match rest.first().copied() {
                    Some("frontier") => ModelTier::Frontier,
                    Some("lower") => ModelTier::Lower,
                    None => match self.model_tier {
                        ModelTier::Frontier => ModelTier::Lower,
                        ModelTier::Lower => ModelTier::Frontier,
                    },
                    _ => {
                        self.push_system(
                            "usage",
                            "/tier [frontier|lower] (or bare /tier to toggle)",
                            SystemTone::Warning,
                        );
                        return;
                    }
                };
                self.model_tier = next;
                self.save_prefs();
                let tone = if next == ModelTier::Frontier {
                    SystemTone::Success
                } else {
                    SystemTone::Warning
                };
                self.push_system(
                    "tier override",
                    format!(
                        "{} set to {}",
                        self.model,
                        theme::model_tier_label(self.model_tier)
                    ),
                    tone,
                );
            }
            "provider" => {
                let Some(p) = rest.first() else {
                    self.push_system("usage", "/provider <name>", SystemTone::Warning);
                    return;
                };
                self.provider = Some((*p).to_string());
                self.push_system("provider", format!("set to {p}"), SystemTone::Success);
            }
            "base-url" | "base_url" => {
                let Some(url) = rest.first() else {
                    self.push_system("usage", "/base-url <url>", SystemTone::Warning);
                    return;
                };
                self.base_url = Some((*url).to_string());
                self.push_system("base-url", format!("set to {url}"), SystemTone::Success);
            }
            "status" => {
                if let Ok(engine) = self.open_engine() {
                    let chain = engine.ledger().verify_chain();
                    let cards = engine.memory().list_cards().map(|c| c.len()).unwrap_or(0);
                    let chain_str = match chain {
                        Ok(report) => format!("ok ({} rows)", report.rows),
                        Err(e) => format!("BROKEN ({e})"),
                    };
                    self.push_system(
                        "status",
                        format!(
                            "workspace {}\nrole      {} · harness {} ({})\nmodel     {} ({})\nfuel      {}/{}\nledger    {} · tab {}\ncards     {} · latest mark {}",
                            self.dir.display(),
                            self.role,
                            theme::harness_display(&self.harness),
                            execution_mode_label(&self.harness),
                            self.model,
                            theme::model_tier_label(self.model_tier),
                            self.fuel,
                            self.max_fuel,
                            chain_str,
                            self.tab,
                            cards,
                            theme::mark_label(self.mark),
                        ),
                        SystemTone::Accent,
                    );
                }
            }
            "profiles" => {
                if let Ok(engine) = self.open_engine() {
                    let lines: Vec<String> = engine
                        .profiles()
                        .iter()
                        .map(|p| {
                            let active = if p.role == self.role { "●" } else { " " };
                            format!(
                                "{active} {:<13} {}  [tools: {} · fuel {}{}]",
                                p.role,
                                role_description(&p.role),
                                p.effective_toolset_names().join(","),
                                p.max_fuel,
                                if p.barricade { " · barricaded" } else { "" },
                            )
                        })
                        .collect();
                    self.push_system(
                        "role profiles (press Tab when input is empty to cycle)",
                        lines.join("\n"),
                        SystemTone::Accent,
                    );
                }
            }
            "ledger" => {
                let n = rest.first().and_then(|s| s.parse::<usize>().ok()).unwrap_or(10);
                if let Ok(engine) = self.open_engine() {
                    let rows = engine.ledger().rows().unwrap_or_default();
                    let tail: Vec<String> = rows
                        .iter()
                        .rev()
                        .take(n)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .map(|r| {
                            format!(
                                "#{:<3} {:<18} {:<10} sha256:{}",
                                r.seq,
                                format!("{:?}", r.kind),
                                r.harness.as_deref().unwrap_or("-"),
                                theme::short_hash(&r.row_sha256)
                            )
                        })
                        .collect();
                    let body = if tail.is_empty() {
                        "no ledger rows on this tab yet".into()
                    } else {
                        tail.join("\n")
                    };
                    self.push_system("ledger", body, SystemTone::Accent);
                }
            }
            "cards" => {
                if let Ok(engine) = self.open_engine() {
                    let query = rest.join(" ");
                    let body = if query.is_empty() {
                        match engine.memory().list_cards() {
                            Ok(cards) if !cards.is_empty() => cards
                                .iter()
                                .map(|c| format!("{}  ({})  {}", c.slug, c.scope, c.summary))
                                .collect::<Vec<_>>()
                                .join("\n"),
                            _ => "no Mark-promoted cards yet".into(),
                        }
                    } else {
                        match engine.memory().search_cards(&query, 20) {
                            Ok(hits) if !hits.is_empty() => hits
                                .iter()
                                .map(|h| format!("{}  ({})  {}", h.slug, h.scope, h.summary))
                                .collect::<Vec<_>>()
                                .join("\n"),
                            _ => format!("no cards matching '{query}'"),
                        }
                    };
                    self.push_system("cards", body, SystemTone::Accent);
                }
            }
            "marks" => {
                if let Ok(engine) = self.open_engine() {
                    let rows: Vec<String> = engine
                        .ledger()
                        .rows()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|r| matches!(r.kind, RowKind::MarkRecorded | RowKind::VerificationFailed))
                        .rev()
                        .take(10)
                        .map(|r| {
                            let detail = r
                                .mark
                                .as_ref()
                                .map(|m| format!("{} · {} · {}", m.task_id, m.mark_state, m.verifier))
                                .unwrap_or_else(|| r.verifier.unwrap_or_else(|| "failed".into()));
                            format!("#{:<3} {:?}  {}", r.seq, r.kind, detail)
                        })
                        .collect();
                    let body = if rows.is_empty() {
                        "no marks recorded on this tab yet".into()
                    } else {
                        rows.join("\n")
                    };
                    self.push_system("marks", body, SystemTone::Accent);
                }
            }
            "verify" => {
                if rest.len() != 2 {
                    self.push_system("usage", "/verify <crate_dir> <lockfile>", SystemTone::Warning);
                    return;
                }
                let crate_dir = PathBuf::from(rest[0]);
                let lock = PathBuf::from(rest[1]);
                let task = crate_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("pane")
                    .to_string();
                match self.open_engine().and_then(|e| {
                    Ok(e.verify_and_record_edelweiss(
                        &new_req_id(),
                        &task,
                        "in-process Edelweiss verification from Morpheus pane",
                        &crate_dir,
                        &lock,
                    )?)
                }) {
                    Ok(report) => {
                        self.mark = report.state;
                        let tone = if report.state == MarkState::Marked {
                            SystemTone::Success
                        } else {
                            SystemTone::Error
                        };
                        self.push_system(
                            format!("mark · {}", theme::mark_label(report.state)),
                            format!(
                                "verifier  {}\nartifact  sha256:{}\ndetail    {}",
                                report.verifier,
                                theme::short_hash(&report.artifact_sha256),
                                report.detail
                            ),
                            tone,
                        );
                    }
                    Err(err) => self.push_system("verify", err.to_string(), SystemTone::Error),
                }
            }
            "help" | "?" => {
                let commands = SLASH_COMMANDS
                    .iter()
                    .map(|(c, d)| format!("{c:<12} {d}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let keys = [
                    "KEYS",
                    "  Enter send · Ctrl+J / Shift+Enter newline · Tab role or complete",
                    "  ↑/↓ history (or move between lines) · ←/→ / Alt+←/→ caret/word",
                    "  Ctrl+A/E line start/end · Ctrl+K/U kill · Ctrl+W/Alt+⌫ word delete",
                    "  Ctrl+P models · Ctrl+G team · Ctrl+I xray · Ctrl+O tools · Ctrl+T view",
                    "  Ctrl+V paste image · Ctrl+S/Alt+Enter force-send · Ctrl+X drop queue",
                    "  Esc dismiss/cancel · Ctrl+C quit (while idle) · /mouse off for native copy",
                ]
                .join("\n");
                self.push_system(
                    "commands & keys",
                    format!("{commands}\n\n{keys}"),
                    SystemTone::Accent,
                );
            }
            other => {
                if self.harness_commands.iter().any(|(name, _)| name == other) {
                    let passthrough = format!("/{raw}");
                    if self.is_busy() {
                        self.queued_prompts.push_back(QueuedPrompt {
                            display: passthrough.clone(),
                            text: passthrough,
                            images: Vec::new(),
                        });
                        self.role_toast = None;
                        self.toast_seen = None;
                    } else {
                        self.failover_used_for_turn = false;
                        self.dispatch_prompt(passthrough);
                    }
                } else {
                    self.push_system(
                        "unknown command",
                        format!("/{other} is not a command; type /help to list commands"),
                        SystemTone::Warning,
                    );
                }
            }
        }
    }

    fn run_shell_passthrough(&mut self, cmd: &str) {
        if cmd.is_empty() {
            self.push_system(
                "usage",
                "!<shell command>  run a command directly in the workspace",
                SystemTone::Warning,
            );
            return;
        }
        if self.is_busy() {
            self.push_system(
                "busy",
                "a request is already running; press Esc to cancel it first",
                SystemTone::Warning,
            );
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.next_turn_id = self.next_turn_id.wrapping_add(1);
        let turn = TurnToken::new(self.next_turn_id);
        self.worker_rx = Some(rx);
        self.busy_since = Some(Instant::now());
        self.live_tools.clear();
        self.reset_live_stream();
        self.live_status = Some(format!("$ {cmd}"));

        let dir = self.dir.clone();
        let cmd_owned = cmd.to_string();
        let active_cancel = Arc::clone(&self.active_cancel);
        std::thread::spawn(move || {
            let started = Instant::now();
            let mut child = match Command::new("sh")
                .arg("-c")
                .arg(&cmd_owned)
                .current_dir(&dir)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
            {
                Ok(c) => c,
                Err(err) => {
                    let _ = tx.send(WorkerMsg::Finished(Box::new(WorkerResult::Error(
                        format!("$ {cmd_owned}: {err}"),
                    ))));
                    return;
                }
            };
            if let Ok(mut g) = active_cancel.lock() {
                *g = Some(ActiveCancel::Pid {
                    pid: child.id(),
                    token: turn.clone(),
                });
            }
            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let err_tx = tx.clone();
            let err_thread = std::thread::spawn(move || {
                let mut err_buf = String::new();
                if let Some(s) = stderr {
                    for line in BufReader::new(s).lines().map_while(Result::ok) {
                        err_buf.push_str(&line);
                        err_buf.push('\n');
                        let _ = err_tx.send(WorkerMsg::TextChunk(format!("{line}\n")));
                    }
                }
                err_buf
            });
            let mut out_buf = String::new();
            if let Some(s) = stdout {
                for line in BufReader::new(s).lines().map_while(Result::ok) {
                    out_buf.push_str(&line);
                    out_buf.push('\n');
                    let _ = tx.send(WorkerMsg::TextChunk(format!("{line}\n")));
                }
            }
            let status_code = child.wait().ok().and_then(|s| s.code());
            let err_buf = err_thread.join().unwrap_or_default();
            let elapsed = started.elapsed().as_secs_f64();
            let mut combined = out_buf;
            if !err_buf.trim().is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&err_buf);
            }
            let body = if combined.trim().is_empty() {
                "(no output)".to_string()
            } else {
                combined.trim_end().to_string()
            };
            let footer = match status_code {
                Some(0) => format!("ok · {elapsed:.2}s"),
                Some(code) => format!("exit {code} · {elapsed:.2}s"),
                None => format!("terminated · {elapsed:.2}s"),
            };
            turn.finish();
            if let Ok(mut g) = active_cancel.lock() {
                if g.as_ref().is_some_and(|c| c.turn_id() == turn.id) {
                    *g = None;
                }
            }
            let _ = tx.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
                harness: format!("$ {cmd_owned}"),
                text: body,
                tools: Vec::new(),
                footer,
                next_fuel: None,
            })));
        });
    }

    /// Seal a handoff for a harness switch, queue its wire block for the next
    /// prompt, and return a one-line display note. Empty when there is nothing
    /// to hand off yet.
    fn queue_switch_handoff(
        &mut self,
        engine: &MorpheusEngine,
        from: &str,
        to: &str,
    ) -> String {
        let messages = handoff_messages_from_entries(&self.entries);
        let intent = self
            .last_prompt
            .clone()
            .or_else(|| {
                messages
                    .iter()
                    .rev()
                    .find(|message| message.role == "user")
                    .map(|message| message.text.clone())
            })
            .unwrap_or_default();
        if intent.trim().is_empty() && messages.is_empty() {
            return String::new();
        }
        let handles = recent_handles(engine);
        match commands::handoff_packet(engine, from, to, &intent, handles, messages) {
            Ok(packet) => {
                let note = format!(
                    "\npacket  sha256:{} · {} handles · mark {} · {} verbatim msgs",
                    theme::short_hash(&packet.packet_sha256),
                    packet.memory_and_artifact_handles.len(),
                    packet.latest_mark_state,
                    packet.recent_messages.len(),
                );
                self.resumed_context = Some(packet.render_prompt_block(None));
                note
            }
            Err(_) => String::new(),
        }
    }

    fn apply_model_choice(&mut self, choice: ModelChoice) {
        if !choice.available {
            self.push_system(
                "model unavailable",
                format!(
                    "{} is not usable: {}. Fix the provider key/endpoint or add a model in ~/.config/morpheus/models.toml.",
                    choice.full_label(),
                    choice.note.as_deref().unwrap_or("provider unavailable")
                ),
                SystemTone::Warning,
            );
            return;
        }
        let from_harness = self.harness.clone();
        let harness_changed = from_harness != choice.harness;
        let handoff_note = if harness_changed {
            match self.open_engine() {
                Ok(engine) => {
                    self.queue_switch_handoff(&engine, &from_harness, &choice.harness)
                }
                Err(_) => String::new(),
            }
        } else {
            String::new()
        };

        let naked_note = if self.naked_mode && harness_changed {
            if let Some((dump, turns)) = self.build_full_context_dump(&from_harness, &choice.harness) {
                let receipt_note = if self.naked_archive {
                    self.open_engine()
                        .ok()
                        .and_then(|e| e.memory().put_receipt(dump.as_bytes()).ok())
                        .map(|h| format!(" · archived sha256:{}", theme::short_hash(&h.sha256)))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                self.resumed_context = Some(dump);
                format!("\nnaked   full context queued ({turns} turns verbatim{receipt_note})")
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        self.harness = choice.harness.clone();
        self.adapter_tier = choice.adapter_tier;
        self.model = choice.model_id.clone();
        self.model_tier = choice.tier;
        if let Some(prov) = choice.provider {
            self.provider = Some(prov);
        }
        self.reset_cli_session();
        self.refresh_harness_commands();
        self.record_current_role_binding();
        self.save_prefs();
        self.prewarm_acp();

        let title = if harness_changed {
            if handoff_note.is_empty() && naked_note.is_empty() {
                "switched harness & model"
            } else {
                "hotswap sealed"
            }
        } else {
            "model switched"
        };
        self.push_system(
            title,
            format!(
                "{}/{} ({} · {})\nsource  {}{handoff_note}{naked_note}",
                self.harness,
                self.model,
                theme::model_tier_label(self.model_tier),
                execution_mode_label(&self.harness),
                choice.source
            ),
            SystemTone::Success,
        );
    }

    fn record_visual_transcript(
        &self,
        role: PreviewRole,
        label: Option<String>,
        text: String,
        tools: Vec<ReplayToolCall>,
        footer: Option<String>,
    ) {
        if text.trim().is_empty() && tools.is_empty() {
            return;
        }
        let state_dir = self.state_dir.clone();
        let host = self.host.clone();
        let tab = self.tab.clone();
        std::thread::spawn(move || {
            let _ = append_morpheus_transcript_turn_rich(
                &state_dir,
                &host,
                &tab,
                role,
                label.as_deref(),
                &text,
                &tools,
                footer.as_deref(),
            );
        });
    }

    /// Load this tab's persisted transcript into the viewport on launch.
    ///
    /// The TUI used to start with an empty `entries` vector even when the tab
    /// already had a transcript on disk. That made `/tree` begin at the launch
    /// point ("it still shows from resume") and hid every earlier turn from the
    /// tree. Replaying the tab's own transcript as display-only `Replayed*`
    /// entries keeps the viewport, `/tree`, and the saved file in agreement.
    fn restore_tab_history(&mut self) {
        let ledger_path = self
            .state_dir
            .join("logs")
            .join(format!("{}-{}.jsonl", self.host, self.tab));
        let session = ResumableSession {
            id: self.tab.clone(),
            source: SessionSource::MorpheusTab,
            source_label: self.tab.clone(),
            title: self.tab.clone(),
            path: ledger_path,
            updated_unix_ms: 0,
            turns: 0,
        };
        let (turns, _, _) = self.push_resume_replay(&session, false);
        if turns > 0 {
            self.auto_scroll = true;
        }
    }

    /// Load and render the full `.jsonl` conversation natively into the viewport
    /// (user prompts, assistant markdown, collapsible tool pills, and metadata
    /// footers) without injecting any of it into the wire prompt.
    ///
    /// Returns `(turns_shown, total_tools, source_bytes)`.
    fn push_resume_replay(
        &mut self,
        session: &ResumableSession,
        mark_trailing_handoff_users: bool,
    ) -> (usize, usize, u64) {
        let Ok(replay) = extract_conversation_replay(&session.path, session.source.clone()) else {
            return (0, 0, 0);
        };
        if replay.messages.is_empty() {
            return (0, 0, replay.source_bytes);
        }

        // Identify the exact trailing user turns that `extract_verbatim_intent`
        // carries into a sealed `HandoffPacket` so we can tag them subtly.
        let total_user_msgs = replay
            .messages
            .iter()
            .filter(|m| m.role == PreviewRole::User && !m.text.trim().is_empty())
            .count();
        let handoff_start_user_ord = total_user_msgs.saturating_sub(HANDOFF_MAX_USER_MESSAGES);
        let mut user_ord = 0usize;

        for msg in replay.messages {
            match msg.role {
                PreviewRole::User => {
                    let in_handoff =
                        mark_trailing_handoff_users && user_ord >= handoff_start_user_ord;
                    user_ord += 1;
                    self.record_history(&msg.text, false);
                    self.push_entry(EntryKind::ReplayedUser {
                        text: msg.text,
                        in_handoff,
                    });
                }
                PreviewRole::Assistant => {
                    let harness = msg
                        .label
                        .unwrap_or_else(|| session.source.prefix().to_string());
                    let tools: Vec<ToolPill> = msg
                        .tools
                        .into_iter()
                        .map(|t| ToolPill {
                            tool: t.tool,
                            summary: t.summary,
                            elided: None,
                            is_error: t.is_error,
                            running: false,
                            started_at: None,
                            duration_ms: t.duration_ms,
                        })
                        .collect();
                    let footer = msg.footer.unwrap_or_else(|| "replayed".to_string());
                    self.push_entry(EntryKind::ReplayedAssistant {
                        harness,
                        text: msg.text,
                        tools,
                        footer,
                    });
                }
            }
        }
        (replay.total_messages, replay.total_tools, replay.source_bytes)
    }

    fn apply_resume_session(&mut self, session: ResumableSession) {
        // A resume starts a new scope: never carry a queued handoff, draft
        // prompt, or queued prompt from the tab we are leaving.
        self.reset_pending_session_context();
        if session.source == SessionSource::MorpheusTab {
            self.tab = session.id.clone();
            self.clear_entries();
            self.reset_cli_session();
            self.refresh_meta();
            let (turns, tools, source_bytes) = self.push_resume_replay(&session, false);
            let rows = self
                .open_engine()
                .map(|e| e.ledger().rows().unwrap_or_default())
                .unwrap_or_default();
            let target_label = format!(
                "{} ({}) · {}",
                theme::harness_display(&self.harness),
                execution_mode_label(&self.harness),
                self.model
            );
            if turns > 0 {
                let wire_summary = format!(
                    "local tab '{}' · {} ledger rows · fresh prompt unless /compact",
                    self.tab,
                    rows.len()
                );
                self.resumed_meta = Some(ResumedSessionMeta {
                    session_label: format!("morpheus/{}", self.tab),
                    turns,
                    tools,
                    source_bytes,
                    mode_label: "morpheus tab".into(),
                    wire_payload_chars: 0,
                    is_native: false,
                    delivered: false,
                });
                self.push_entry(EntryKind::ContextBoundary {
                    session_label: format!("morpheus/{}", self.tab),
                    turns,
                    tools,
                    source_bytes,
                    mode_label: "morpheus tab".into(),
                    target_label,
                    wire_summary,
                    packet_hash: None,
                    mark_state: Some(theme::mark_label(self.mark).to_string()),
                    handle_count: 0,
                    wire_payload_chars: 0,
                    handoff_verbatim: None,
                    file_path: session.path.display().to_string(),
                    is_native: false,
                    delivered: false,
                });
                self.role_toast = Some(format!(
                    "opened morpheus/{} ({turns} turns · {tools} tools) · Ctrl+T agent context",
                    self.tab
                ));
            } else {
                let preview: Vec<String> = rows
                    .iter()
                    .rev()
                    .take(8)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .map(|r| {
                        format!(
                            "#{:<3} {:<16} {:<10} sha256:{}",
                            r.seq,
                            format!("{:?}", r.kind),
                            r.harness.as_deref().unwrap_or("-"),
                            theme::short_hash(&r.row_sha256)
                        )
                    })
                    .collect();
                let summary = if preview.is_empty() {
                    format!("switched to tab '{}' (empty ledger)", self.tab)
                } else {
                    format!(
                        "switched to tab '{}' ({} rows)\n{}",
                        self.tab,
                        rows.len(),
                        preview.join("\n")
                    )
                };
                self.push_system(
                    format!("resumed · morpheus/{}", self.tab),
                    summary,
                    SystemTone::Success,
                );
            }
            return;
        }

        // Direct native session reuse when resuming a CLI harness that supports
        // `--session-id` / `--resume` / `exec resume` (always when already on
        // that harness, or automatically switching harness in `/naked` mode).
        if let Some(native_harness) = native_session_harness(&session.source) {
            if self.naked_mode || self.harness == native_harness {
                if self.harness != native_harness {
                    if let Ok(spec) = adapter_for(native_harness) {
                        self.harness = spec.name.to_string();
                        self.adapter_tier = spec.tier;
                        if let Some(m) = default_model_for_harness(spec.name) {
                            self.model = m.id;
                            self.model_tier = m.tier;
                        }
                        self.save_prefs();
                    }
                }
                self.clear_entries();
                self.set_cli_session(native_harness, &session.id);
                self.resumed_context = None;
                let (turns, tools, source_bytes) = self.push_resume_replay(&session, false);
                let target_label = format!(
                    "{} ({}) · {}",
                    theme::harness_display(&self.harness),
                    execution_mode_label(&self.harness),
                    self.model
                );
                let wire_summary = format!(
                    "{} continues native thread {} directly (--resume)",
                    theme::harness_display(&self.harness),
                    session.id
                );
                self.resumed_meta = Some(ResumedSessionMeta {
                    session_label: session.full_label(),
                    turns,
                    tools,
                    source_bytes,
                    mode_label: "native --resume".into(),
                    wire_payload_chars: 0,
                    is_native: true,
                    delivered: false,
                });
                self.push_entry(EntryKind::ContextBoundary {
                    session_label: session.full_label(),
                    turns,
                    tools,
                    source_bytes,
                    mode_label: "native --resume".into(),
                    target_label,
                    wire_summary,
                    packet_hash: None,
                    mark_state: None,
                    handle_count: 0,
                    wire_payload_chars: 0,
                    handoff_verbatim: None,
                    file_path: session.path.display().to_string(),
                    is_native: true,
                    delivered: false,
                });
                self.role_toast = Some(format!(
                    "opened {} ({turns} turns · {tools} tools) · native --resume · Ctrl+T context",
                    session.full_label()
                ));
                return;
            }
        }

        match self.open_engine().and_then(|engine| {
            Ok(resume_foreign_session(&engine, &session, &self.harness)?)
        }) {
            Ok(packet) => {
                self.clear_entries();
                let (turns, tools, source_bytes) = self.push_resume_replay(&session, true);
                let handoff_block =
                    packet.render_prompt_block(Some(&session.path.display().to_string()));
                let wire_payload_chars = handoff_block.chars().count();
                let short_hash = theme::short_hash(&packet.packet_sha256);
                let handle_count = packet.memory_and_artifact_handles.len();
                let mark_state = packet.latest_mark_state.clone();
                let target_label = format!(
                    "{} ({}) · {}",
                    theme::harness_display(&self.harness),
                    execution_mode_label(&self.harness),
                    self.model
                );
                let wire_summary = format!(
                    "sealed handoff sha256:{short_hash} · {} wire · {handle_count} handles · mark {mark_state}",
                    format_compact_chars(wire_payload_chars),
                );
                self.resumed_context = Some(handoff_block);
                self.last_prompt = Some(packet.verbatim_user_intent_and_rules.clone());
                self.resumed_meta = Some(ResumedSessionMeta {
                    session_label: session.full_label(),
                    turns,
                    tools,
                    source_bytes,
                    mode_label: "sealed handoff".into(),
                    wire_payload_chars,
                    is_native: false,
                    delivered: false,
                });
                self.push_entry(EntryKind::ContextBoundary {
                    session_label: session.full_label(),
                    turns,
                    tools,
                    source_bytes,
                    mode_label: "sealed handoff".into(),
                    target_label,
                    wire_summary,
                    packet_hash: Some(short_hash),
                    mark_state: Some(mark_state),
                    handle_count,
                    wire_payload_chars,
                    handoff_verbatim: Some(packet.verbatim_user_intent_and_rules),
                    file_path: session.path.display().to_string(),
                    is_native: false,
                    delivered: false,
                });
                self.role_toast = Some(format!(
                    "opened {} ({turns} turns · {tools} tools) · Ctrl+T agent context · Ctrl+O tools",
                    session.full_label()
                ));
            }
            Err(err) => self.push_system("resume failed", err.to_string(), SystemTone::Error),
        }
    }

    fn dispatch_prompt(&mut self, prompt: String) {
        self.dispatch_prompt_with_images(prompt.clone(), prompt, Vec::new());
    }

    fn dispatch_prompt_with_images(
        &mut self,
        display: String,
        prompt: String,
        images: Vec<AttachedImage>,
    ) {
        self.last_prompt = Some(prompt.clone());
        self.last_prompt_images = images.clone();
        self.record_visual_transcript(PreviewRole::User, None, display.clone(), Vec::new(), None);
        self.push_entry(EntryKind::User { text: display });
        let skill = self.pending_skill.take();
        self.skill_for_turn = skill.clone();
        let handoff = self.resumed_context.take();
        if let Some(ctx) = handoff.as_ref() {
            self.pending_handoff = Some(ctx.clone());
        }
        let mut effective_prompt = String::new();
        if let Some((_, block)) = skill.as_ref() {
            effective_prompt.push_str(block);
        }
        if let Some(ctx) = handoff.as_ref() {
            effective_prompt.push_str(ctx);
        }
        if effective_prompt.is_empty() {
            if self.resumed_meta.as_ref().is_some_and(|m| m.is_native && !m.delivered) {
                self.mark_resumed_handoff_delivered();
            }
            effective_prompt.push_str(&prompt);
        } else {
            effective_prompt.push_str(&prompt);
        }
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let dispatch_config = if self.role == "orchestrator" {
            dispatch_config_for_team(
                &self.orchestrator_team,
                &self.cached_profiles,
                &self.tab,
                self.permission,
                &self.dir,
                home.as_deref(),
            )
        } else {
            DispatchConfig::default()
        };
        if self.role == "orchestrator" {
            let mut team_lines = vec![
                "[MORPHEUS ORCHESTRATOR TEAM]".to_string(),
                "You are the supervisor and you are read-only: do not write files or run shell commands."
                    .to_string(),
                "Use the `dispatch` tool to run the implementer, then give the reviewer the implementer result, diff, and test evidence. Compare the reviewer verdict with the implementer report and synthesize from those returned results. If the reviewer returns NEEDS_FIX, dispatch the implementer again with the findings and re-review; if they conflict or the reviewer is blocked, ask the user a concrete question or dispatch a focused follow-up."
                    .to_string(),
            ];
            if let Some(target) = dispatch_config.implementer.as_ref() {
                team_lines.push(format!(
                    "- implementer: {} / {}",
                    target.harness, target.model
                ));
            }
            if let Some(target) = dispatch_config.reviewer.as_ref() {
                team_lines.push(format!(
                    "- reviewer: {} / {}",
                    target.harness, target.model
                ));
            }
            if !matches!(self.harness.as_str(), "morpheus" | "builtin") {
                team_lines.push(
                    "Note: `dispatch` is only available on the built-in `morpheus` harness; switch with `/harness morpheus`."
                        .to_string(),
                );
            }
            team_lines.push("---".to_string());
            effective_prompt = format!("{}\n{effective_prompt}", team_lines.join("\n"));
        }

        let (tx, rx) = mpsc::channel();
        self.next_turn_id = self.next_turn_id.wrapping_add(1);
        let turn = TurnToken::new(self.next_turn_id);
        self.worker_rx = Some(rx);
        self.busy_since = Some(Instant::now());
        self.live_tools.clear();
        self.reset_live_stream();
        self.live_status = Some(format!("dispatching to {}", theme::harness_display(&self.harness)));

        let dir = self.dir.clone();
        let state_dir = self.state_dir.clone();
        let memory_profile = self.memory_profile.clone();
        let host = self.host.clone();
        let tab = self.tab.clone();
        let role = self.role.clone();
        let harness = self.harness.clone();
        let model = self.model.clone();
        let model_tier = self.model_tier;
        let provider = self.provider.clone();
        let base_url = self.base_url.clone();
        let freehand_override = self.freehand_override;
        let thinking_level = self.thinking_level.clone();
        let permission = self.permission;
        let dry_run = self.dry_run;
        let fuel = self.fuel;
        let warm_acp = Arc::clone(&self.warm_acp);
        let active_cancel = Arc::clone(&self.active_cancel);
        let cli_session = Arc::clone(&self.cli_session);

        let checkpoint_label = prompt.clone();
        std::thread::spawn(move || {
            if !dry_run && permission != PermissionPosture::Reject {
                let _ = morpheus_runtime::create_checkpoint(&dir, &tab, &checkpoint_label);
            }
            let result = execute_worker(
                &dir,
                &state_dir,
                &memory_profile,
                &host,
                &tab,
                &role,
                &harness,
                &model,
                model_tier,
                provider.as_deref(),
                base_url.as_deref(),
                freehand_override,
                thinking_level,
                permission,
                dry_run,
                fuel,
                dispatch_config,
                &effective_prompt,
                &images,
                warm_acp,
                Arc::clone(&active_cancel),
                cli_session,
                turn.clone(),
                tx.clone(),
            );
            turn.finish();
            // Never clear a newer turn's cancel handle: only this turn may
            // retire its own registration.
            if let Ok(mut g) = active_cancel.lock() {
                if g.as_ref().is_some_and(|c| c.turn_id() == turn.id) {
                    *g = None;
                }
            }
            let _ = tx.send(WorkerMsg::Finished(Box::new(result)));
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_worker(
    dir: &PathBuf,
    state_dir: &PathBuf,
    memory_profile: &str,
    host: &str,
    tab: &str,
    role: &str,
    harness_name: &str,
    model: &str,
    model_tier: ModelTier,
    provider_override: Option<&str>,
    base_url_override: Option<&str>,
    freehand_override: Option<FreehandMode>,
    thinking_level: Option<String>,
    permission: PermissionPosture,
    dry_run: bool,
    current_fuel: u64,
    dispatch: DispatchConfig,
    prompt: &str,
    images: &[AttachedImage],
    warm_acp: Arc<Mutex<Option<WarmAcp>>>,
    active_cancel: Arc<Mutex<Option<ActiveCancel>>>,
    cli_session: Arc<Mutex<Option<(String, String)>>>,
    turn: TurnToken,
    tx: Sender<WorkerMsg>,
) -> WorkerResult {
    let engine = match MorpheusEngine::open_with_profile(dir, state_dir, memory_profile, host, tab) {
        Ok(e) => e,
        Err(e) => return WorkerResult::Error(e.to_string()),
    };
    let profile = match engine.profile(role) {
        Ok(p) => p.clone(),
        Err(e) => return WorkerResult::Error(e.to_string()),
    };
    let mut ctx = match engine.context_for_role(new_req_id(), role) {
        Ok(c) => c,
        Err(e) => return WorkerResult::Error(e.to_string()),
    };
    ctx.permission = permission;
    let spec = match adapter_for(harness_name) {
        Ok(s) => s,
        Err(e) => return WorkerResult::Error(e.to_string()),
    };
    ctx.harness = spec.name.to_string();
    ctx.model = model.to_string();
    ctx.tier = model_tier;
    if let Some(p) = provider_override {
        ctx.provider = p.to_string();
    }
    // For any external CLI harness (opencode, pi, claude, codex, agy, reasonix)
    // invoked via native CLI / ACP, drop wire-only defaults inherited from the
    // role profile so switching harnesses in /model works immediately; explicit
    // `/freehand on` is still passed through to the verified core gate so
    // unsupported axes are refused honestly.
    let is_native_cli_path = spec.name != "morpheus" && spec.cli.is_some();
    if spec.tier == AdapterTier::NativeCli || is_native_cli_path {
        let caps = if is_native_cli_path && (dry_run || !matches!(spec.name, "reasonix")) {
            morpheus_core::AdapterCapabilities {
                supports_freehand: false,
                supports_handle_receipts: false,
                supports_edg: false,
                supports_budget_meter: false,
                supports_toolset_restriction: false,
                supports_prompt_section_restriction: false,
            }
        } else {
            spec.capabilities
        };
        if !caps.supports_handle_receipts {
            ctx.policy.receipts = ReceiptsMode::Full;
        }
        if !caps.supports_edg {
            ctx.policy.edg = EdgMode::Off;
        }
        if !caps.supports_budget_meter {
            ctx.policy.budget_meter = BudgetMeterMode::Off;
        }
        if !caps.supports_toolset_restriction {
            ctx.policy.toolsets = 0;
        }
        if !caps.supports_prompt_section_restriction {
            ctx.policy.prompt_sections = 0;
        }
        if !caps.supports_freehand && freehand_override.is_none() {
            ctx.policy.freehand = FreehandMode::Off;
        }
    }
    if let Some(fh) = freehand_override {
        ctx.policy.freehand = fh;
    }
    ctx.thinking_effort = thinking_level;
    ctx.receipt_handle_bound = ctx.policy.receipts == ReceiptsMode::Handle;
    ctx.input_prefix_tokens = ((prompt.len() as u64).saturating_add(3)) / 4;
    ctx.remaining_fuel = current_fuel;

    let ws_mask = match workspace_mask(&profile.workspaces) {
        Ok(m) => m,
        Err(e) => return WorkerResult::Error(e.to_string()),
    };
    let grant = match engine.grant_for_role(engine.operator_grant(), role, ctx.tier, ws_mask) {
        Ok(g) => g,
        Err(e) => return WorkerResult::Error(e.to_string()),
    };

    let image_parts: Vec<ImagePart> = images.iter().map(AttachedImage::to_image_part).collect();
    let image_bytes_total: u64 = images.iter().map(|i| i.bytes as u64).sum();

    if spec.name == "morpheus" {
        if dry_run {
            let mut preview_ctx = ctx.clone();
            preview_ctx.remaining_fuel = grant.max_fuel;
            let preview_req = BuiltinLoopRequest::new(&profile, preview_ctx.clone(), grant, prompt)
                .with_images(image_parts.clone())
                .with_dispatch(Some(dispatch.clone()));
            match preview_builtin_turn(&engine, preview_req) {
                Ok(preview) => {
                    return WorkerResult::DryRun {
                        title: "dry-run · morpheus (built-in)".into(),
                        body: format!(
                            "provider  {}\nmodel     {} ({})\nfreehand  {}\ntools     {} ({})\nimages    {}\nprefix    {} tokens · {} bytes\nfuel      {} -> {}",
                            ctx.provider,
                            ctx.model,
                            theme::model_tier_label(ctx.tier),
                            if ctx.policy.freehand == FreehandMode::On { "on" } else { "off" },
                            preview.tools.join(", "),
                            preview.tools_count,
                            image_parts.len(),
                            preview.metrics.output_prefix_tokens,
                            preview.prefix_bytes,
                            preview_ctx.remaining_fuel,
                            preview.metrics.next_fuel,
                        ),
                    };
                }
                Err(e) => return map_runtime_error(&engine, e),
            }
        }

        let cfg = match ProviderConfig::resolve(&ctx.provider, base_url_override) {
            Ok(c) => c,
            Err(e) => return WorkerResult::Error(e.to_string()),
        };
        let provider = match provider_for(&cfg) {
            Ok(p) => p,
            Err(e) => return WorkerResult::Error(e.to_string()),
        };
        let req = BuiltinLoopRequest::new(&profile, ctx.clone(), grant, prompt)
            .with_images(image_parts)
            .with_dispatch(Some(dispatch));
        let mut sink = ChannelSink { tx };
        let started = Instant::now();
        match run_builtin_loop(&engine, req, provider.as_ref(), &mut sink) {
            Ok(res) => {
                let elapsed = started.elapsed().as_secs_f64();
                let seq = last_seq(&engine);
                let footer = format!(
                    "ok · {:.1}s · {} turns · {} in · {} out · fuel {} · seq {}",
                    elapsed,
                    res.turns,
                    res.total_input_tokens,
                    res.total_output_tokens,
                    res.remaining_fuel,
                    seq,
                );
                return WorkerResult::Assistant {
                    harness: "morpheus".into(),
                    text: res.final_text,
                    tools: Vec::new(),
                    footer,
                    next_fuel: Some(res.remaining_fuel),
                };
            }
            Err(e) => return map_runtime_error(&engine, e),
        }
    }

    // Interactive TUI chat delegates tool availability to the external CLI's
    // native surface instead of passing Morpheus abstract toolset names (which
    // fail on CLIs without `--tools`, like `opencode` and `codex`).
    let allowed_tools: Vec<String> = Vec::new();

    if dry_run {
        if spec.cli.is_some() {
            match engine.preview_native_cli(&ctx, grant, spec.name, prompt, &allowed_tools, dir) {
                Ok(preview) => {
                    return WorkerResult::DryRun {
                        title: format!("dry-run · {}", spec.name),
                        body: format!(
                            "command   {} {}\nfuel      {} -> {}",
                            preview.program,
                            preview.args.join(" "),
                            ctx.remaining_fuel,
                            preview.metrics.next_fuel
                        ),
                    };
                }
                Err(e) => return map_runtime_error(&engine, e),
            }
        }
        let body = serde_json::json!({
            "model": ctx.model,
            "messages": [{"role": "user", "content": prompt}],
        });
        match engine.shape(&ctx, grant, spec.name, body) {
            Ok(shaped) => {
                return WorkerResult::DryRun {
                    title: format!("dry-run · {} (wire_overlay)", spec.name),
                    body: format!(
                        "prefix    {} tokens\nfuel      {} -> {}",
                        shaped.metrics.output_prefix_tokens,
                        ctx.remaining_fuel,
                        shaped.metrics.next_fuel
                    ),
                };
            }
            Err(e) => return map_runtime_error(&engine, e),
        }
    }

    // Warm persistent ACP path for built-in and custom ACP harnesses (0ms cold spawn after turn 1 + live streaming!).
    if is_acp_harness(spec.name) {
        let mut hash_buf = prompt.as_bytes().to_vec();
        for img in images {
            hash_buf.extend_from_slice(img.media_type.as_bytes());
            hash_buf.extend_from_slice(img.base64_data.as_bytes());
        }
        let total_prefix_bytes = (prompt.len() as u64).saturating_add(image_bytes_total);
        let shape = ShapeAccounting {
            prefix_bytes: total_prefix_bytes,
            prefix_tokens: ctx.input_prefix_tokens,
            tools_count: allowed_tools.len() as u64,
            tools_bytes: allowed_tools.iter().map(|t| t.len() as u64).sum(),
            request_sha256: morpheus_runtime::sha256_hex(&hash_buf),
        };
        let metrics = match engine.gate_sight(&ctx, grant, spec.name, shape, Vec::new()) {
            Ok(m) => m,
            Err(e) => return map_runtime_error(&engine, e),
        };

        let started = Instant::now();
        let mut guard = match warm_acp.lock() {
            Ok(g) => g,
            Err(e) => return WorkerResult::Error(format!("warm acp lock poisoned: {e}")),
        };
        let needs_spawn = match guard.as_mut() {
            Some(w) => {
                w.harness != spec.name
                    || w.model != ctx.model
                    || w.permission != ctx.permission
                    || !w.session.is_alive()
            }
            None => true,
        };
        let warm_label = if needs_spawn { "cold->warm" } else { "warm" };
        if needs_spawn {
            let _ = tx.send(WorkerMsg::Status(format!("warming {} acp…", spec.name)));
            let (program, args): (&str, Vec<String>) = if spec.name == "reasonix" {
                let mut a = acp_command_args("reasonix", ctx.permission);
                if !ctx.model.is_empty() {
                    a.push("-model".into());
                    a.push(ctx.model.clone());
                }
                ("reasonix", a)
            } else if let Some((prog, a)) = acp_command_for(spec.name, ctx.permission) {
                (prog, a)
            } else {
                ("agy", acp_command_args("agy", ctx.permission))
            };
            match AcpSession::spawn(program, &args, dir) {
                Ok(session) => {
                    *guard = Some(WarmAcp {
                        harness: spec.name.to_string(),
                        model: ctx.model.clone(),
                        effort: None,
                        permission: ctx.permission,
                        session,
                    });
                }
                Err(e) => return WorkerResult::Error(e.to_string()),
            }
        }

        let Some(warm) = guard.as_mut() else {
            return WorkerResult::Error("warm acp session unavailable".into());
        };
        let mut agy_model_note: Option<&'static str> = None;
        if spec.name == "agy"
            && !ctx.model.is_empty()
            && (needs_spawn || warm.effort != ctx.thinking_effort)
        {
            let switched = if let Some(lvl) = ctx.thinking_effort.as_deref() {
                let with_effort = format!("{}-{lvl}", ctx.model);
                warm.session.set_model(&with_effort) || warm.session.set_model(&ctx.model)
            } else {
                warm.session.set_model(&ctx.model)
            };
            warm.effort = ctx.thinking_effort.clone();
            if !switched {
                agy_model_note = Some("model:agy-default");
            }
        }
        let stream_tx = tx.clone();
        let permission_tx = tx.clone();
        let acp_permission = ctx.permission;
        if let Ok(mut cg) = active_cancel.lock() {
            *cg = Some(ActiveCancel::Acp {
                handle: warm.session.cancel_handle(),
                token: turn.clone(),
            });
        }
        let _ = tx.send(WorkerMsg::Status(format!("{} thinking…", spec.name)));
        let (acp_prompt, acp_images): (String, &[ImagePart]) =
            if !image_parts.is_empty() && !warm.session.supports_images() {
                (append_image_file_refs(prompt, images), &[])
            } else {
                (prompt.to_string(), &image_parts)
            };
        match warm.session.prompt_events_with_images_answering(
            &acp_prompt,
            acp_images,
            |ev| match ev {
                AcpEvent::Text(chunk) => {
                    let _ = stream_tx.send(WorkerMsg::TextChunk(chunk));
                }
                AcpEvent::Thought(chunk) => {
                    let _ = stream_tx.send(WorkerMsg::ThoughtChunk(chunk));
                }
                AcpEvent::ToolStart { name, title } => {
                    let _ = stream_tx.send(WorkerMsg::ToolStart {
                        tool: name,
                        summary: title,
                    });
                }
                AcpEvent::ToolEnd { name, ok } => {
                    let _ = stream_tx.send(WorkerMsg::ToolEnd {
                        tool: name,
                        is_error: !ok,
                    });
                }
                // Slash commands advertised by the harness: not surfaced in the
                // TUI yet, but they must not disturb the streamed reply.
                AcpEvent::Commands(commands) => {
                    let _ = stream_tx.send(WorkerMsg::HarnessCommands {
                        harness: spec.name.to_string(),
                        commands,
                    });
                }
            },
            move |request| {
                if permission_needs_operator(acp_permission, &request) {
                    // Block this worker turn until the operator answers the
                    // card. Dropping the UI (or the card) closes the channel,
                    // which reads as a cancelled request.
                    let (reply_tx, reply_rx) = mpsc::channel();
                    if permission_tx
                        .send(WorkerMsg::Permission {
                            request,
                            reply: reply_tx,
                        })
                        .is_err()
                    {
                        return AcpPermissionAnswer::Cancelled;
                    }
                    return reply_rx.recv().unwrap_or(AcpPermissionAnswer::Cancelled);
                }
                match acp_permission {
                    PermissionPosture::Allow => request.first_allow_answer(),
                    // Reject refuses anything that would need approval.
                    _ => AcpPermissionAnswer::Cancelled,
                }
            },
        ) {
            Ok(text) => {
                let _ = engine.record_response_observed(&ctx.request_id, spec.name, 1);
                let seq = last_seq(&engine);
                let mut footer = format!(
                    "ok · {} · {:.1}s · fuel {} · seq {}",
                    warm_label,
                    started.elapsed().as_secs_f64(),
                    metrics.next_fuel,
                    seq,
                );
                if let Some(note) = agy_model_note {
                    footer.push_str(" · ");
                    footer.push_str(note);
                }
                let final_text = if text.trim().is_empty() {
                    "(no output)".to_string()
                } else {
                    text
                };
                // Mark the turn finished *before* releasing the warm-session
                // lock, so a cancel watchdog armed during this turn can never
                // terminate the adapter while a replacement turn is starting.
                turn.finish();
                return WorkerResult::Assistant {
                    harness: spec.name.to_string(),
                    text: final_text,
                    tools: Vec::new(),
                    footer,
                    next_fuel: Some(metrics.next_fuel),
                };
            }
            Err(e) => {
                turn.finish();
                // A cancelled turn leaves a healthy warm session intact:
                // dropping it here would force the replacement prompt to
                // cold-spawn, which is exactly the "force-send closed the
                // adapter" failure. Genuine transport failures still drop it.
                let keep_warm = turn.was_cancelled() && warm.session.is_alive();
                if !keep_warm {
                    *guard = None;
                }
                return WorkerResult::Error(e.to_string());
            }
        }
    }

    let existing_sid = cli_session
        .lock()
        .ok()
        .and_then(|g| g.as_ref().filter(|(h, _)| h == spec.name).map(|(_, id)| id.clone()));
    let started = Instant::now();
    let stream_tx = tx.clone();
    let sid_store = Arc::clone(&cli_session);
    let harness_owned = spec.name.to_string();
    let cli_prompt = append_image_file_refs(prompt, images);
    let _ = tx.send(WorkerMsg::Status(format!("running {}…", spec.name)));
    let mut stream_norm = theme::StreamNormalizer::new();
    match engine.run_native_cli_streaming(
        &ctx,
        grant,
        spec.name,
        &cli_prompt,
        &allowed_tools,
        dir,
        existing_sid.as_deref(),
        |line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return;
            }
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                    if let Some(sid) = extract_cli_session_id_val(&val) {
                        if let Ok(mut g) = sid_store.lock() {
                            *g = Some((harness_owned.clone(), sid));
                        }
                    }
                    for ev in extract_cli_live_events_val(&val) {
                        let _ = stream_tx.send(ev);
                    }
                    if let Some(piece) = stream_norm.push_value(&val) {
                        let _ = stream_tx.send(WorkerMsg::TextChunk(piece));
                    }
                    return;
                }
            }
            if let Some(piece) = stream_norm.push_plain_line(line) {
                let _ = stream_tx.send(WorkerMsg::TextChunk(piece));
            }
        },
    ) {
        Ok(res) => {
            let stats = theme::parse_run_stats(&res.stdout);
            let normalized = theme::normalize_harness_output(spec.name, &res.stdout);
            let text = if normalized.trim().is_empty() && !res.stderr.trim().is_empty() {
                res.stderr.trim().to_string()
            } else if normalized.trim().is_empty() {
                "(no output)".to_string()
            } else {
                normalized
            };
            let seq = last_seq(&engine);
            let footer = format_footer(res.status_code, started.elapsed(), stats.as_ref(), res.metrics.next_fuel, seq);
            WorkerResult::Assistant {
                harness: spec.name.to_string(),
                text,
                tools: Vec::new(),
                footer,
                next_fuel: Some(res.metrics.next_fuel),
            }
        }
        Err(e) => map_runtime_error(&engine, e),
    }
}

fn map_runtime_error(engine: &MorpheusEngine, error: RuntimeError) -> WorkerResult {
    match error {
        RuntimeError::Refused { reason, detail } => {
            let ledger = engine
                .ledger()
                .last_row()
                .ok()
                .flatten()
                .map(|r| format!("seq {} · sha256:{}", r.seq, theme::short_hash(&r.row_sha256)));
            WorkerResult::Refused {
                reason,
                detail,
                ledger,
            }
        }
        other => WorkerResult::Error(other.to_string()),
    }
}

/// Launch the full-screen Ratatui control pane.
pub fn run(
    app: &App,
    role: Option<String>,
    harness: Option<String>,
    provider: Option<String>,
    base_url: Option<String>,
) -> Result<i32, CliError> {
    let prefs = TuiPrefs::load();
    let (memory_profile, state_dir) = resolve_tui_profile_state_dir(&app.dir, &prefs);
    let host = crate::sanitize_segment(&crate::host_name(), "local");
    let tab = crate::sanitize_segment(&app.tab, "main");
    let engine = MorpheusEngine::open_with_profile(&app.dir, &state_dir, &memory_profile, host, tab)?;
    let mut state = TuiState::new(app, &engine, role, harness, provider, base_url)?;

    let mut active_mouse_capture = state.mouse_capture;
    let guard = TerminalGuard::enter(active_mouse_capture)?;
    let enhanced_keys = guard.enhanced_keys;
    let backend = CrosstermBackend::new(SyncFrameWriter::new(io::stdout()));
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut dirty = true;
    let mut stream_dirty = false;
    let mut last_draw = Instant::now() - EMBLEM_FRAME_INTERVAL;
    let mut last_anim_tick = Instant::now();
    // Account for POSIX `poll(2)` integer-millisecond truncation so a 16.667ms
    // target waking at 16.0-16.3ms fires cleanly instead of sleeping another 1-2ms.
    const POLL_JITTER_ALLOWANCE: Duration = Duration::from_micros(750);

    while !state.should_quit {
        if state.mouse_capture != active_mouse_capture {
            active_mouse_capture = state.mouse_capture;
            if active_mouse_capture {
                let _ = execute!(io::stdout(), EnableMouseCapture);
            } else {
                let _ = execute!(io::stdout(), DisableMouseCapture);
            }
        }
        if state.should_suspend {
            state.should_suspend = false;
            suspend_terminal(&mut terminal, enhanced_keys, active_mouse_capture)?;
            dirty = true;
        }
        if let Some(action) = state.pending_foreground.take() {
            let outcome = run_foreground_command(
                &mut terminal,
                &action.program,
                &action.args,
                &state.dir,
                enhanced_keys,
                active_mouse_capture,
                Some(&action.banner),
            )?;
            if action.harness == state.harness {
                state.reset_cli_session();
                state.reset_warm_acp();
            }
            state.model_catalog.refresh();
            state.auth_hub.startup_notified = false;
            state.auth_hub.probe_one(
                &action.harness,
                state.provider.clone(),
                state.dir.clone(),
            );
            if action.harness == state.harness && outcome.1 {
                state.prewarm_acp();
            }
            if action.reopen_auth_modal {
                let mut modal = state
                    .auth_modal
                    .take()
                    .unwrap_or_else(|| AuthModal::open_for(&action.harness));
                modal.busy_label = None;
                modal.status_line = Some((outcome.0.clone(), outcome.1));
                state.auth_modal = Some(modal);
            } else {
                state.push_system(
                    action.title,
                    outcome.0,
                    if outcome.1 { SystemTone::Success } else { SystemTone::Warning },
                );
            }
            dirty = true;
        }

        let was_busy = state.is_busy();
        if state.poll_worker() {
            // Turn completion or approval card renders immediately; burst
            // streaming chunks coalesce to the 60Hz frame cadence.
            if !state.is_busy() || !was_busy || state.approval_modal.is_some() {
                dirty = true;
            } else {
                stream_dirty = true;
            }
        }
        if state.poll_meta() {
            dirty = true;
        }
        if state.poll_auth_hub() {
            dirty = true;
        }
        if state.poll_active_auth_login() {
            dirty = true;
        }
        if state.poll_mcp() {
            dirty = true;
        }
        if state.poll_toast_expiry() {
            dirty = true;
        }
        let picker_open = state.resume_picker.is_some();
        let index_changed = state.session_index.poll(picker_open);
        if !state.session_index.scanning && state.session_index.pending_refresh {
            state.session_index.refresh(&state.state_dir, &state.host);
        }
        if index_changed && picker_open {
            if let Some(picker) = state.resume_picker.as_mut() {
                picker.clamp_selection(&state.session_index.sessions);
            }
            dirty = true;
        }

        let auth_login_active = state
            .auth_modal
            .as_ref()
            .is_some_and(|m| m.active_login.is_some());
        let auth_busy = state.auth_modal.as_ref().is_some_and(|m| {
            m.busy_label.is_some() || m.active_login.is_some() || state.auth_hub.probing
        });
        let welcome_anim = state.entries.is_empty() && !state.is_busy();
        let busy_anim =
            state.is_busy() || (picker_open && state.session_index.scanning) || auth_busy;
        // The pentachoron lives at the top of the transcript and scrolls with
        // it, so keep a 60fps idle tick animating it *only while it is in
        // frame*. `draw_transcript` refreshes `emblem_visible` after every
        // scroll/layout change, and an off-screen emblem costs neither a
        // projection nor a tick.
        let emblem_anim = !welcome_anim && state.emblem_visible;
        let mut anim_interval = None;
        let now = Instant::now();
        if welcome_anim || busy_anim || emblem_anim {
            let tick_interval = if welcome_anim || emblem_anim {
                EMBLEM_FRAME_INTERVAL
            } else {
                BUSY_FRAME_INTERVAL
            };
            anim_interval = Some(tick_interval);
            if now.saturating_duration_since(last_anim_tick) + POLL_JITTER_ALLOWANCE
                >= tick_interval
            {
                state.tick = state.tick.wrapping_add(1);
                // Advance on a fixed grid rather than resetting to "now":
                // poll oversleep no longer stretches each frame, so the
                // rotation keeps a steady cadence instead of sawtoothing.
                // A stall big enough to miss a whole frame resyncs instead of
                // replaying the backlog as a burst (see `advance_anim_clock`).
                last_anim_tick = advance_anim_clock(last_anim_tick, tick_interval, now);
                dirty = true;
            }
        }

        if stream_dirty
            && now.saturating_duration_since(last_draw) + POLL_JITTER_ALLOWANCE
                >= EMBLEM_FRAME_INTERVAL
        {
            dirty = true;
        }

        if dirty {
            // `SyncFrameWriter` brackets the entire frame in DEC 2026
            // synchronized update and flushes it in one single syscall so
            // modern terminals swap the screen atomically with zero tearing.
            terminal.draw(|frame| draw(frame, &mut state))?;
            last_draw = Instant::now();
            dirty = false;
            stream_dirty = false;
        }

        // Compute the exact sleep budget until the next frame or chunk poll.
        let poll = {
            let now = Instant::now();
            let mut budget = if state.is_busy() || auth_login_active {
                Duration::from_millis(8)
            } else {
                Duration::from_millis(250)
            };
            if stream_dirty {
                let rem = EMBLEM_FRAME_INTERVAL
                    .saturating_sub(now.saturating_duration_since(last_draw));
                budget = budget.min(rem);
            }
            if let Some(interval) = anim_interval {
                let rem = interval.saturating_sub(now.saturating_duration_since(last_anim_tick));
                budget = budget.min(rem);
            }
            if budget <= POLL_JITTER_ALLOWANCE {
                Duration::ZERO
            } else {
                budget.max(Duration::from_millis(1))
            }
        };
        if event::poll(poll)? {
            // Drain all pending input/paste events in one batch so fast typing
            // and large pastes never lag behind the render timer.
            loop {
                match event::read()? {
                    Event::Key(key)
                        if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                    {
                        handle_key(&mut state, key);
                        dirty = true;
                    }
                    Event::Paste(text) => {
                        if let Some(modal) = state.auth_modal.as_mut() {
                            if let Some(login) = modal.active_login.as_mut() {
                                login.session.write_bytes(text.as_bytes());
                            } else if let Some(prompt) = modal.api_key_prompt.as_mut() {
                                prompt.value.push_str(text.trim());
                            }
                        } else if let Some(picker) = state.model_picker.as_mut() {
                            picker.insert_str(text.trim());
                        } else if let Some(picker) = state.resume_picker.as_mut() {
                            picker.insert_str(text.trim(), &state.session_index.sessions);
                        } else if state.team_modal.is_some()
                            || state.tree_modal.is_some()
                            || state.settings_modal.is_some()
                            || state.approval_modal.is_some()
                        {
                            // These modals own the keyboard and do not accept
                            // pasted text; never leak the payload into the
                            // hidden composer behind them.
                        } else {
                            state.handle_paste(text);
                        }
                        dirty = true;
                    }
                    Event::Mouse(mouse) => {
                        if handle_mouse(&mut state, mouse) {
                            dirty = true;
                        }
                    }
                    Event::Resize(_, _) => {
                        dirty = true;
                    }
                    _ => {}
                }
                if state.should_quit || state.should_suspend || !event::poll(Duration::ZERO)? {
                    break;
                }
            }
        }
    }

    Ok(0)
}

fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    col >= rect.x
        && col < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}

fn handle_mouse(state: &mut TuiState, mouse: MouseEvent) -> bool {
    const TRANSCRIPT_SCROLL_LINES: usize = 3;
    let col = mouse.column;
    let row = mouse.row;

    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            // Active floating modals receive clicks first; clicking outside closes them.
            if state.auth_modal.is_some() {
                let in_subflow = state.auth_modal.as_ref().is_some_and(|m| {
                    m.active_login.is_some() || m.api_key_prompt.is_some()
                });
                if !in_subflow {
                    if let Some(modal_rect) = state.hit_map.modal_rect {
                        if !rect_contains(modal_rect, col, row) {
                            state.auth_modal = None;
                            return true;
                        }
                    }
                }
                for (btn_rect, action) in state.hit_map.auth_action_buttons.clone() {
                    if rect_contains(btn_rect, col, row) {
                        execute_auth_modal_action(state, action);
                        return true;
                    }
                }
                if !in_subflow {
                    if let Some(list_rect) = state.hit_map.modal_list_area {
                        if rect_contains(list_rect, col, row) {
                            let clicked = (row - list_rect.y) as usize;
                            if clicked < state.auth_hub.entries.len() {
                                if let Some(m) = state.auth_modal.as_mut() {
                                    m.selected = clicked;
                                }
                                return true;
                            }
                        }
                    }
                }
                return false;
            }

            if state.team_modal.is_some() {
                if let Some(modal_rect) = state.hit_map.modal_rect {
                    if !rect_contains(modal_rect, col, row) {
                        state.team_modal = None;
                        return true;
                    }
                }
                for (btn_rect, action) in state.hit_map.team_action_buttons.clone() {
                    if rect_contains(btn_rect, col, row) {
                        execute_team_modal_action(state, action);
                        return true;
                    }
                }
                if let Some(list_rect) = state.hit_map.modal_list_area {
                    if rect_contains(list_rect, col, row) {
                        // Each slot row occupies 2 lines (slot header + description).
                        let clicked = ((row - list_rect.y) / 2) as usize;
                        if clicked < TeamSlot::ALL.len() {
                            let was_sel = state
                                .team_modal
                                .as_ref()
                                .is_some_and(|m| m.selected == clicked);
                            if let Some(m) = state.team_modal.as_mut() {
                                m.selected = clicked;
                            }
                            if was_sel {
                                execute_team_modal_action(state, TeamAction::PickModel);
                            }
                            return true;
                        }
                    }
                }
                return false;
            }

            if state.resume_picker.is_some() {
                if let Some(modal_rect) = state.hit_map.modal_rect {
                    if !rect_contains(modal_rect, col, row) {
                        state.resume_picker = None;
                        return true;
                    }
                }
                for (pill_rect, filter_idx) in state.hit_map.modal_filter_pills.clone() {
                    if rect_contains(pill_rect, col, row) {
                        if let Some(picker) = state.resume_picker.as_mut() {
                            picker.source_filter = filter_idx;
                            picker.selected = 0;
                            picker.clamp_selection(&state.session_index.sessions);
                        }
                        return true;
                    }
                }
                if let Some(search_rect) = state.hit_map.modal_search_inner {
                    if rect_contains(search_rect, col, row) {
                        if let Some(picker) = state.resume_picker.as_mut() {
                            let rel_col = col.saturating_sub(search_rect.x.saturating_add(2)) as usize;
                            picker.set_cursor_col(rel_col);
                        }
                        return true;
                    }
                }
                if let Some(list_rect) = state.hit_map.modal_list_area {
                    if rect_contains(list_rect, col, row) {
                        let clicked_idx =
                            state.hit_map.modal_scroll_offset + (row - list_rect.y) as usize;
                        let (was_selected, chosen) = {
                            let Some(picker) = state.resume_picker.as_ref() else {
                                return false;
                            };
                            let items = picker.filtered(&state.session_index.sessions);
                            if clicked_idx >= items.len() {
                                return false;
                            }
                            (picker.selected == clicked_idx, items[clicked_idx].clone())
                        };
                        if was_selected {
                            state.resume_picker = None;
                            state.apply_resume_session(chosen);
                        } else if let Some(picker) = state.resume_picker.as_mut() {
                            picker.selected = clicked_idx;
                        }
                        return true;
                    }
                }
                return false;
            }

            if state.model_picker.is_some() {
                if let Some(modal_rect) = state.hit_map.modal_rect {
                    if !rect_contains(modal_rect, col, row) {
                        let return_slot = state.model_picker.as_ref().and_then(|p| p.target_slot);
                        state.model_picker = None;
                        if let Some(slot) = return_slot {
                            let mut modal = TeamModal::open();
                            modal.selected = slot.index();
                            state.team_modal = Some(modal);
                        }
                        return true;
                    }
                }
                for (pill_rect, filter_idx) in state.hit_map.modal_filter_pills.clone() {
                    if rect_contains(pill_rect, col, row) {
                        if let Some(picker) = state.model_picker.as_mut() {
                            picker.harness_filter = filter_idx;
                            picker.selected = 0;
                            picker.clamp_selection();
                        }
                        return true;
                    }
                }
                if let Some(search_rect) = state.hit_map.modal_search_inner {
                    if rect_contains(search_rect, col, row) {
                        if let Some(picker) = state.model_picker.as_mut() {
                            let rel_col = col.saturating_sub(search_rect.x.saturating_add(2)) as usize;
                            picker.set_cursor_col(rel_col);
                        }
                        return true;
                    }
                }
                if let Some(list_rect) = state.hit_map.modal_list_area {
                    if rect_contains(list_rect, col, row) {
                        let clicked_idx =
                            state.hit_map.modal_scroll_offset + (row - list_rect.y) as usize;
                        let (was_selected, chosen) = {
                            let Some(picker) = state.model_picker.as_ref() else {
                                return false;
                            };
                            let items = picker.filtered();
                            if clicked_idx >= items.len() {
                                return false;
                            }
                            (picker.selected == clicked_idx, items[clicked_idx].clone())
                        };
                        if was_selected {
                            let target_slot =
                                state.model_picker.as_ref().and_then(|p| p.target_slot);
                            state.model_picker = None;
                            if let Some(slot) = target_slot {
                                state.apply_team_slot_choice(slot, chosen);
                            } else {
                                state.apply_model_choice(chosen);
                            }
                        } else if let Some(picker) = state.model_picker.as_mut() {
                            picker.selected = clicked_idx;
                        }
                        return true;
                    }
                }
                return false;
            }

            if state.tree_modal.is_some() {
                if let Some(modal_rect) = state.hit_map.modal_rect {
                    if !rect_contains(modal_rect, col, row) {
                        state.tree_modal = None;
                        return true;
                    }
                }
                if let Some(list_rect) = state.hit_map.modal_list_area {
                    if rect_contains(list_rect, col, row) {
                        let clicked_idx =
                            state.hit_map.modal_scroll_offset + (row - list_rect.y) as usize;
                        let matches = state
                            .tree_modal
                            .as_ref()
                            .map(|m| m.cached_visible().len())
                            .unwrap_or(0);
                        if clicked_idx < matches {
                            let was_sel =
                                state.tree_modal.as_ref().is_some_and(|m| m.selected == clicked_idx);
                            if let Some(m) = state.tree_modal.as_mut() {
                                m.selected = clicked_idx;
                            }
                            if was_sel {
                                handle_tree_key(
                                    state,
                                    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                                );
                            }
                            return true;
                        }
                    }
                }
                return false;
            }

            if state.settings_modal.is_some() {
                if let Some(modal_rect) = state.hit_map.modal_rect {
                    if !rect_contains(modal_rect, col, row) {
                        state.settings_modal = None;
                        return true;
                    }
                }
                if let Some(list_rect) = state.hit_map.modal_list_area {
                    if rect_contains(list_rect, col, row) {
                        let clicked_idx = (row - list_rect.y) as usize;
                        if clicked_idx < SETTINGS_COUNT {
                            let was_sel = state
                                .settings_modal
                                .as_ref()
                                .is_some_and(|m| m.selected == clicked_idx);
                            if let Some(m) = state.settings_modal.as_mut() {
                                m.selected = clicked_idx;
                            }
                            if was_sel {
                                handle_settings_key(
                                    state,
                                    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
                                );
                            }
                            return true;
                        }
                    }
                }
                return false;
            }

            // Click on persistent orchestrator team strip above composer.
            for (slot_rect, target_slot) in state.hit_map.orchestrator_strip_slots.clone() {
                if rect_contains(slot_rect, col, row) {
                    match target_slot {
                        Some(slot) => state.open_team_modal_slot(slot),
                        None => state.open_team_modal(),
                    }
                    return true;
                }
            }

            // Click on top-bar `⚙ team` or auth status pill.
            if let Some(team_rect) = state.hit_map.top_bar_team_pill {
                if rect_contains(team_rect, col, row) {
                    state.open_team_modal();
                    return true;
                }
            }
            if let Some(auth_rect) = state.hit_map.top_bar_auth_pill {
                if rect_contains(auth_rect, col, row) {
                    state.open_auth_modal();
                    return true;
                }
            }

            // Click on a slash-command hint row to select/complete it.
            if let Some(slash_rect) = state.hit_map.slash_hints_area {
                if rect_contains(slash_rect, col, row) {
                    let idx = (row - slash_rect.y) as usize;
                    if let Some(cmd) = state.hit_map.slash_cmds.get(idx).cloned() {
                        state.complete_slash_command(&cmd);
                        return true;
                    }
                }
            }

            // Click inside composer to place the text cursor accurately.
            if let Some(comp) = state.hit_map.composer_inner {
                if rect_contains(comp, col, row) {
                    state.desired_col = None;
                    state.history_nav_pure = false;
                    if state.input.is_empty() {
                        state.cursor = 0;
                    } else {
                        let lines = layout_input(&state.input, state.composer_wrap_width);
                        let target_row = (state.composer_scroll + (row - comp.y) as usize)
                            .min(lines.len().saturating_sub(1));
                        let target_col = col.saturating_sub(comp.x.saturating_add(2)) as usize;
                        state.cursor =
                            visual_to_cursor(&lines, &state.input, target_row, target_col);
                    }
                    return true;
                }
            }
            return false;
        }
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {}
        _ => return false,
    }

    let delta_up = matches!(mouse.kind, MouseEventKind::ScrollUp);

    if let Some(modal) = state.auth_modal.as_mut() {
        if delta_up {
            modal.selected = modal.selected.saturating_sub(1);
        } else if modal.selected + 1 < state.auth_hub.entries.len() {
            modal.selected += 1;
        }
        return true;
    }

    if let Some(modal) = state.team_modal.as_mut() {
        if delta_up {
            modal.selected = modal.selected.saturating_sub(1);
        } else if modal.selected + 1 < TeamSlot::ALL.len() {
            modal.selected += 1;
        }
        return true;
    }

    if let Some(picker) = state.model_picker.as_mut() {
        if delta_up {
            picker.selected = picker.selected.saturating_sub(1);
        } else {
            let len = picker.filtered().len();
            if len > 0 && picker.selected + 1 < len {
                picker.selected += 1;
            }
        }
        return true;
    }

    if let Some(picker) = state.resume_picker.as_mut() {
        if delta_up {
            picker.selected = picker.selected.saturating_sub(1);
        } else {
            let len = picker
                .filtered_indices_cached(&state.session_index.sessions, state.session_index.version)
                .len();
            if len > 0 && picker.selected + 1 < len {
                picker.selected += 1;
            }
        }
        return true;
    }

    if let Some(modal) = state.tree_modal.as_mut() {
        let rows_len = modal.cached_visible().len();
        if delta_up {
            modal.selected = modal.selected.saturating_sub(1);
        } else if rows_len > 0 && modal.selected + 1 < rows_len {
            modal.selected += 1;
        }
        return true;
    }

    if let Some(modal) = state.settings_modal.as_mut() {
        if delta_up {
            modal.selected = modal.selected.saturating_sub(1);
        } else if modal.selected + 1 < SETTINGS_COUNT {
            modal.selected += 1;
        }
        return true;
    }

    if delta_up {
        state.auto_scroll = false;
        state.scroll = state.scroll.saturating_sub(TRANSCRIPT_SCROLL_LINES);
    } else {
        state.scroll = state.scroll.saturating_add(TRANSCRIPT_SCROLL_LINES);
    }
    true
}

fn handle_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    // Route keys to active floating modals first.
    if state.approval_modal.is_some() {
        handle_approval_key(state, key);
        return;
    }
    if state.auth_modal.is_some() {
        handle_auth_key(state, key);
        return;
    }
    if state.model_picker.is_some() {
        handle_picker_key(state, key);
        return;
    }
    if state.team_modal.is_some() {
        handle_team_key(state, key);
        return;
    }
    if state.resume_picker.is_some() {
        handle_resume_key(state, key);
        return;
    }
    if state.tree_modal.is_some() {
        handle_tree_key(state, key);
        return;
    }
    if state.settings_modal.is_some() {
        handle_settings_key(state, key);
        return;
    }

    if ctrl {
        match key.code {
            KeyCode::Char('p') => {
                state.model_picker = Some(ModelPicker::open_from(&state.model_catalog, String::new()));
                return;
            }
            KeyCode::Char('g') => {
                state.open_team_modal();
                return;
            }
            KeyCode::Char('z') => {
                state.should_suspend = true;
                return;
            }
            KeyCode::Char('c') | KeyCode::Char('d') => {
                if state.is_busy() && key.code == KeyCode::Char('c') {
                    state.queued_prompts.clear();
                    state.cancel_active_turn(true, "cancelled");
                    state.push_system("cancelled", "cancelled active request", SystemTone::Warning);
                } else if key.code == KeyCode::Char('c')
                    && !state.input.is_empty()
                    && !state.quit_armed
                {
                    state.quit_armed = true;
                    state.role_toast =
                        Some("Ctrl+C again to quit · your draft is still here".into());
                } else {
                    state.should_quit = true;
                }
                return;
            }
            KeyCode::Char('s') => {
                state.force_send();
                return;
            }
            KeyCode::Char('x') => {
                if !state.queued_prompts.is_empty() {
                    let n = state.queued_prompts.len();
                    state.queued_prompts.clear();
                    state.role_toast = Some(format!(
                        "dropped {n} queued {}",
                        if n == 1 { "prompt" } else { "prompts" }
                    ));
                }
                return;
            }
            KeyCode::Char('i') => {
                state.show_inspector = !state.show_inspector;
                if state.show_inspector {
                    state.refresh_meta();
                }
                return;
            }
            KeyCode::Char('o') => {
                state.expand_tools = !state.expand_tools;
                state.rebuild_rendered_entries();
                state.role_toast = Some(if state.expand_tools {
                    "tools: expanded (Ctrl+O to collapse)".into()
                } else {
                    "tools: compact (Ctrl+O to expand)".into()
                });
                return;
            }
            KeyCode::Char('t') => {
                state.toggle_history_view(None);
                return;
            }
            KeyCode::Home => {
                state.auto_scroll = false;
                state.scroll = 0;
                return;
            }
            KeyCode::End => {
                state.auto_scroll = true;
                return;
            }
            KeyCode::Char('l') => {
                state.clear_entries();
                return;
            }
            KeyCode::Char('a') => {
                state.move_line_start();
                return;
            }
            KeyCode::Char('e') => {
                state.move_line_end();
                return;
            }
            KeyCode::Char('j') => {
                state.insert_char('\n');
                return;
            }
            KeyCode::Char('k') => {
                state.kill_to_end();
                return;
            }
            KeyCode::Char('u') => {
                if state.input.is_empty() {
                    state.auto_scroll = false;
                    state.scroll = state.scroll.saturating_sub(8);
                } else {
                    state.kill_to_start();
                }
                return;
            }
            KeyCode::Char('w') => {
                state.delete_word_back();
                return;
            }
            KeyCode::Backspace => {
                state.delete_word_back();
                return;
            }
            KeyCode::Delete => {
                state.delete_word_forward();
                return;
            }
            KeyCode::Char('v') | KeyCode::Char('V') => {
                state.paste_from_clipboard();
                return;
            }
            KeyCode::Left => {
                state.move_word_left();
                return;
            }
            KeyCode::Right => {
                state.move_word_right();
                return;
            }
            KeyCode::Up => {
                state.auto_scroll = false;
                state.scroll = state.scroll.saturating_sub(3);
                return;
            }
            KeyCode::Down => {
                state.scroll = state.scroll.saturating_add(3);
                return;
            }
            _ => {}
        }
    }

    if alt {
        match key.code {
            KeyCode::Char('b') | KeyCode::Left => {
                state.move_word_left();
                return;
            }
            KeyCode::Char('f') | KeyCode::Right => {
                state.move_word_right();
                return;
            }
            KeyCode::Up => {
                state.auto_scroll = false;
                state.scroll = state.scroll.saturating_sub(3);
                return;
            }
            KeyCode::Down => {
                state.scroll = state.scroll.saturating_add(3);
                return;
            }
            KeyCode::Backspace => {
                state.delete_word_back();
                return;
            }
            KeyCode::Char('v') | KeyCode::Char('V') => {
                state.paste_from_clipboard();
                return;
            }
            KeyCode::Char('t') | KeyCode::Char('T') => {
                state.open_team_modal();
                return;
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::BackTab => {
            state.cycle_thinking();
        }
        KeyCode::Delete => state.delete_forward(),
        KeyCode::Esc => {
            if state.is_busy() {
                state.queued_prompts.clear();
                state.cancel_active_turn(true, "cancelled");
                state.push_system("cancelled", "cancelled active request", SystemTone::Warning);
            } else if state.role_toast.is_some() {
                state.role_toast = None;
            } else if state.input.starts_with('/') {
                // Esc dismisses the slash-command palette. A normal draft is
                // preserved so an accidental Esc never throws away the prompt.
                state.input.clear();
                state.cursor = 0;
                state.composer_scroll = 0;
                state.slash_selection = 0;
                state.desired_col = None;
                state.history_idx = None;
                state.history_draft = None;
                state.history_nav_pure = false;
                state.pasted_blocks.clear();
            }
        }
        KeyCode::Enter => {
            if shift {
                state.insert_char('\n');
            } else if alt {
                if state.is_busy() || !state.queued_prompts.is_empty() {
                    state.force_send();
                } else {
                    state.insert_char('\n');
                }
            } else if state.cursor > 0 && state.input[..state.cursor].ends_with('\\') {
                // Universal backslash-Enter line continuation for terminals
                // that cannot distinguish Shift+Enter.
                state.backspace();
                state.insert_char('\n');
            } else if let Some(cmd) = state.selected_slash_command() {
                // Enter accepts the highlighted palette row. If the typed
                // input is the command itself (or already carries arguments),
                // fall through to the normal submit path so `/model opus`,
                // `/resume query`, and `/profile name` work.
                let typed = state.input.trim_end();
                let carries_arguments = typed
                    .strip_prefix(cmd.as_str())
                    .is_some_and(|rest| rest.starts_with(char::is_whitespace));
                if typed == cmd || carries_arguments {
                    state.submit();
                } else {
                    state.complete_slash_command(&cmd);
                }
            } else {
                state.submit();
            }
        }
        KeyCode::Tab => {
            if state.input.is_empty() {
                state.cycle_role();
            } else if let Some(cmd) = state.selected_slash_command() {
                state.complete_slash_command(&cmd);
            }
        }
        KeyCode::Backspace => state.backspace(),
        KeyCode::Left => state.move_left(),
        KeyCode::Right => state.move_right(),
        KeyCode::Home => state.move_line_start(),
        KeyCode::End => state.move_line_end(),
        KeyCode::Up => {
            if !state.cycle_slash_selection(false) {
                state.move_up();
            }
        }
        KeyCode::Down => {
            if !state.cycle_slash_selection(true) {
                state.move_down();
            }
        }
        KeyCode::PageUp => {
            state.auto_scroll = false;
            state.scroll = state.scroll.saturating_sub(10);
        }
        KeyCode::PageDown => {
            state.scroll = state.scroll.saturating_add(10);
        }
        KeyCode::Char(c) if !ctrl && !alt => {
            state.insert_char(c);
        }
        _ => {}
    }
}

fn draw(frame: &mut Frame, state: &mut TuiState) {
    let p = state.palette.clone();
    let area = frame.area();
    state.hit_map = UiHitMap::default();

    // Base canvas background
    frame.render_widget(Block::default().style(Style::default().bg(p.bg)), area);

    let show_orchestrator_strip = state.role == "orchestrator";
    let slash_matches = matching_slash_commands(&state.input, &state.harness, &state.harness_commands);
    let slash_height = if !slash_matches.is_empty() {
        (slash_matches.len().min(10) as u16) + 1
    } else if !state.queued_prompts.is_empty()
        || state.role_toast.is_some()
        || show_orchestrator_strip
    {
        1
    } else {
        0
    };
    // Reserve 1 col left pad + 2 cols accent bar + 1 col cursor headroom + 1 col right pad = 5.
    let composer_wrap_w = (area.width.saturating_sub(5).max(1)) as usize;
    state.composer_wrap_width = composer_wrap_w;
    let composer_visual = if state.input.is_empty() {
        Vec::new()
    } else {
        layout_input(&state.input, composer_wrap_w)
    };
    let wrapped_input_rows = composer_visual.len().max(1);
    let max_composer_rows = area
        .height
        .saturating_sub(slash_height.saturating_add(9))
        .min((area.height / 2).max(4))
        .clamp(1, 10);
    let input_lines = (wrapped_input_rows as u16).min(max_composer_rows);
    let composer_height = input_lines + 2;

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(5),
            Constraint::Length(slash_height),
            Constraint::Length(composer_height),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(area);

    if state.show_inspector && chunks[0].width >= 76 {
        let body = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(68), Constraint::Percentage(32)])
            .split(chunks[0]);
        draw_transcript(frame, body[0], state, &p);
        draw_inspector(frame, body[1], state, &p);
    } else {
        draw_transcript(frame, chunks[0], state, &p);
    }

    if !slash_matches.is_empty() {
        let selected = state.slash_selection.min(slash_matches.len() - 1);
        state.slash_selection = selected;
        state.hit_map.slash_hints_area = Some(chunks[1]);
        let visible = slash_matches.len().min(10);
        let start = slash_window_start(slash_matches.len(), selected, visible);
        state.hit_map.slash_cmds = slash_matches
            .iter()
            .skip(start)
            .take(visible)
            .map(|m| m.cmd.clone())
            .collect();
        draw_slash_hints(frame, chunks[1], &slash_matches, start, selected, &p);
    } else if let Some(front) = state.queued_prompts.front() {
        let count = state.queued_prompts.len();
        let preview_budget = (chunks[1].width as usize).saturating_sub(56).max(12);
        let preview = truncate_single_line(&front.display, preview_budget);
        let line = Line::from(vec![
            Span::styled(
                format!(" ▸ queued ({count}) "),
                Style::default()
                    .fg(p.bg)
                    .bg(p.accent_alt)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" \"{preview}\"  "),
                Style::default().fg(p.text).bg(p.surface_alt),
            ),
            Span::styled(
                "Ctrl+S / Alt+Enter",
                Style::default()
                    .fg(p.accent)
                    .bg(p.surface_alt)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" force-send now · ", Style::default().fg(p.muted).bg(p.surface_alt)),
            Span::styled(
                "Ctrl+X",
                Style::default()
                    .fg(p.warning)
                    .bg(p.surface_alt)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" drop ", Style::default().fg(p.muted).bg(p.surface_alt)),
        ]);
        frame.render_widget(
            Paragraph::new(line).style(Style::default().bg(p.surface_alt)),
            chunks[1],
        );
    } else if let Some(toast) = &state.role_toast {
        let toast = truncate_single_line(toast, chunks[1].width.saturating_sub(3) as usize);
        let line = Line::from(vec![
            Span::styled(" ▸ ", Style::default().fg(p.accent).bg(p.surface_alt)),
            Span::styled(
                toast,
                Style::default().fg(p.text_dim).bg(p.surface_alt),
            ),
        ]);
        frame.render_widget(
            Paragraph::new(line).style(Style::default().bg(p.surface_alt)),
            chunks[1],
        );
    } else if show_orchestrator_strip {
        draw_orchestrator_team_strip(frame, chunks[1], state, &p);
    }

    let any_modal_open = state.auth_modal.is_some()
        || state.team_modal.is_some()
        || state.approval_modal.is_some()
        || state.model_picker.is_some()
        || state.resume_picker.is_some()
        || state.tree_modal.is_some()
        || state.settings_modal.is_some();
    draw_composer(frame, chunks[2], state, &p, !any_modal_open, composer_visual);
    draw_top_bar(frame, chunks[3], state, &p);
    draw_bottom_bar(frame, chunks[4], state, &p);

    if let Some(approval) = &state.approval_modal {
        draw_approval_modal(frame, area, approval, &p);
    } else if state.auth_modal.is_some() {
        draw_auth_modal(frame, area, state, &p);
    } else if let Some(picker) = &state.model_picker {
        let mut hit = UiHitMap::default();
        let (current_harness, current_model) = picker
            .target_slot
            .and_then(|slot| state.orchestrator_team.get(slot))
            .map(|binding| (binding.harness.as_str(), binding.model.as_str()))
            .unwrap_or((state.harness.as_str(), state.model.as_str()));
        draw_model_picker(
            frame,
            area,
            picker,
            current_harness,
            current_model,
            &p,
            &mut hit,
        );
        state.hit_map.modal_rect = hit.modal_rect;
        state.hit_map.modal_search_inner = hit.modal_search_inner;
        state.hit_map.modal_filter_pills = hit.modal_filter_pills;
        state.hit_map.modal_list_area = hit.modal_list_area;
        state.hit_map.modal_scroll_offset = hit.modal_scroll_offset;
    } else if state.team_modal.is_some() {
        draw_team_modal(frame, area, state, &p);
    } else if let Some(picker) = state.resume_picker.as_mut() {
        let mut hit = UiHitMap::default();
        let spin_tick = (state.started_at.elapsed().as_millis() / 80) as usize;
        draw_resume_picker(
            frame,
            area,
            picker,
            &state.session_index,
            &state.tab,
            spin_tick,
            &p,
            &mut hit,
        );
        state.hit_map.modal_rect = hit.modal_rect;
        state.hit_map.modal_search_inner = hit.modal_search_inner;
        state.hit_map.modal_filter_pills = hit.modal_filter_pills;
        state.hit_map.modal_list_area = hit.modal_list_area;
        state.hit_map.modal_scroll_offset = hit.modal_scroll_offset;
    } else if let Some(tree) = &state.tree_modal {
        let mut hit = UiHitMap::default();
        draw_tree_modal(frame, area, tree, state, &p, &mut hit);
        state.hit_map.modal_rect = hit.modal_rect;
        state.hit_map.modal_list_area = hit.modal_list_area;
        state.hit_map.modal_scroll_offset = hit.modal_scroll_offset;
    } else if let Some(settings) = &state.settings_modal {
        let mut hit = UiHitMap::default();
        draw_settings_modal(frame, area, settings, state, &p, &mut hit);
        state.hit_map.modal_rect = hit.modal_rect;
        state.hit_map.modal_list_area = hit.modal_list_area;
    }
}

fn draw_top_bar(frame: &mut Frame, area: Rect, state: &mut TuiState, p: &TuiPalette) {
    let mark_color = match state.mark {
        MarkState::Marked => p.success,
        MarkState::Pending => p.warning,
        MarkState::VerificationFailed => p.error,
    };
    let mark_glyph = match state.mark {
        MarkState::Marked => "✓",
        MarkState::Pending => "○",
        MarkState::VerificationFailed => "✗",
    };

    let emblem = ["◇", "◈", "◆", "❖"][((state.started_at.elapsed().as_millis() / 240) as usize) % 4];
    let freehand_on = state.effective_freehand() == FreehandMode::On;

    let mut left = vec![
        Span::styled(
            format!(" {emblem} MORPHEUS "),
            Style::default()
                .fg(p.accent)
                .bg(p.surface)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("· ", Style::default().fg(p.muted).bg(p.surface)),
        Span::styled(
            format!("{} ", state.role),
            Style::default().fg(p.accent_alt).bg(p.surface),
        ),
    ];
    if state.role == "orchestrator" {
        let role_start_x = area.x.saturating_add(
            left.iter()
                .take(2)
                .map(|s| str_display_width(s.content.as_ref()) as u16)
                .sum::<u16>(),
        );
        let team_label = if state.orchestrator_team.delegation_active() {
            format!(" ⚙ team {}/3 · ^G ", state.orchestrator_team.configured_count())
        } else {
            " ⚙ setup team · ^G ".to_string()
        };
        let pill_bg = if state.orchestrator_team.delegation_active() {
            p.accent
        } else {
            p.warning
        };
        left.push(Span::styled(
            team_label,
            Style::default()
                .fg(p.bg)
                .bg(pill_bg)
                .add_modifier(Modifier::BOLD),
        ));
        let end_x = area.x.saturating_add(
            left.iter()
                .map(|s| str_display_width(s.content.as_ref()) as u16)
                .sum::<u16>(),
        );
        left.push(Span::styled(" ", Style::default().bg(p.surface)));
        // Clicking either `orchestrator` or its attached `⚙ team` badge opens the team modal.
        state.hit_map.top_bar_team_pill = Some(Rect {
            x: role_start_x,
            y: area.y,
            width: end_x.saturating_sub(role_start_x),
            height: 1,
        });
    }
    left.extend([
        Span::styled("· ", Style::default().fg(p.muted).bg(p.surface)),
        Span::styled(
            format!("{} ", theme::harness_display(&state.harness)),
            Style::default()
                .fg(p.text)
                .bg(p.surface)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("({}) ", execution_mode_label(&state.harness)),
            Style::default().fg(p.muted).bg(p.surface),
        ),
        Span::styled("· ", Style::default().fg(p.muted).bg(p.surface)),
        Span::styled(
            format!("{} ", state.model),
            Style::default().fg(p.text_dim).bg(p.surface),
        ),
    ]);
    if let Some(auth_entry) = state.auth_hub.entry(&state.harness) {
        if auth_entry.status == AuthStatusKind::SignedOut {
            let pill_x = area.x.saturating_add(
                left.iter()
                    .map(|s| str_display_width(s.content.as_ref()) as u16)
                    .sum::<u16>(),
            );
            let label = " ○ signed out ";
            let pill_w = str_display_width(label) as u16;
            left.push(Span::styled(
                label,
                Style::default()
                    .fg(p.bg)
                    .bg(p.warning)
                    .add_modifier(Modifier::BOLD),
            ));
            left.push(Span::styled(" ", Style::default().bg(p.surface)));
            state.hit_map.top_bar_auth_pill = Some(Rect {
                x: pill_x,
                y: area.y,
                width: pill_w,
                height: 1,
            });
        } else if state.harness == "agy"
            && agy_model_bucket_exhausted(&auth_entry.quota_buckets, &state.model).is_some()
        {
            let pill_x = area.x.saturating_add(
                left.iter()
                    .map(|s| str_display_width(s.content.as_ref()) as u16)
                    .sum::<u16>(),
            );
            let label = " ⚠ quota 0% ";
            let pill_w = str_display_width(label) as u16;
            left.push(Span::styled(
                label,
                Style::default()
                    .fg(p.bg)
                    .bg(p.error)
                    .add_modifier(Modifier::BOLD),
            ));
            left.push(Span::styled(" ", Style::default().bg(p.surface)));
            state.hit_map.top_bar_auth_pill = Some(Rect {
                x: pill_x,
                y: area.y,
                width: pill_w,
                height: 1,
            });
        }
    }
    if let Some(lvl) = &state.thinking_level {
        let supported = harness_supports_thinking_in_tui(&state.harness);
        left.push(Span::styled(
            if supported {
                format!(" think:{lvl} ")
            } else {
                format!(" think:{lvl} (n/a) ")
            },
            if supported {
                Style::default()
                    .fg(p.bg)
                    .bg(p.accent_alt)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(p.muted).bg(p.surface_alt)
            },
        ));
        left.push(Span::styled(" ", Style::default().bg(p.surface)));
    }
    if !state.queued_prompts.is_empty() {
        left.push(Span::styled(
            format!(" queued ({}) ", state.queued_prompts.len()),
            Style::default()
                .fg(p.bg)
                .bg(p.accent_alt)
                .add_modifier(Modifier::BOLD),
        ));
        left.push(Span::styled(" ", Style::default().bg(p.surface)));
    }
    if state.memory_profile != "default" {
        left.push(Span::styled(
            format!(" mem:{} ", state.memory_profile),
            Style::default()
                .fg(p.bg)
                .bg(p.accent)
                .add_modifier(Modifier::BOLD),
        ));
        left.push(Span::styled(" ", Style::default().bg(p.surface)));
    }
    if let Some(meta) = &state.resumed_meta {
        match state.history_view {
            HistoryViewMode::Full => {
                left.push(Span::styled(
                    format!(" ◈ {}t · full ", meta.turns),
                    Style::default().fg(p.accent).bg(p.surface_alt),
                ));
            }
            HistoryViewMode::AgentContext => {
                left.push(Span::styled(
                    " ◈ agent-ctx ",
                    Style::default()
                        .fg(p.bg)
                        .bg(p.accent)
                        .add_modifier(Modifier::BOLD),
                ));
            }
        }
        left.push(Span::styled(" ", Style::default().bg(p.surface)));
    }
    if state.naked_mode {
        left.push(Span::styled(
            " ⚡ naked ",
            Style::default()
                .fg(p.bg)
                .bg(p.success)
                .add_modifier(Modifier::BOLD),
        ));
        left.push(Span::styled(" ", Style::default().bg(p.surface)));
    }
    if freehand_on {
        let freehand_warn = state.model_tier == ModelTier::Lower
            || !harness_supports_freehand_in_tui(&state.harness);
        left.push(Span::styled(
            " ✋ freehand ",
            Style::default()
                .fg(p.bg)
                .bg(if freehand_warn { p.warning } else { p.accent })
                .add_modifier(Modifier::BOLD),
        ));
        left.push(Span::styled(" ", Style::default().bg(p.surface)));
    }

    let right_text = format!(
        "fuel {}/{} · {} {} · {} ",
        state.fuel,
        state.max_fuel,
        mark_glyph,
        theme::mark_label(state.mark),
        p.name,
    );

    let left_len: usize = left.iter().map(|s| s.content.chars().count()).sum();
    let pad = (area.width as usize).saturating_sub(left_len + right_text.chars().count());

    let mut spans = left;
    spans.push(Span::styled(
        " ".repeat(pad),
        Style::default().bg(p.surface),
    ));
    spans.push(Span::styled(
        format!("fuel {}/{} ", state.fuel, state.max_fuel),
        Style::default().fg(p.text_dim).bg(p.surface),
    ));
    spans.push(Span::styled("· ", Style::default().fg(p.muted).bg(p.surface)));
    spans.push(Span::styled(
        format!("{mark_glyph} {} ", theme::mark_label(state.mark)),
        Style::default().fg(mark_color).bg(p.surface),
    ));
    spans.push(Span::styled("· ", Style::default().fg(p.muted).bg(p.surface)));
    spans.push(Span::styled(
        format!("{} ", p.name),
        Style::default().fg(p.muted).bg(p.surface),
    ));

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(p.surface)),
        area,
    );
}

/// Rows the pentachoron emblem occupies inside a viewport of `height` rows.
/// Mirrors the row clamp in [`render_3d_morpheus_emblem`] so the scroll code
/// can tell whether the emblem is in frame without running the 4D projection.
fn welcome_emblem_rows(height: u16) -> usize {
    (height.saturating_sub(11) as usize)
        .clamp(14, 28)
        .min(height as usize)
}

/// Static part of the title page below the pentachoron: wordmark, tagline,
/// role, and first-run hints. Kept separate from the emblem so it can still be
/// drawn when only this tail remains in frame.
fn welcome_tail(role: &str, p: &TuiPalette) -> Vec<Line<'static>> {
    let mut tail: Vec<Line<'static>> = Vec::new();
    tail.push(Line::default());
    const WORDMARK: &[&str] = &[
        "█▄ ▄█  ▄▀▀▄  █▀▀▄  █▀▀▄  █  █  █▀▀▀  █  █  ▄▀▀▀",
        "█ ▀ █  █  █  █▄▄▀  █▄▄▀  █▄▄█  █▀▀   █  █   ▀▀▄",
        "▀   ▀   ▀▀   ▀  ▀  ▀     ▀  ▀  ▀▀▀▀   ▀▀   ▀▀▀ ",
    ];
    for row in WORDMARK {
        tail.push(Line::from(Span::styled(
            (*row).to_string(),
            Style::default().fg(p.text).add_modifier(Modifier::BOLD),
        )));
    }
    tail.push(Line::from(vec![
        Span::styled("◆ ", Style::default().fg(p.accent).add_modifier(Modifier::BOLD)),
        Span::styled(
            "T H E   P A R E T O - O P T I M A L   H A R N E S S",
            Style::default().fg(p.muted),
        ),
    ]));
    tail.push(Line::default());
    tail.push(Line::from(vec![
        Span::styled(
            format!("{role} "),
            Style::default()
                .fg(p.accent_alt)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("({}) · Tab to cycle roles", role_description(role)),
            Style::default().fg(p.text_dim),
        ),
    ]));
    tail.push(Line::from(vec![
        Span::styled("/model", Style::default().fg(p.accent)),
        Span::styled(" fuzzy-find models · ", Style::default().fg(p.muted)),
        Span::styled("/freehand", Style::default().fg(p.accent)),
        Span::styled(" bash-only · ", Style::default().fg(p.muted)),
        Span::styled("/theme", Style::default().fg(p.accent)),
        Span::styled(" palettes · ", Style::default().fg(p.muted)),
        Span::styled("Ctrl+I", Style::default().fg(p.accent)),
        Span::styled(" inspector", Style::default().fg(p.muted)),
    ]));
    tail
}

/// The welcome title page: the pentachoron emblem, wordmark, tagline, and
/// first-run hints. It is rendered at the top of the transcript stream (not
/// pinned to the viewport) so it scrolls up with the conversation exactly like
/// the turns below it.
fn welcome_lines(
    role: &str,
    elapsed_secs: f64,
    width: u16,
    height: u16,
    p: &TuiPalette,
) -> Vec<Line<'static>> {
    welcome_lines_culled(role, elapsed_secs, width, height, p, true)
}

/// Build the title page, optionally skipping the 4D projection while keeping
/// its exact row budget. The transcript scrolls the emblem above the fold
/// before the wordmark/hints tail, so the tail can still be on screen after
/// the emblem itself has left the viewport. In that window the projection must
/// not run: blank rows stand in for it so scroll math stays unchanged.
fn welcome_lines_culled(
    role: &str,
    elapsed_secs: f64,
    width: u16,
    height: u16,
    p: &TuiPalette,
    show_emblem: bool,
) -> Vec<Line<'static>> {
    let mut welcome: Vec<Line<'static>> = if show_emblem {
        render_3d_morpheus_emblem(elapsed_secs, width, height, p)
    } else {
        vec![Line::default(); welcome_emblem_rows(height)]
    };
    welcome.extend(welcome_tail(role, p));
    // Per-line alignment keeps the title page centered when it shares a
    // paragraph with the left-aligned transcript turns.
    for line in &mut welcome {
        line.alignment = Some(ratatui::layout::Alignment::Center);
    }
    welcome
}

/// Wrapped height of the whole title page (emblem + tail + turn separator).
/// Row count is independent of animation time, so this can be cached per
/// `(width, height, role)` and reused while the page is scrolled out of frame.
/// It deliberately measures blank emblem rows instead of projecting the 4D
/// shape, so even the first measurement costs nothing.
fn welcome_block_rows(role: &str, width: u16, height: u16, p: &TuiPalette) -> usize {
    let mut hero = welcome_lines_culled(role, 0.0, width, height, p, false);
    hero.push(Line::default());
    wrapped_line_count(&hero, width)
}

/// Compose the visible slice of the scrollable transcript for a viewport that
/// starts at `view_start`. The title page is the first block of the stream, so
/// it is included exactly when the viewport intersects it and skipped like any
/// other turn once it has scrolled above the fold. Returns the lines to render
/// and the number of content rows skipped above the first rendered line.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn compose_transcript_view(
    hero: &[Line<'static>],
    hero_rows: usize,
    rendered_entries: &[Vec<Line<'static>>],
    entry_heights: &[(u16, usize)],
    history_rows: usize,
    live_lines: Vec<Line<'static>>,
    view_start: usize,
    viewport_h: usize,
) -> (Vec<Line<'static>>, usize) {
    let view_end = view_start.saturating_add(viewport_h);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut row_cursor = 0usize;
    let mut skipped_rows = 0usize;
    let mut started_collecting = false;

    if hero_rows > 0 {
        if view_start < hero_rows {
            lines.extend(hero.iter().cloned());
            started_collecting = true;
        } else {
            skipped_rows = hero_rows;
        }
        row_cursor = hero_rows;
    }

    for (rendered, &(_, entry_h)) in rendered_entries.iter().zip(entry_heights.iter()) {
        if entry_h == 0 || rendered.is_empty() {
            continue;
        }
        let entry_end = row_cursor.saturating_add(entry_h);
        if !started_collecting && entry_end <= view_start {
            skipped_rows = entry_end;
            row_cursor = entry_end;
            continue;
        }
        if row_cursor >= view_end {
            break;
        }
        started_collecting = true;
        lines.extend(rendered.iter().cloned());
        lines.push(Line::default());
        row_cursor = entry_end;
    }

    if hero_rows.saturating_add(history_rows) < view_end {
        lines.extend(live_lines);
    }

    (lines, skipped_rows)
}

/// Resolve the transcript's next scroll offset and follow mode.
///
/// Follow mode pins the viewport to the bottom. A reader who scrolled up keeps
/// their absolute offset as content grows. If live content shrinks beneath them
/// (for example a long turn collapses into a final entry), clamp to the new
/// bottom but stay in reading mode instead of snapping back to follow mode.
fn resolve_transcript_scroll(
    auto_scroll: bool,
    scroll: usize,
    max_scroll: usize,
    previous_max_scroll: usize,
) -> (usize, bool) {
    if auto_scroll {
        return (max_scroll, true);
    }
    if scroll >= max_scroll {
        return (max_scroll, max_scroll >= previous_max_scroll);
    }
    (scroll, false)
}

/// Borrow a `Line` without cloning any of its `Span` strings.
fn borrow_line<'a>(line: &'a Line<'_>) -> Line<'a> {
    Line {
        spans: line
            .spans
            .iter()
            .map(|s| Span::styled(Cow::Borrowed(s.content.as_ref()), s.style))
            .collect(),
        style: line.style,
        alignment: line.alignment,
    }
}

/// Exact wrapped row count for a single `Line` matching
/// `Paragraph::wrap(Wrap { trim: false }).line_count(width)`.
///
/// Fast-paths pure printable ASCII lines whose total byte length fits inside
/// `width` (guaranteed 1 row, zero allocations, zero `WordWrapper` work), and
/// falls back to Ratatui's `Paragraph::line_count` on a borrowed `Line` (zero
/// `String` clones) for wrapped or non-ASCII lines.
fn wrapped_single_line_count(line: &Line<'_>, width: u16) -> usize {
    if width == 0 {
        return 1;
    }
    let w = width as usize;
    let mut ascii_bytes = 0usize;
    let mut has_non_space = false;
    let mut pure_ascii = true;
    for span in &line.spans {
        let s = span.content.as_ref();
        ascii_bytes = ascii_bytes.saturating_add(s.len());
        if ascii_bytes > w {
            pure_ascii = false;
            break;
        }
        for &b in s.as_bytes() {
            if !(0x20..=0x7e).contains(&b) {
                pure_ascii = false;
                break;
            }
            if b != b' ' {
                has_non_space = true;
            }
        }
        if !pure_ascii {
            break;
        }
    }
    if pure_ascii && (ascii_bytes == 0 || has_non_space) {
        return 1;
    }
    Paragraph::new(vec![borrow_line(line)])
        .wrap(Wrap { trim: false })
        .line_count(width)
}

/// Incrementally parse newly appended bytes of `state.live_text` into
/// `cached_live_complete_lines` (with per-line wrapped heights) and
/// `cached_live_tail_line`, turning O(N^2) per-chunk streaming markdown into
/// O(chunk_len).
fn update_live_markdown_cache(state: &mut TuiState, width: u16, p: &TuiPalette) {
    if state.cached_live_version != state.live_text_version {
        if state.live_text.len() < state.cached_live_bytes {
            state.invalidate_live_cache();
        }
        let remainder = &state.live_text[state.cached_live_bytes..];
        let mut cursor = 0usize;
        while let Some(nl_rel) = remainder[cursor..].find('\n') {
            let line_end = cursor + nl_rel;
            let raw = remainder[cursor..line_end].trim_end_matches('\r');
            let before = state.cached_live_complete_lines.len();
            render_markdown_line(
                &mut state.cached_live_complete_lines,
                &mut state.cached_live_in_code,
                raw,
                p,
            );
            if state.cached_live_width == width {
                for line in &state.cached_live_complete_lines[before..] {
                    let h = wrapped_single_line_count(line, width);
                    state.cached_live_complete_heights.push(h);
                    state.cached_live_complete_rows =
                        state.cached_live_complete_rows.saturating_add(h);
                }
            }
            cursor = line_end + 1;
        }
        state.cached_live_bytes += cursor;

        let tail = remainder[cursor..].trim_end_matches('\r');
        if tail.is_empty() {
            state.cached_live_tail_line = None;
        } else {
            let mut tmp_in_code = state.cached_live_in_code;
            let mut tmp_lines = Vec::with_capacity(1);
            render_markdown_line(&mut tmp_lines, &mut tmp_in_code, tail, p);
            state.cached_live_tail_line = tmp_lines.into_iter().next();
        }
        state.cached_live_version = state.live_text_version;
    }

    if state.cached_live_width != width {
        state.cached_live_complete_heights.clear();
        state
            .cached_live_complete_heights
            .reserve(state.cached_live_complete_lines.len());
        let mut total = 0usize;
        for line in &state.cached_live_complete_lines {
            let h = wrapped_single_line_count(line, width);
            state.cached_live_complete_heights.push(h);
            total = total.saturating_add(h);
        }
        state.cached_live_complete_rows = total;
        state.cached_live_width = width;
    }
}

fn draw_transcript(frame: &mut Frame, area: Rect, state: &mut TuiState, p: &TuiPalette) {
    let inner = Rect {
        x: area.x.saturating_add(2),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(4),
        height: area.height.saturating_sub(1),
    };
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if state.entries.is_empty() && !state.is_busy() {
        state.emblem_visible = true;
        let welcome = welcome_lines(
            &state.role,
            state.started_at.elapsed().as_secs_f64(),
            inner.width,
            inner.height,
            p,
        );
        let content_h = welcome.len() as u16;
        let top_pad = inner.height.saturating_sub(content_h) / 2;
        let centered_area = Rect {
            x: inner.x,
            y: inner.y.saturating_add(top_pad),
            width: inner.width,
            height: inner.height.saturating_sub(top_pad),
        };
        // Avoid running WordWrapper over the emblem on wide terminals where
        // every welcome line already fits in `inner.width`.
        let needs_wrap = inner.width < 76;
        let para = if needs_wrap {
            Paragraph::new(welcome).wrap(Wrap { trim: false })
        } else {
            Paragraph::new(welcome)
        };
        frame.render_widget(para, centered_area);
        return;
    }

    // The welcome title page is the first block of the transcript stream, so
    // the pentachoron and wordmark scroll up with the turns below them instead
    // of being pinned in place or vanishing when the first turn arrives.
    //
    // Its wrapped height only depends on geometry + role, so cache it: once
    // the page has scrolled out of frame the height is still needed for scroll
    // math, but the 4D emblem itself must not be projected again.
    let hero_rows = match state.welcome_rows_cache.as_ref() {
        Some((w, h, role, rows))
            if *w == inner.width && *h == inner.height && role == &state.role =>
        {
            *rows
        }
        _ => {
            let rows = welcome_block_rows(&state.role, inner.width, inner.height, p);
            state.welcome_rows_cache =
                Some((inner.width, inner.height, state.role.clone(), rows));
            rows
        }
    };

    // Lazily maintain per-entry wrapped heights for the active viewport width
    // so summing history height and culling off-screen entries is O(entries)
    // with zero per-frame allocations.
    if state.rendered_entry_heights.len() != state.rendered_entries.len() {
        state
            .rendered_entry_heights
            .resize(state.rendered_entries.len(), (0, 0));
    }
    let mut history_rows = 0usize;
    for index in 0..state.entries.len() {
        if state.rendered_entry_heights[index].0 != inner.width {
            let mut temp = Vec::new();
            let height = {
                let lines: &[Line<'static>] = match state.rendered_entries[index].as_ref() {
                    Some(lines) => lines,
                    None => {
                        render_entry(
                            &mut temp,
                            &state.entries[index],
                            &state.palette,
                            state.expand_tools,
                            state.history_view,
                        );
                        &temp
                    }
                };
                if lines.is_empty() {
                    0
                } else {
                    wrapped_line_count(lines, inner.width).saturating_add(1)
                }
            };
            state.rendered_entry_heights[index] = (inner.width, height);
        }
        history_rows = history_rows.saturating_add(state.rendered_entry_heights[index].1);
    }

    // Wall-clock animation phases stay constant regardless of whether the
    // 60Hz pentachoron is in frame.
    let elapsed_ms = state.started_at.elapsed().as_millis() as usize;
    let spin_tick = elapsed_ms / 80;
    let wave_tick = elapsed_ms / 90;
    let cursor_on = (elapsed_ms / 400).is_multiple_of(2);

    // Bounded live tool window, incrementally-cached streaming markdown,
    // cached rolling thinking ticker, and activity wave while busy.
    let mut live_pre_lines: Vec<Line<'static>> = Vec::new();
    let mut live_post_lines: Vec<Line<'static>> = Vec::new();
    let mut has_cached_live_text = false;
    let mut cursor_on_last_complete = false;
    if state.is_busy() {
        let max_w = inner.width.max(20) as usize;
        if !state.live_tools.is_empty() {
            if state.expand_tools {
                if state.live_tools.len() > LIVE_TOOL_WINDOW {
                    let all_refs: Vec<&ToolPill> = state.live_tools.iter().collect();
                    live_pre_lines.push(render_expanded_tools_header(&all_refs, p));
                }
                for tool in &state.live_tools {
                    live_pre_lines.push(render_tool_pill(tool, p, spin_tick, None));
                }
            } else {
                let (hidden, visible) = select_live_tools(&state.live_tools, LIVE_TOOL_WINDOW);
                if !hidden.is_empty() {
                    live_pre_lines.push(render_collapsed_tools_header(&hidden, p, true, max_w));
                }
                for tool in visible {
                    live_pre_lines.push(render_tool_pill(tool, p, spin_tick, Some(max_w)));
                }
            }
        }
        let recently_active = state
            .live_last_event_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(3));
        if !state.live_text.is_empty() {
            update_live_markdown_cache(state, inner.width, p);
            has_cached_live_text = true;
            live_pre_lines.push(Line::from(vec![
                Span::styled("▎ ", Style::default().fg(p.accent_alt)),
                Span::styled(
                    theme::harness_display(&state.harness),
                    Style::default()
                        .fg(p.accent_alt)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            if let Some(tail) = &state.cached_live_tail_line {
                let mut tail_line = tail.clone();
                if cursor_on && !state.live_phase_thought {
                    tail_line
                        .spans
                        .push(Span::styled("▍", Style::default().fg(p.accent)));
                }
                live_post_lines.push(tail_line);
            } else if cursor_on
                && !state.live_phase_thought
                && !state.cached_live_complete_lines.is_empty()
            {
                cursor_on_last_complete = true;
            }
        }
        if !state.live_thought.is_empty() && (state.live_text.is_empty() || state.live_phase_thought) {
            let thought_w = max_w.saturating_sub(4).max(16);
            let cache_key = (state.live_thought_version, thought_w);
            if state.cached_thought_key != cache_key {
                state.cached_thought_tail = wrap_thought_tail(&state.live_thought, thought_w, 4);
                state.cached_thought_key = cache_key;
            }
            if !state.cached_thought_tail.is_empty() {
                let mut hdr = vec![
                    Span::styled("▎ ", Style::default().fg(p.accent_alt)),
                    Span::styled(
                        "thinking",
                        Style::default()
                            .fg(p.text_dim)
                            .add_modifier(Modifier::ITALIC | Modifier::BOLD),
                    ),
                ];
                if state.live_steps > 1 {
                    hdr.push(Span::styled(
                        format!(" · step {}", state.live_steps),
                        Style::default().fg(p.muted),
                    ));
                }
                if state.live_thought_chars > 0 {
                    hdr.push(Span::styled(
                        format!(" · {}", format_compact_chars(state.live_thought_chars)),
                        Style::default().fg(p.muted),
                    ));
                }
                live_post_lines.push(Line::from(hdr));
                let last_idx = state.cached_thought_tail.len() - 1;
                for (idx, line_text) in state.cached_thought_tail.iter().enumerate() {
                    let mut spans = vec![
                        Span::styled("  ", Style::default().fg(p.muted)),
                        Span::styled(
                            line_text.clone(),
                            Style::default()
                                .fg(if idx == last_idx { p.text_dim } else { p.muted })
                                .add_modifier(Modifier::ITALIC),
                        ),
                    ];
                    if idx == last_idx && cursor_on && state.live_phase_thought {
                        spans.push(Span::styled("▍", Style::default().fg(p.accent)));
                    }
                    live_post_lines.push(Line::from(spans));
                }
            }
        }
        let wave = render_activity_wave(wave_tick);
        let elapsed = state
            .busy_since
            .map(|t| format!("{:.1}s", t.elapsed().as_secs_f64()))
            .unwrap_or_default();
        let status = state
            .live_status
            .as_deref()
            .unwrap_or("working");
        let mut status_spans = vec![
            Span::styled(format!("{wave} "), Style::default().fg(p.accent)),
            Span::styled(
                status.to_string(),
                Style::default().fg(p.text).add_modifier(Modifier::BOLD),
            ),
        ];
        if !state.live_tools.is_empty() {
            let done_count = state.live_tools.iter().filter(|t| !t.running).count();
            let total_count = state.live_tools.len();
            status_spans.push(Span::styled(
                format!(" · {done_count}/{total_count} tools"),
                Style::default().fg(p.text_dim),
            ));
        }
        if state.live_stream_chars > 0 {
            status_spans.push(Span::styled(
                format!(" · ↓ {}", format_compact_chars(state.live_stream_chars)),
                Style::default().fg(p.muted),
            ));
        }
        if recently_active {
            status_spans.push(Span::styled(" · ● live", Style::default().fg(p.success)));
        } else if let Some(since) = state.live_last_event_at {
            let quiet_secs = since.elapsed().as_secs();
            if quiet_secs >= 3 {
                status_spans.push(Span::styled(
                    format!(" · ◌ wait {quiet_secs}s"),
                    Style::default().fg(p.warning),
                ));
            }
        }
        status_spans.push(Span::styled(
            format!("  {elapsed}"),
            Style::default().fg(p.muted),
        ));
        status_spans.push(Span::styled(
            "  · Ctrl+S / Alt+Enter force-send · Esc cancel",
            Style::default().fg(p.muted),
        ));
        live_post_lines.push(Line::from(status_spans));
    }

    let live_pre_rows = wrapped_line_count(&live_pre_lines, inner.width);
    let live_complete_rows = if has_cached_live_text {
        state.cached_live_complete_rows
    } else {
        0
    };
    let live_post_rows = wrapped_line_count(&live_post_lines, inner.width);
    let live_rows = live_pre_rows
        .saturating_add(live_complete_rows)
        .saturating_add(live_post_rows);
    let total_lines = hero_rows
        .saturating_add(history_rows)
        .saturating_add(live_rows);
    let viewport_h = inner.height as usize;

    let centered = total_lines < viewport_h;
    if centered {
        // The title page and the first turns share one centered page while
        // they still fit; each new turn makes the block grow, nudging the
        // title page upward until the stream starts scrolling for good.
        state.scroll = 0;
        state.last_max_scroll = 0;
    } else {
        let max_scroll = total_lines.saturating_sub(viewport_h);
        let previous_max_scroll = state.last_max_scroll;
        state.last_max_scroll = max_scroll;
        let (scroll, auto_scroll) = resolve_transcript_scroll(
            state.auto_scroll,
            state.scroll,
            max_scroll,
            previous_max_scroll,
        );
        state.scroll = scroll;
        state.auto_scroll = auto_scroll;
    }

    let emblem_rows = welcome_emblem_rows(inner.height);
    let title_in_frame = centered || state.scroll < hero_rows;
    let emblem_in_frame = centered || state.scroll < emblem_rows;
    state.emblem_visible = emblem_in_frame;

    // Project the 4D pentachoron only while some of it is in frame. The
    // wordmark/hints below it are part of the same title page and can still be
    // visible after the emblem has scrolled fully above the fold; in that
    // window `welcome_lines_culled` emits blank rows of the same height so the
    // scroll math is identical without running the projection.
    let hero = if title_in_frame {
        let mut hero = welcome_lines_culled(
            &state.role,
            state.started_at.elapsed().as_secs_f64(),
            inner.width,
            inner.height,
            p,
            emblem_in_frame,
        );
        hero.push(Line::default());
        hero
    } else {
        Vec::new()
    };

    // Find the entries intersecting the viewport, then trim the render cache
    // to that window (plus a tail) before borrowing lines for Ratatui.
    let viewport_focus = if centered || viewport_h == 0 {
        None
    } else {
        let view_start = state.scroll;
        let view_end = view_start.saturating_add(viewport_h);
        let mut row_cursor = hero_rows;
        let mut first = None;
        let mut last = 0usize;
        for (index, &(_, entry_h)) in state
            .rendered_entry_heights
            .iter()
            .enumerate()
            .take(state.entries.len())
        {
            if entry_h == 0 {
                continue;
            }
            let entry_end = row_cursor.saturating_add(entry_h);
            if entry_end > view_start && row_cursor < view_end {
                first.get_or_insert(index);
                last = index;
            }
            row_cursor = entry_end;
            if row_cursor >= view_end {
                break;
            }
        }
        first.map(|first| (first, last))
    };
    state.trim_render_cache(viewport_focus);

    if centered {
        // The centered title page only exists while the whole transcript fits;
        // ensure any evicted entries are ready before borrowing them.
        for index in 0..state.entries.len() {
            if state.rendered_entries[index].is_none() {
                let mut lines = Vec::new();
                render_entry(
                    &mut lines,
                    &state.entries[index],
                    &state.palette,
                    state.expand_tools,
                    state.history_view,
                );
                state.rendered_entries[index] = Some(lines);
            }
        }
        let mut borrowed: Vec<Line<'_>> = Vec::with_capacity(total_lines + 4);
        borrowed.extend(hero.iter().map(borrow_line));
        for rendered in state.rendered_entries.iter().flatten() {
            if rendered.is_empty() {
                continue;
            }
            borrowed.extend(rendered.iter().map(borrow_line));
            borrowed.push(Line::default());
        }
        borrowed.extend(live_pre_lines.iter().map(borrow_line));
        if has_cached_live_text {
            let last_idx = state.cached_live_complete_lines.len().saturating_sub(1);
            for (idx, line) in state.cached_live_complete_lines.iter().enumerate() {
                let mut b = borrow_line(line);
                if cursor_on_last_complete && idx == last_idx {
                    b.spans.push(Span::styled("▍", Style::default().fg(p.accent)));
                }
                borrowed.push(b);
            }
        }
        borrowed.extend(live_post_lines.iter().map(borrow_line));
        let para = Paragraph::new(borrowed).wrap(Wrap { trim: false });
        let actual_rows = total_lines.min(viewport_h) as u16;
        let top_pad = inner.height.saturating_sub(actual_rows) / 2;
        let anchored = Rect {
            x: inner.x,
            y: inner.y.saturating_add(top_pad),
            width: inner.width,
            height: actual_rows,
        };
        frame.render_widget(para, anchored);
    } else {
        // Zero-String-clone viewport culling across hero, history entries, AND
        // long streaming live responses: only lines intersecting
        // `[view_start, view_start + viewport_h)` are handed to Ratatui.
        let view_start = state.scroll;
        let view_end = view_start.saturating_add(viewport_h);
        if let Some((first, last)) = viewport_focus {
            for index in first..=last {
                if state.rendered_entries[index].is_none() {
                    let mut lines = Vec::new();
                    render_entry(
                        &mut lines,
                        &state.entries[index],
                        &state.palette,
                        state.expand_tools,
                        state.history_view,
                    );
                    state.rendered_entries[index] = Some(lines);
                }
            }
        }
        let mut borrowed: Vec<Line<'_>> = Vec::with_capacity(viewport_h + 16);
        let mut row_cursor = 0usize;
        let mut skipped_rows = 0usize;
        let mut started_collecting = false;

        if hero_rows > 0 {
            if view_start < hero_rows {
                borrowed.extend(hero.iter().map(borrow_line));
                started_collecting = true;
            } else {
                skipped_rows = hero_rows;
            }
            row_cursor = hero_rows;
        }

        for (index, &(_, entry_h)) in state.rendered_entry_heights.iter().enumerate() {
            if entry_h == 0 {
                continue;
            }
            let entry_end = row_cursor.saturating_add(entry_h);
            if !started_collecting && entry_end <= view_start {
                skipped_rows = entry_end;
                row_cursor = entry_end;
                continue;
            }
            if row_cursor >= view_end {
                break;
            }
            let Some(rendered) = state.rendered_entries[index].as_ref() else {
                row_cursor = entry_end;
                continue;
            };
            if rendered.is_empty() {
                row_cursor = entry_end;
                continue;
            }
            started_collecting = true;
            borrowed.extend(rendered.iter().map(borrow_line));
            borrowed.push(Line::default());
            row_cursor = entry_end;
        }

        let live_start = hero_rows.saturating_add(history_rows);
        if live_start < view_end {
            row_cursor = live_start;
            let pre_end = row_cursor.saturating_add(live_pre_rows);
            if live_pre_rows > 0 {
                if !started_collecting && pre_end <= view_start {
                    skipped_rows = pre_end;
                } else if row_cursor < view_end {
                    started_collecting = true;
                    borrowed.extend(live_pre_lines.iter().map(borrow_line));
                }
                row_cursor = pre_end;
            }

            if has_cached_live_text {
                let last_idx = state.cached_live_complete_lines.len().saturating_sub(1);
                for (idx, (line, &h)) in state
                    .cached_live_complete_lines
                    .iter()
                    .zip(state.cached_live_complete_heights.iter())
                    .enumerate()
                {
                    let line_end = row_cursor.saturating_add(h);
                    if !started_collecting && line_end <= view_start {
                        skipped_rows = line_end;
                        row_cursor = line_end;
                        continue;
                    }
                    if row_cursor >= view_end {
                        break;
                    }
                    started_collecting = true;
                    let mut b = borrow_line(line);
                    if cursor_on_last_complete && idx == last_idx {
                        b.spans.push(Span::styled("▍", Style::default().fg(p.accent)));
                    }
                    borrowed.push(b);
                    row_cursor = line_end;
                }
            }

            if live_post_rows > 0 && row_cursor < view_end {
                borrowed.extend(live_post_lines.iter().map(borrow_line));
            }
        }

        let para = Paragraph::new(borrowed).wrap(Wrap { trim: false });
        let local_scroll = view_start
            .saturating_sub(skipped_rows)
            .min(u16::MAX as usize) as u16;
        frame.render_widget(para.scroll((local_scroll, 0)), inner);
    }
}

fn format_compact_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn format_compact_chars(chars: usize) -> String {
    if chars >= 1000 {
        format!("{:.1}k chars", chars as f64 / 1000.0)
    } else {
        format!("{chars} chars")
    }
}

fn render_entry(
    lines: &mut Vec<Line<'static>>,
    entry: &EntryKind,
    p: &TuiPalette,
    expand_tools: bool,
    history_view: HistoryViewMode,
) {
    match entry {
        EntryKind::User { text } => {
            for (idx, line) in text.lines().enumerate() {
                let prefix = if idx == 0 {
                    vec![
                        Span::styled("▎ ", Style::default().fg(p.accent).bg(p.surface)),
                        Span::styled(
                            "you  ",
                            Style::default()
                                .fg(p.accent)
                                .bg(p.surface)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]
                } else {
                    vec![
                        Span::styled("▎ ", Style::default().fg(p.accent).bg(p.surface)),
                        Span::styled("     ", Style::default().bg(p.surface)),
                    ]
                };
                let mut spans = prefix;
                spans.push(Span::styled(
                    format!("{line} "),
                    Style::default().fg(p.text).bg(p.surface),
                ));
                lines.push(Line::from(spans));
            }
        }
        EntryKind::Assistant {
            harness,
            text,
            tools,
            footer,
        } => {
            lines.push(Line::from(vec![
                Span::styled("▎ ", Style::default().fg(p.accent_alt)),
                Span::styled(
                    theme::harness_display(harness),
                    Style::default()
                        .fg(p.accent_alt)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            if !tools.is_empty() {
                if !expand_tools && tools.len() > FOLD_TOOL_THRESHOLD {
                    let all_refs: Vec<&ToolPill> = tools.iter().collect();
                    lines.push(render_collapsed_tools_header(&all_refs, p, false, 120));
                    for tool in tools.iter().filter(|t| t.is_error) {
                        lines.push(render_tool_pill(tool, p, 0, Some(120)));
                    }
                } else {
                    if expand_tools && tools.len() > FOLD_TOOL_THRESHOLD {
                        let all_refs: Vec<&ToolPill> = tools.iter().collect();
                        lines.push(render_expanded_tools_header(&all_refs, p));
                    }
                    let clamp = if expand_tools { None } else { Some(120) };
                    for tool in tools {
                        lines.push(render_tool_pill(tool, p, 0, clamp));
                    }
                }
            }
            render_markdown(lines, text, p);
            lines.push(Line::from(vec![
                Span::styled("  ", Style::default()),
                Span::styled(footer.clone(), Style::default().fg(p.muted)),
            ]));
        }
        EntryKind::Refusal {
            reason,
            detail,
            ledger,
            hint,
        } => {
            lines.push(Line::from(vec![
                Span::styled("▎ ", Style::default().fg(p.error).bg(p.surface)),
                Span::styled(
                    format!("⊘ REFUSED · {reason} "),
                    Style::default()
                        .fg(p.error)
                        .bg(p.surface)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled("▎ ", Style::default().fg(p.error)),
                Span::styled(detail.clone(), Style::default().fg(p.text)),
            ]));
            if let Some(l) = ledger {
                lines.push(Line::from(vec![
                    Span::styled("▎ ", Style::default().fg(p.error)),
                    Span::styled(format!("ledger  {l}"), Style::default().fg(p.muted)),
                ]));
            }
            lines.push(Line::from(vec![
                Span::styled("▎ ", Style::default().fg(p.error)),
                Span::styled(format!("hint    {hint}"), Style::default().fg(p.warning)),
            ]));
        }
        EntryKind::System { title, body, tone } => {
            let bar_color = match tone {
                SystemTone::Accent => p.accent,
                SystemTone::Success => p.success,
                SystemTone::Warning => p.warning,
                SystemTone::Error => p.error,
            };
            lines.push(Line::from(vec![
                Span::styled("▎ ", Style::default().fg(bar_color)),
                Span::styled(
                    title.clone(),
                    Style::default()
                        .fg(bar_color)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            let is_diff_card = title.starts_with("git diff");
            for line in body.lines() {
                let style = if is_diff_card {
                    if line.starts_with("diff --git ")
                        || line.starts_with("index ")
                        || line.starts_with("--- ")
                        || line.starts_with("+++ ")
                    {
                        Style::default().fg(p.text).add_modifier(Modifier::BOLD)
                    } else if line.starts_with("@@ ") {
                        Style::default().fg(p.accent_alt)
                    } else if line.starts_with('+') {
                        Style::default().fg(p.success)
                    } else if line.starts_with('-') {
                        Style::default().fg(p.error)
                    } else {
                        Style::default().fg(p.text_dim)
                    }
                } else {
                    Style::default().fg(p.text_dim)
                };
                lines.push(Line::from(vec![
                    Span::styled("▎ ", Style::default().fg(p.muted)),
                    Span::styled(line.to_string(), style),
                ]));
            }
        }
        EntryKind::ReplayedUser { text, in_handoff } => {
            if history_view == HistoryViewMode::AgentContext {
                return;
            }
            for (idx, line) in text.lines().enumerate() {
                let mut spans = if idx == 0 {
                    let mut head = vec![
                        Span::styled("▎ ", Style::default().fg(p.accent).bg(p.surface)),
                        Span::styled(
                            "you",
                            Style::default()
                                .fg(p.accent)
                                .bg(p.surface)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ];
                    if *in_handoff {
                        head.push(Span::styled(
                            " ◈ ",
                            Style::default().fg(p.accent_alt).bg(p.surface),
                        ));
                    } else {
                        head.push(Span::styled("  ", Style::default().bg(p.surface)));
                    }
                    head
                } else {
                    vec![
                        Span::styled("▎ ", Style::default().fg(p.accent).bg(p.surface)),
                        Span::styled(
                            if *in_handoff { "      " } else { "     " },
                            Style::default().bg(p.surface),
                        ),
                    ]
                };
                spans.push(Span::styled(
                    format!("{line} "),
                    Style::default().fg(p.text).bg(p.surface),
                ));
                lines.push(Line::from(spans));
            }
        }
        EntryKind::ReplayedAssistant {
            harness,
            text,
            tools,
            footer,
        } => {
            if history_view == HistoryViewMode::AgentContext {
                return;
            }
            lines.push(Line::from(vec![
                Span::styled("▎ ", Style::default().fg(p.accent_alt)),
                Span::styled(
                    theme::harness_display(harness),
                    Style::default()
                        .fg(p.accent_alt)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            if !tools.is_empty() {
                if !expand_tools && tools.len() > FOLD_TOOL_THRESHOLD {
                    let all_refs: Vec<&ToolPill> = tools.iter().collect();
                    lines.push(render_collapsed_tools_header(&all_refs, p, false, 120));
                    for tool in tools.iter().filter(|t| t.is_error) {
                        lines.push(render_tool_pill(tool, p, 0, Some(120)));
                    }
                } else {
                    if expand_tools && tools.len() > FOLD_TOOL_THRESHOLD {
                        let all_refs: Vec<&ToolPill> = tools.iter().collect();
                        lines.push(render_expanded_tools_header(&all_refs, p));
                    }
                    let clamp = if expand_tools { None } else { Some(120) };
                    for tool in tools {
                        lines.push(render_tool_pill(tool, p, 0, clamp));
                    }
                }
            }
            if !text.trim().is_empty() {
                render_markdown(lines, text, p);
            }
            if !footer.trim().is_empty() {
                lines.push(Line::from(vec![
                    Span::styled("  ", Style::default()),
                    Span::styled(footer.clone(), Style::default().fg(p.muted)),
                ]));
            }
        }
        EntryKind::ContextBoundary {
            session_label,
            turns,
            tools,
            source_bytes,
            mode_label,
            target_label,
            wire_summary,
            packet_hash,
            mark_state,
            handle_count,
            wire_payload_chars,
            handoff_verbatim,
            file_path,
            is_native,
            delivered,
        } => {
            let accent = if *is_native { p.success } else { p.accent };
            let glyph = if *is_native { "⚡" } else { "◈" };
            let size_label = if *source_bytes > 0 {
                format!(" ({})", format_compact_bytes(*source_bytes))
            } else {
                String::new()
            };
            let status_tag = if *is_native {
                if *delivered {
                    "native thread active"
                } else {
                    "native thread attached"
                }
            } else if packet_hash.is_some() {
                if *delivered {
                    "sent to agent"
                } else {
                    "queued for next prompt"
                }
            } else {
                "local tab"
            };

            match history_view {
                HistoryViewMode::Full => {
                    lines.push(Line::from(vec![
                        Span::styled("──── ", Style::default().fg(p.muted)),
                        Span::styled(
                            format!("{glyph} resumed {session_label} "),
                            Style::default().fg(accent).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("· {turns} turns · {tools} tools{size_label} "),
                            Style::default().fg(p.text_dim),
                        ),
                        Span::styled("────", Style::default().fg(p.muted)),
                    ]));
                    let above_note = if *is_native {
                        "↑ full .jsonl replayed above · ↓ native session resumes directly"
                    } else if packet_hash.is_some() {
                        "↑ full .jsonl replayed above (0 tokens re-sent · ◈ marks carried intents)"
                    } else {
                        "↑ tab history replayed above (local display only)"
                    };
                    lines.push(Line::from(vec![
                        Span::styled("▎ ", Style::default().fg(accent)),
                        Span::styled(above_note, Style::default().fg(p.muted)),
                    ]));
                    lines.push(Line::from(vec![
                        Span::styled("▎ ", Style::default().fg(accent)),
                        Span::styled(
                            format!("↓ agent sees ({status_tag}): "),
                            Style::default()
                                .fg(p.text_dim)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(wire_summary.clone(), Style::default().fg(p.text)),
                    ]));
                    lines.push(Line::from(vec![
                        Span::styled("▎ ", Style::default().fg(p.muted)),
                        Span::styled(
                            "Ctrl+T",
                            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(" toggle Agent Context view · ", Style::default().fg(p.muted)),
                        Span::styled(
                            "Ctrl+O",
                            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(" tools · ", Style::default().fg(p.muted)),
                        Span::styled(
                            "Ctrl+Home",
                            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(" top", Style::default().fg(p.muted)),
                    ]));
                }
                HistoryViewMode::AgentContext => {
                    lines.push(Line::from(vec![
                        Span::styled("════ ", Style::default().fg(accent)),
                        Span::styled(
                            format!("{glyph} AGENT WIRE CONTEXT · {session_label} "),
                            Style::default()
                                .fg(accent)
                                .bg(p.surface)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!("({mode_label} · {status_tag}) "),
                            Style::default().fg(p.text_dim).bg(p.surface),
                        ),
                        Span::styled("════", Style::default().fg(accent)),
                    ]));
                    lines.push(Line::from(vec![
                        Span::styled("▎ ", Style::default().fg(accent)),
                        Span::styled("target   ", Style::default().fg(p.muted)),
                        Span::styled(target_label.clone(), Style::default().fg(p.text)),
                    ]));
                    if let Some(hash) = packet_hash {
                        let mark = mark_state.as_deref().unwrap_or("Pending");
                        lines.push(Line::from(vec![
                            Span::styled("▎ ", Style::default().fg(accent)),
                            Span::styled("packet   ", Style::default().fg(p.muted)),
                            Span::styled(
                                format!("sha256:{hash} · mark {mark} · {handle_count} handles"),
                                Style::default().fg(p.text),
                            ),
                        ]));
                        let wire_bytes = *wire_payload_chars as u64;
                        let savings = if *source_bytes > wire_bytes && *source_bytes > 0 {
                            let pct = 100.0 * (1.0 - (wire_bytes as f64 / *source_bytes as f64));
                            format!(
                                "{} on wire vs {} full history ({:.0}% saved)",
                                format_compact_chars(*wire_payload_chars),
                                format_compact_bytes(*source_bytes),
                                pct.clamp(0.0, 99.9)
                            )
                        } else {
                            format!("{} on wire", format_compact_chars(*wire_payload_chars))
                        };
                        lines.push(Line::from(vec![
                            Span::styled("▎ ", Style::default().fg(accent)),
                            Span::styled("payload  ", Style::default().fg(p.muted)),
                            Span::styled(savings, Style::default().fg(p.success)),
                        ]));
                    } else {
                        lines.push(Line::from(vec![
                            Span::styled("▎ ", Style::default().fg(accent)),
                            Span::styled("mode     ", Style::default().fg(p.muted)),
                            Span::styled(wire_summary.clone(), Style::default().fg(p.text)),
                        ]));
                    }
                    lines.push(Line::from(vec![
                        Span::styled("▎ ", Style::default().fg(accent)),
                        Span::styled("source   ", Style::default().fg(p.muted)),
                        Span::styled(file_path.clone(), Style::default().fg(p.text_dim)),
                    ]));
                    if let Some(verbatim) = handoff_verbatim {
                        lines.push(Line::from(Span::styled(
                            "▎ ",
                            Style::default().fg(p.muted),
                        )));
                        lines.push(Line::from(vec![
                            Span::styled("▎ ", Style::default().fg(accent)),
                            Span::styled(
                                "Verbatim user intent carried to agent:",
                                Style::default()
                                    .fg(p.accent_alt)
                                    .add_modifier(Modifier::BOLD),
                            ),
                        ]));
                        for vline in verbatim.lines() {
                            lines.push(Line::from(vec![
                                Span::styled("│  ", Style::default().fg(p.muted)),
                                Span::styled(vline.to_string(), Style::default().fg(p.text)),
                            ]));
                        }
                    }
                    lines.push(Line::from(Span::styled(
                        "▎ ",
                        Style::default().fg(p.muted),
                    )));
                    lines.push(Line::from(vec![
                        Span::styled("▎ ", Style::default().fg(p.muted)),
                        Span::styled(
                            "Ctrl+T",
                            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!(
                                " return to Full Conversation view ({turns} turns · {tools} tools{size_label})"
                            ),
                            Style::default().fg(p.muted),
                        ),
                    ]));
                }
            }
        }
    }
}

/// Reap any lingering `running` tool pills when the agent advances to a new
/// reasoning/output phase so dropped `ToolEnd` notifications never pin zombie
/// spinners into the live tool window.
fn reap_stale_running_tools(tools: &mut [ToolPill]) {
    for tool in tools {
        if tool.running {
            tool.running = false;
            tool.duration_ms = tool.started_at.map(|s| s.elapsed().as_millis() as u64);
        }
    }
}

/// Word-wrap streaming thought text to `width` and return the newest `max_lines`
/// non-empty lines so the live tail is always visible instead of freezing on
/// the first 80 characters of a long paragraph.
fn wrap_thought_tail(raw: &str, width: usize, max_lines: usize) -> Vec<String> {
    if width == 0 || max_lines == 0 {
        return Vec::new();
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let wrapped = layout_input(trimmed, width);
    let non_empty: Vec<String> = wrapped
        .into_iter()
        .map(|l| l.text.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let start = non_empty.len().saturating_sub(max_lines);
    non_empty.into_iter().skip(start).collect()
}

/// 5-cell smooth oscillating wave indicator so busy turns always show clear
/// kinetic motion even during silent model or command waits.
fn render_activity_wave(tick: usize) -> &'static str {
    const FRAMES: &[&str] = &[
        "●•···",
        "•●•··",
        "··●•·",
        "···●•",
        "····●",
        "···●•",
        "··●•·",
        "•●•··",
    ];
    FRAMES[tick % FRAMES.len()]
}

/// Truncate at a Unicode scalar boundary, appending an ellipsis when text was
/// dropped. Used by `/skills show` for long SKILL.md bodies.
fn truncate_chars(raw: &str, max_chars: usize) -> String {
    if raw.chars().count() <= max_chars {
        return raw.to_string();
    }
    let mut out = raw.chars().take(max_chars).collect::<String>();
    out.push('…');
    out
}

fn truncate_single_line(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(max_chars.min(raw.len()));
    let mut count = 0usize;
    let mut in_space = true;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            in_space = true;
            continue;
        }
        if in_space && count > 0 {
            if count == max_chars {
                if max_chars == 1 {
                    return "…".to_string();
                }
                out.pop();
                out.push('…');
                return out;
            }
            out.push(' ');
            count += 1;
        }
        in_space = false;
        if count == max_chars {
            if max_chars == 1 {
                return "…".to_string();
            }
            out.pop();
            out.push('…');
            return out;
        }
        out.push(ch);
        count += 1;
    }
    out
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        format!("{}m{:02}s", secs / 60, secs % 60)
    }
}

fn summarize_tool_counts(tools: &[&ToolPill]) -> String {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for tool in tools {
        if let Some((_, count)) = counts.iter_mut().find(|(name, _)| *name == tool.tool.as_str()) {
            *count += 1;
        } else {
            counts.push((tool.tool.as_str(), 1));
        }
    }
    let max_groups = 4;
    let mut parts: Vec<String> = counts
        .iter()
        .take(max_groups)
        .map(|(name, count)| {
            if *count > 1 {
                format!("{name}×{count}")
            } else {
                (*name).to_string()
            }
        })
        .collect();
    if counts.len() > max_groups {
        parts.push(format!("+{} more", counts.len() - max_groups));
    }
    parts.join(", ")
}

/// Partition live tools into `(hidden, visible)` while preserving chronological
/// order. Active (`running`) tools always stay visible, then the most recent
/// errors and trailing completed calls fill up to `window` visible rows.
fn select_live_tools(
    tools: &[ToolPill],
    window: usize,
) -> (Vec<&ToolPill>, Vec<&ToolPill>) {
    if tools.len() <= window {
        return (Vec::new(), tools.iter().collect());
    }
    let mut keep = vec![false; tools.len()];
    let mut kept = 0usize;

    // 1. All currently running tools stay pinned so active work is never hidden.
    for (idx, tool) in tools.iter().enumerate() {
        if tool.running {
            keep[idx] = true;
            kept += 1;
        }
    }
    // 2. Fill remaining slots from the newest tools backwards.
    for idx in (0..tools.len()).rev() {
        if kept >= window {
            break;
        }
        if !keep[idx] {
            keep[idx] = true;
            kept += 1;
        }
    }
    // 3. If an earlier error would be hidden, keep the most recent error visible too.
    if let Some(err_idx) = tools
        .iter()
        .enumerate()
        .rev()
        .find(|(idx, t)| t.is_error && !keep[*idx])
        .map(|(idx, _)| idx)
    {
        keep[err_idx] = true;
    }

    let mut hidden = Vec::new();
    let mut visible = Vec::new();
    for (idx, tool) in tools.iter().enumerate() {
        if keep[idx] {
            visible.push(tool);
        } else {
            hidden.push(tool);
        }
    }
    (hidden, visible)
}

fn render_collapsed_tools_header(
    tools: &[&ToolPill],
    p: &TuiPalette,
    is_live: bool,
    max_width: usize,
) -> Line<'static> {
    let total = tools.len();
    let errors = tools.iter().filter(|t| t.is_error).count();
    let grouped = summarize_tool_counts(tools);
    let total_ms: u64 = tools.iter().filter_map(|t| t.duration_ms).sum();

    let lead = if is_live {
        format!("  ▸ +{total} earlier {}", if total == 1 { "tool" } else { "tools" })
    } else {
        format!("  ▸ {total} {}", if total == 1 { "tool" } else { "tools" })
    };
    let hint = " · Ctrl+O expand";
    let err_part = if errors > 0 {
        format!(" · {errors} {}", if errors == 1 { "error" } else { "errors" })
    } else {
        String::new()
    };
    let dur_part = if !is_live && total_ms > 0 {
        format!(" · {}", format_duration_ms(total_ms))
    } else {
        String::new()
    };

    let fixed_len = lead.chars().count()
        + err_part.chars().count()
        + dur_part.chars().count()
        + hint.chars().count()
        + 3;
    let group_budget = max_width.saturating_sub(fixed_len);

    let mut spans = vec![Span::styled(lead, Style::default().fg(p.muted))];
    if !grouped.is_empty() && group_budget >= 6 {
        spans.push(Span::styled(
            format!(" · {}", truncate_single_line(&grouped, group_budget)),
            Style::default().fg(p.text_dim),
        ));
    }
    if !dur_part.is_empty() {
        spans.push(Span::styled(dur_part, Style::default().fg(p.muted)));
    }
    if !err_part.is_empty() {
        spans.push(Span::styled(err_part, Style::default().fg(p.error)));
    }
    spans.push(Span::styled(hint, Style::default().fg(p.muted)));
    Line::from(spans)
}

fn render_expanded_tools_header(tools: &[&ToolPill], p: &TuiPalette) -> Line<'static> {
    let total = tools.len();
    Line::from(vec![
        Span::styled(
            format!("  ▾ {total} tools"),
            Style::default().fg(p.text_dim),
        ),
        Span::styled(" · Ctrl+O collapse", Style::default().fg(p.muted)),
    ])
}

fn render_tool_pill(
    tool: &ToolPill,
    p: &TuiPalette,
    tick: usize,
    max_width: Option<usize>,
) -> Line<'static> {
    let (icon, icon_color) = if tool.running {
        let frame = SPINNER_FRAMES[tick % SPINNER_FRAMES.len()];
        (format!("  {frame} "), p.accent)
    } else if tool.is_error {
        ("  ✗ ".to_string(), p.error)
    } else {
        ("  ✓ ".to_string(), p.success)
    };

    let dur_label = if tool.running {
        tool.started_at
            .map(|s| format!("  {}", format_duration_ms(s.elapsed().as_millis() as u64)))
            .unwrap_or_default()
    } else {
        tool.duration_ms
            .map(|ms| format!("  {}", format_duration_ms(ms)))
            .unwrap_or_default()
    };

    let elided_label = tool
        .elided
        .as_ref()
        .map(|h| format!("  ◆ elided -> {}", theme::short_hash(h)))
        .unwrap_or_default();

    let mut spans = vec![
        Span::styled(icon, Style::default().fg(icon_color)),
        Span::styled(
            tool.tool.clone(),
            Style::default()
                .fg(p.code_fg)
                .add_modifier(Modifier::BOLD),
        ),
    ];

    if !tool.summary.is_empty() {
        let summary_text = if let Some(limit) = max_width {
            let overhead = 4
                + tool.tool.chars().count()
                + 2
                + elided_label.chars().count()
                + dur_label.chars().count();
            let avail = limit.saturating_sub(overhead);
            if avail >= 4 {
                truncate_single_line(&tool.summary, avail)
            } else {
                String::new()
            }
        } else {
            tool.summary.clone()
        };
        if !summary_text.is_empty() {
            spans.push(Span::styled(
                format!("  {summary_text}"),
                Style::default().fg(p.text_dim),
            ));
        }
    }
    if !elided_label.is_empty() {
        spans.push(Span::styled(elided_label, Style::default().fg(p.warning)));
    }
    if !dur_label.is_empty() {
        spans.push(Span::styled(dur_label, Style::default().fg(p.muted)));
    }
    Line::from(spans)
}

fn render_markdown_line(
    lines: &mut Vec<Line<'static>>,
    in_code: &mut bool,
    raw: &str,
    p: &TuiPalette,
) {
    if let Some(rest) = raw.trim_start().strip_prefix("```") {
        *in_code = !*in_code;
        if *in_code {
            let lang = rest.trim();
            let label = if lang.is_empty() { "code" } else { lang };
            lines.push(Line::from(vec![
                Span::styled("  ▎ ", Style::default().fg(p.muted).bg(p.surface_alt)),
                Span::styled(
                    format!("{label} "),
                    Style::default().fg(p.muted).bg(p.surface_alt),
                ),
            ]));
        }
        return;
    }
    if *in_code {
        lines.push(Line::from(vec![
            Span::styled("  ▎ ", Style::default().fg(p.accent).bg(p.surface_alt)),
            Span::styled(
                format!("{raw} "),
                Style::default().fg(p.code_fg).bg(p.surface_alt),
            ),
        ]));
        return;
    }

    if let Some(heading) = raw
        .strip_prefix("### ")
        .or_else(|| raw.strip_prefix("## "))
        .or_else(|| raw.strip_prefix("# "))
    {
        lines.push(Line::from(vec![
            Span::styled("  ", Style::default()),
            Span::styled(
                heading.to_string(),
                Style::default()
                    .fg(p.accent)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
        return;
    }

    let mut spans = vec![Span::styled("  ", Style::default())];
    spans.extend(parse_inline_markdown(raw, p));
    lines.push(Line::from(spans));
}

fn render_markdown(lines: &mut Vec<Line<'static>>, text: &str, p: &TuiPalette) {
    let mut in_code = false;
    for raw in text.lines() {
        render_markdown_line(lines, &mut in_code, raw, p);
    }
}

fn parse_inline_markdown(line: &str, p: &TuiPalette) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut chars = line.chars().peekable();
    let mut buf = String::new();

    while let Some(ch) = chars.next() {
        if ch == '`' {
            if !buf.is_empty() {
                spans.push(Span::styled(
                    std::mem::take(&mut buf),
                    Style::default().fg(p.text),
                ));
            }
            let mut code = String::new();
            for next in chars.by_ref() {
                if next == '`' {
                    break;
                }
                code.push(next);
            }
            spans.push(Span::styled(
                format!(" {code} "),
                Style::default().fg(p.code_fg).bg(p.surface_alt),
            ));
        } else if ch == '*' && chars.peek() == Some(&'*') {
            chars.next();
            if !buf.is_empty() {
                spans.push(Span::styled(
                    std::mem::take(&mut buf),
                    Style::default().fg(p.text),
                ));
            }
            let mut bold = String::new();
            while let Some(next) = chars.next() {
                if next == '*' && chars.peek() == Some(&'*') {
                    chars.next();
                    break;
                }
                bold.push(next);
            }
            spans.push(Span::styled(
                bold,
                Style::default()
                    .fg(p.text)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            buf.push(ch);
        }
    }

    if !buf.is_empty() {
        spans.push(Span::styled(buf, Style::default().fg(p.text)));
    }
    if spans.is_empty() {
        spans.push(Span::styled("", Style::default().fg(p.text)));
    }
    spans
}

fn draw_inspector(frame: &mut Frame, area: Rect, state: &TuiState, p: &TuiPalette) {
    let panel = Block::default().style(Style::default().bg(p.surface));
    frame.render_widget(panel, area);

    let inner = Rect {
        x: area.x.saturating_add(1),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut lines: Vec<Line<'static>> = vec![
        Line::from(Span::styled(
            "X-RAY INSPECTOR",
            Style::default()
                .fg(p.accent)
                .add_modifier(Modifier::BOLD),
        )),
        Line::default(),
    ];

    if let Some(meta) = &state.resumed_meta {
        lines.push(Line::from(Span::styled(
            "RESUMED CONTEXT",
            Style::default().fg(p.accent_alt).add_modifier(Modifier::BOLD),
        )));
        lines.push(kv_line("session", &meta.session_label, p));
        lines.push(kv_line(
            "on screen",
            &format!(
                "{} turns · {} tools ({})",
                meta.turns,
                meta.tools,
                format_compact_bytes(meta.source_bytes)
            ),
            p,
        ));
        lines.push(kv_line(
            "wire",
            &if meta.is_native {
                format!("{} (native)", meta.mode_label)
            } else if meta.wire_payload_chars > 0 {
                format!(
                    "{} · {} ({})",
                    meta.mode_label,
                    format_compact_chars(meta.wire_payload_chars),
                    if meta.delivered { "sent" } else { "queued" }
                )
            } else {
                meta.mode_label.clone()
            },
            p,
        ));
        lines.push(kv_line(
            "view",
            match state.history_view {
                HistoryViewMode::Full => "full history (Ctrl+T)",
                HistoryViewMode::AgentContext => "agent context (Ctrl+T)",
            },
            p,
        ));
        lines.push(Line::default());
    }

    let snap = &state.inspector;
    lines.push(Line::from(Span::styled(
        "POLICY & GRANT",
        Style::default().fg(p.muted).add_modifier(Modifier::BOLD),
    )));
    if let Some(a) = snap.axes {
        let fh = state.freehand_override.unwrap_or(a.freehand);
        lines.push(kv_line(
            "freehand",
            if fh == FreehandMode::On { "on (bash)" } else { "off" },
            p,
        ));
        lines.push(kv_line(
            "receipts",
            if a.receipts == ReceiptsMode::Handle { "handle" } else { "full" },
            p,
        ));
        lines.push(kv_line(
            "edg",
            if a.edg == EdgMode::GdrCcs { "gdr_ccs" } else { "off" },
            p,
        ));
        lines.push(kv_line(
            "meter",
            if a.budget_meter == BudgetMeterMode::Visible { "visible" } else { "off" },
            p,
        ));
    }
    if let Some(g) = snap.grant {
        lines.push(kv_line("fuel cap", &format!("{}/{}", state.fuel, g.max_fuel), p));
        lines.push(kv_line("epoch", &g.policy_epoch.to_string(), p));
    }
    lines.push(kv_line("barricade", if snap.barricade { "on" } else { "off" }, p));
    lines.push(Line::default());

    lines.push(Line::from(Span::styled(
        "SIGHT LEDGER",
        Style::default().fg(p.muted).add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(vec![
        Span::styled("chain    ", Style::default().fg(p.muted)),
        Span::styled(
            if snap.chain_ok {
                format!("✓ ok ({} rows)", snap.row_count)
            } else {
                "✗ BROKEN".into()
            },
            Style::default().fg(if snap.chain_ok { p.success } else { p.error }),
        ),
    ]));
    for (seq, kind) in &snap.recent_rows {
        let color = match kind {
            RowKind::DeliveryRefused | RowKind::VerificationFailed => p.error,
            RowKind::MarkRecorded => p.success,
            _ => p.text_dim,
        };
        lines.push(Line::from(vec![
            Span::styled(format!("#{:<2} ", seq), Style::default().fg(p.muted)),
            Span::styled(format!("{:?}", kind), Style::default().fg(color)),
        ]));
    }
    if let Some(branch) = &snap.git_branch {
        lines.push(Line::from(vec![
            Span::styled("git      ", Style::default().fg(p.muted)),
            Span::styled(branch.clone(), Style::default().fg(p.accent)),
        ]));
    }
    if !snap.instructions.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(Span::styled(
            if snap.workspace_trusted {
                "RULES (ACTIVE)"
            } else {
                "RULES (UNTRUSTED)"
            },
            Style::default()
                .fg(if snap.workspace_trusted { p.muted } else { p.warning })
                .add_modifier(Modifier::BOLD),
        )));
        for item in snap.instructions.iter().take(5) {
            lines.push(Line::from(vec![
                Span::styled("  ", Style::default()),
                Span::styled(item.clone(), Style::default().fg(p.text_dim)),
            ]));
        }
    }
    lines.push(Line::default());

    lines.push(Line::from(Span::styled(
        "MODELS",
        Style::default().fg(p.muted).add_modifier(Modifier::BOLD),
    )));
    for m in snap.models.iter().take(6) {
        let active = m == &state.model;
        lines.push(Line::from(vec![
            Span::styled(
                if active { "● " } else { "  " },
                Style::default().fg(p.accent),
            ),
            Span::styled(
                m.clone(),
                Style::default()
                    .fg(if active { p.accent } else { p.text_dim })
                    .add_modifier(if active { Modifier::BOLD } else { Modifier::empty() }),
            ),
        ]));
    }
    lines.push(Line::default());

    lines.push(Line::from(Span::styled(
        "HARNESSES",
        Style::default().fg(p.muted).add_modifier(Modifier::BOLD),
    )));
    for h in all_harness_specs() {
        if h.name == "hashmal-py" {
            continue;
        }
        let active = h.name == state.harness;
        lines.push(Line::from(vec![
            Span::styled(
                if active { "▸ " } else { "  " },
                Style::default().fg(p.accent),
            ),
            Span::styled(
                h.name,
                Style::default()
                    .fg(if active { p.accent } else { p.text_dim })
                    .add_modifier(if active { Modifier::BOLD } else { Modifier::empty() }),
            ),
            Span::styled(
                format!(" · {}", execution_mode_label(h.name)),
                Style::default().fg(p.muted),
            ),
        ]));
    }

    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
}

fn kv_line(k: &str, v: &str, p: &TuiPalette) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{k:<9} "), Style::default().fg(p.muted)),
        Span::styled(v.to_string(), Style::default().fg(p.text)),
    ])
}

#[derive(Debug)]
struct SlashMatch {
    cmd: String,
    desc: String,
    harness: Option<String>,
}

fn draw_slash_hints(
    frame: &mut Frame,
    area: Rect,
    matches: &[SlashMatch],
    start: usize,
    selected: usize,
    p: &TuiPalette,
) {
    frame.render_widget(Clear, area);
    let mut lines = Vec::new();
    for (offset, m) in matches.iter().skip(start).take(10).enumerate() {
        let is_selected = start + offset == selected;
        let row_bg = if is_selected { p.surface } else { p.surface_alt };
        let mut spans = vec![
            Span::styled(
                if is_selected { " ▸ " } else { "   " },
                Style::default()
                    .fg(p.accent)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{:<14}", m.cmd),
                Style::default()
                    .fg(if m.harness.is_some() {
                        p.accent_alt
                    } else {
                        p.accent
                    })
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        if let Some(h) = &m.harness {
            spans.push(Span::styled(
                format!("[{h}] "),
                Style::default()
                    .fg(p.accent_alt)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        spans.push(Span::styled(
            format!(" {}", m.desc),
            Style::default()
                .fg(if is_selected { p.text } else { p.text_dim })
                .bg(row_bg),
        ));
        // Fill the rest of the row so the selected background spans the full
        // palette width instead of stopping at the description.
        let used = 3
            + str_display_width(&format!("{:<14}", m.cmd)) as u16
            + m.harness
                .as_ref()
                .map(|h| str_display_width(&format!("[{h}] ")) as u16)
                .unwrap_or(0)
            + str_display_width(&format!(" {}", m.desc)) as u16;
        let pad = area.width.saturating_sub(used) as usize;
        if pad > 0 {
            spans.push(Span::styled(
                " ".repeat(pad),
                Style::default().bg(row_bg),
            ));
        }
        lines.push(Line::from(spans));
    }
    let counter = if matches.len() > 10 {
        format!("  {}/{}", selected + 1, matches.len())
    } else {
        String::new()
    };
    lines.push(Line::from(vec![
        Span::styled("   ", Style::default().bg(p.surface_alt)),
        Span::styled(
            "↑/↓ move · Enter choose · Tab complete",
            Style::default().fg(p.muted).bg(p.surface_alt),
        ),
        Span::styled(counter, Style::default().fg(p.muted).bg(p.surface_alt)),
    ]));
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(p.surface_alt)),
        area,
    );
}

fn draw_composer(
    frame: &mut Frame,
    area: Rect,
    state: &mut TuiState,
    p: &TuiPalette,
    show_cursor: bool,
    precomputed_visual: Vec<VisualLine>,
) {
    let bar_color = if state.is_busy() {
        p.muted
    } else if state.dry_run {
        p.warning
    } else {
        p.accent
    };

    frame.render_widget(Block::default().style(Style::default().bg(p.surface)), area);

    let inner = Rect {
        x: area.x.saturating_add(1),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2).max(1),
    };
    state.hit_map.composer_inner = Some(inner);

    let wrap_w = (inner.width.saturating_sub(3).max(1)) as usize;
    let visual = if state.input.is_empty() {
        Vec::new()
    } else if wrap_w == state.composer_wrap_width && !precomputed_visual.is_empty() {
        precomputed_visual
    } else {
        layout_input(&state.input, wrap_w)
    };
    state.composer_wrap_width = wrap_w;

    let (text_lines, total_rows, cursor_row, cursor_col) = if state.input.is_empty() {
        state.composer_scroll = 0;
        (
            vec![Line::from(vec![
                Span::styled("▎ ", Style::default().fg(bar_color).bg(p.surface)),
                Span::styled(
                    if state.dry_run {
                        "ask (dry-run preview) or type / for commands..."
                    } else if state.role == "orchestrator" {
                        if state.orchestrator_team.delegation_active() {
                            "orchestrate a task (Ctrl+G to edit team), or type / for commands..."
                        } else {
                            "orchestrate solo, or press Ctrl+G to configure implementer/reviewer team..."
                        }
                    } else {
                        "ask anything, or type / for commands..."
                    },
                    Style::default().fg(p.muted).bg(p.surface),
                ),
            ])],
            1usize,
            0usize,
            0usize,
        )
    } else {
        let total = visual.len().max(1);
        let (cr, cc) = cursor_to_visual(&visual, &state.input, state.cursor);
        let lines: Vec<Line<'static>> = visual
            .into_iter()
            .map(|vl| {
                Line::from(vec![
                    Span::styled("▎ ", Style::default().fg(bar_color).bg(p.surface)),
                    Span::styled(vl.text, Style::default().fg(p.text).bg(p.surface)),
                ])
            })
            .collect();
        (lines, total, cr, cc)
    };

    let visible_h = inner.height as usize;
    let max_scroll = total_rows.saturating_sub(visible_h);
    if state.composer_scroll > max_scroll {
        state.composer_scroll = max_scroll;
    }
    if cursor_row < state.composer_scroll {
        state.composer_scroll = cursor_row;
    } else if cursor_row >= state.composer_scroll + visible_h {
        state.composer_scroll = cursor_row + 1 - visible_h;
    }
    let scroll_y = state.composer_scroll;

    // Show subtle top/bottom scroll indicators in the padding rows when input overflows.
    if area.height >= 3 && scroll_y > 0 {
        let top_row = Rect {
            x: area.x.saturating_add(1),
            y: area.y,
            width: area.width.saturating_sub(2),
            height: 1,
        };
        let label = format!(
            "  ▲ {scroll_y} more {} above (↑ to scroll)",
            if scroll_y == 1 { "line" } else { "lines" }
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                label,
                Style::default().fg(p.muted).bg(p.surface),
            ))),
            top_row,
        );
    }
    let below = total_rows.saturating_sub(scroll_y + visible_h);
    if area.height >= 3 && below > 0 {
        let bot_row = Rect {
            x: area.x.saturating_add(1),
            y: area.y.saturating_add(area.height.saturating_sub(1)),
            width: area.width.saturating_sub(2),
            height: 1,
        };
        let label = format!(
            "  ▼ {below} more {} below (↓ to scroll)",
            if below == 1 { "line" } else { "lines" }
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                label,
                Style::default().fg(p.muted).bg(p.surface),
            ))),
            bot_row,
        );
    }

    frame.render_widget(
        Paragraph::new(text_lines).scroll((scroll_y.min(u16::MAX as usize) as u16, 0)),
        inner,
    );

    if show_cursor {
        let vis_row = cursor_row.saturating_sub(scroll_y) as u16;
        let cx = inner.x.saturating_add(2).saturating_add(cursor_col as u16);
        let cy = inner.y.saturating_add(vis_row.min(inner.height.saturating_sub(1)));
        frame.set_cursor_position((cx.min(inner.x + inner.width.saturating_sub(1)), cy));
    }
}

fn draw_bottom_bar(frame: &mut Frame, area: Rect, state: &TuiState, p: &TuiPalette) {
    let active_needs_account_hint = !state.is_busy()
        && state.auth_modal.is_none()
        && state.resume_picker.is_none()
        && state.model_picker.is_none()
        && login_command_for_harness(&state.harness, state.provider.as_deref()).is_some()
        && state.auth_hub.entry(&state.harness).is_some_and(|e| {
            e.status == AuthStatusKind::SignedOut
                || e.status == AuthStatusKind::QuotaExhausted
                || (state.harness == "agy"
                    && agy_model_bucket_exhausted(&e.quota_buckets, &state.model).is_some())
        });
    let auth_login_open = state
        .auth_modal
        .as_ref()
        .is_some_and(|modal| modal.active_login.is_some());
    let auth_key_open = state
        .auth_modal
        .as_ref()
        .is_some_and(|modal| modal.api_key_prompt.is_some());
    let hints: Cow<'static, str> = if auth_login_open {
        Cow::Borrowed(
            " Type to answer the login prompt · Ctrl+O URL · Ctrl+Y copy URL · Ctrl+K copy code · Ctrl+V paste · Esc cancel",
        )
    } else if auth_key_open {
        Cow::Borrowed(
            " Type API key · Tab/←/→ provider · Ctrl+V paste · Enter save · Esc cancel",
        )
    } else if state.auth_modal.is_some() {
        Cow::Borrowed(
            " ↑/↓ select · l login · x logout · s switch account · Enter use harness · r refresh · Esc close",
        )
    } else if state.team_modal.is_some() {
        Cow::Borrowed(
            " ↑/↓ or 1-3 select slot · Enter pick model · c current · x clear · a activate · Ctrl+C/Esc close",
        )
    } else if state.resume_picker.is_some() {
        Cow::Borrowed(
            " Type to fuzzy-find · ←/→ cursor · Tab filter · ↑/↓ select · Enter resume · Ctrl+C/Esc close",
        )
    } else if state.model_picker.is_some() {
        Cow::Borrowed(
            " Type to fuzzy-find · ←/→ cursor · Tab filter · ↑/↓ select · Enter apply · Ctrl+C/Esc close",
        )
    } else if state.settings_modal.is_some() {
        Cow::Borrowed(" ↑/↓ select · Enter/Space/←/→ change · Ctrl+C/Esc close")
    } else if state.tree_modal.is_some() {
        Cow::Borrowed(
            " Type to filter · ↑/↓ select · Enter rewind/branch · Ctrl+U clear · Ctrl+C/Esc close",
        )
    } else if state.is_busy() {
        Cow::Borrowed(
            " Ctrl+S / Alt+Enter force-send · Esc cancel · Ctrl+O tools · Ctrl+P models · Ctrl+I xray · PgUp/Dn scroll",
        )
    } else if active_needs_account_hint {
        Cow::Owned(format!(
            " /login {} to switch account · /auth accounts · Ctrl+P models · Enter send · Ctrl+C quit",
            state.harness
        ))
    } else if state.dry_run {
        Cow::Borrowed(
            " [DRY-RUN] Enter preview · Ctrl+O tools · Ctrl+P models · Ctrl+I inspector · /auth · Ctrl+C quit",
        )
    } else if state.role == "orchestrator" {
        Cow::Borrowed(
            " Ctrl+G edit team · Enter orchestrate · Tab role · Ctrl+P models · /auth · Ctrl+C quit",
        )
    } else if let Some((name, _)) = state.pending_skill.as_ref() {
        Cow::Owned(format!(
            " skill {name} queued for the next prompt · /skills clear · Enter send · Ctrl+P models"
        ))
    } else if state.resumed_meta.is_some() {
        Cow::Borrowed(
            " Enter send · ↑/↓ history · Ctrl+T full/agent view · Ctrl+O tools · /auth · Ctrl+P models",
        )
    } else {
        Cow::Borrowed(
            " Enter send · Ctrl+J newline · ↑/↓ history · Ctrl+V image · Tab role · Ctrl+P models · Ctrl+C quit",
        )
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            hints,
            Style::default().fg(p.muted).bg(p.bg),
        ))),
        area,
    );
}

fn canonical_dir_key(dir: &std::path::Path) -> String {
    std::fs::canonicalize(dir)
        .unwrap_or_else(|_| dir.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn memory_profiles_root() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.trim().is_empty() {
            return Some(PathBuf::from(xdg).join("morpheus").join("profiles"));
        }
    }
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|h| PathBuf::from(h).join(".local").join("share").join("morpheus").join("profiles"))
}

fn memory_profile_dir(name: &str, fallback_workspace: &std::path::Path) -> PathBuf {
    let clean = crate::sanitize_segment(name, "default");
    memory_profiles_root()
        .map(|root| root.join(&clean))
        .unwrap_or_else(|| fallback_workspace.to_path_buf())
}

/// Resolve the active memory profile and its state directory.
///
/// `MORPHEUS_PROFILE` wins, then the workspace's pinned `/profile` from
/// `prefs.json`, then `default`. Every profile lives under
/// `$XDG_DATA_HOME/morpheus/profiles/<name>` (or
/// `~/.local/share/morpheus/profiles/<name>`), so CLI subcommands and the TUI
/// always read and write the same ledger, receipts, cards, and transcripts.
/// The workspace is only used when no profile root can be resolved at all
/// (for example, both `HOME` and `XDG_DATA_HOME` are unset).
fn resolve_profile_state_dir(
    workspace: &std::path::Path,
    prefs: &TuiPrefs,
) -> (String, PathBuf) {
    let requested = std::env::var("MORPHEUS_PROFILE")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            prefs
                .dir_profiles
                .get(&canonical_dir_key(workspace))
                .cloned()
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or_else(|| "default".to_string());
    let profile = crate::sanitize_segment(&requested, "default");
    let state_dir = memory_profile_dir(&profile, workspace);
    (profile, state_dir)
}

fn resolve_tui_profile_state_dir(
    workspace: &std::path::Path,
    prefs: &TuiPrefs,
) -> (String, PathBuf) {
    resolve_profile_state_dir(workspace, prefs)
}

/// Resolve the active `/profile` state directory for CLI subcommands and
/// delegated `/team` `morpheus run` invocations.
///
/// This is the same resolver the TUI uses: `MORPHEUS_PROFILE` wins, then the
/// directory's pinned profile, then `default`. State always lands in the
/// profile store outside the workspace, matching the TUI exactly.
pub fn resolve_cli_profile_state_dir(workspace: &std::path::Path) -> (String, PathBuf) {
    let prefs = TuiPrefs::load();
    resolve_profile_state_dir(workspace, &prefs)
}

fn list_memory_profiles() -> Vec<String> {
    let mut names = vec!["default".to_string()];
    if let Some(root) = memory_profiles_root() {
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    if let Some(name) = entry.file_name().to_str() {
                        if !name.is_empty() && !names.iter().any(|n| n == name) {
                            names.push(name.to_string());
                        }
                    }
                }
            }
        }
    }
    names.sort();
    if let Some(pos) = names.iter().position(|n| n == "default") {
        names.remove(pos);
        names.insert(0, "default".to_string());
    }
    names
}

fn is_morpheus_command(slash_cmd: &str) -> bool {
    SLASH_COMMANDS.iter().any(|(c, _)| *c == slash_cmd)
}

/// Next highlighted palette row, wrapping at both ends. `None` when there is
/// nothing to select.
fn next_slash_selection(current: usize, len: usize, forward: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let current = current.min(len - 1);
    Some(if forward {
        (current + 1) % len
    } else if current == 0 {
        len - 1
    } else {
        current - 1
    })
}

/// First visible row of a palette window that keeps `selected` in view.
fn slash_window_start(len: usize, selected: usize, visible: usize) -> usize {
    if len == 0 || visible == 0 {
        return 0;
    }
    let visible = visible.min(len);
    selected
        .min(len - 1)
        .saturating_sub(visible - 1)
        .min(len - visible)
}

fn matching_slash_commands(
    input: &str,
    harness: &str,
    harness_commands: &[(String, String)],
) -> Vec<SlashMatch> {
    if !input.starts_with('/') || input.contains(' ') {
        return Vec::new();
    }
    let mut out: Vec<SlashMatch> = SLASH_COMMANDS
        .iter()
        .filter(|(cmd, _)| cmd.starts_with(input))
        .map(|(cmd, desc)| SlashMatch {
            cmd: (*cmd).to_string(),
            desc: (*desc).to_string(),
            harness: None,
        })
        .collect();
    for (name, desc) in harness_commands {
        let cmd = format!("/{name}");
        if is_morpheus_command(&cmd) || !cmd.starts_with(input) {
            continue;
        }
        out.push(SlashMatch {
            cmd,
            desc: desc.clone(),
            harness: Some(harness.to_string()),
        });
    }
    out
}

fn discover_harness_commands(dir: &std::path::Path, harness: &str) -> Vec<(String, String)> {
    let mut cmds: Vec<(String, String)> = Vec::new();
    let mut push_unique = |name: String, desc: String| {
        let clean = name.trim().trim_start_matches('/').to_string();
        if clean.is_empty() || is_morpheus_command(&format!("/{clean}")) {
            return;
        }
        if !cmds.iter().any(|(n, _)| n == &clean) {
            cmds.push((clean, desc));
        }
    };

    match harness {
        "agy" => {
            for (name, desc) in [
                ("goal", "Run until the specified goal is completely finished"),
                ("plan", "Step-by-step planning before execution"),
                ("grill-me", "Align on a plan through interactive Q&A"),
                ("teamwork", "Coordinate a team of autonomous agents"),
                ("learn", "Persist a lesson or behavior for future tasks"),
                ("boost", "Deep thinking and rigorous verification mode"),
                ("schedule", "Run an instruction on a timer or recurring schedule"),
                ("browser", "Web browsing and web app interaction"),
            ] {
                push_unique(name.into(), desc.into());
            }
        }
        "claude" => {
            for (name, desc) in [
                ("mcp", "Manage Claude Code MCP servers"),
                ("agents", "Manage custom Claude Code subagents"),
                ("review", "Request a code review"),
                ("cost", "Show Claude Code token usage and cost"),
                ("doctor", "Check Claude Code installation health"),
                ("permissions", "Inspect or update tool permissions"),
                ("memory", "Edit CLAUDE.md memory files"),
                ("init", "Initialize CLAUDE.md in workspace"),
            ] {
                push_unique(name.into(), desc.into());
            }
        }
        "codex" => {
            for (name, desc) in [
                ("review", "Run Codex code review against repository"),
                ("diff", "Show git diff in Codex"),
                ("approvals", "Inspect Codex approval policy"),
                ("mcp", "Inspect Codex MCP servers"),
            ] {
                push_unique(name.into(), desc.into());
            }
        }
        "opencode" => {
            for (name, desc) in [
                ("agents", "Switch or list OpenCode agents"),
                ("mcp", "Manage OpenCode MCP servers"),
                ("connect", "Connect an OpenCode provider"),
                ("undo", "Undo last OpenCode edit"),
                ("redo", "Redo last OpenCode edit"),
                ("share", "Share current OpenCode session"),
            ] {
                push_unique(name.into(), desc.into());
            }
        }
        "pi" => {
            for (name, desc) in [
                ("mcp", "Manage Pi MCP servers"),
                ("extensions", "List Pi extensions"),
                ("share", "Share Pi session"),
            ] {
                push_unique(name.into(), desc.into());
            }
        }
        _ => {}
    }

    let home = std::env::var("HOME").ok().map(PathBuf::from);
    let mut scan_dirs: Vec<PathBuf> = Vec::new();
    match harness {
        "claude" => {
            scan_dirs.push(dir.join(".claude").join("commands"));
            if let Some(h) = &home {
                scan_dirs.push(h.join(".claude").join("commands"));
            }
        }
        "opencode" => {
            scan_dirs.push(dir.join(".opencode").join("command"));
            if let Some(h) = &home {
                scan_dirs.push(h.join(".config").join("opencode").join("command"));
            }
        }
        "pi" => {
            if let Some(h) = &home {
                scan_dirs.push(h.join(".pi").join("agent").join("prompts"));
            }
        }
        _ => {}
    }
    for sd in scan_dirs {
        let Ok(entries) = std::fs::read_dir(&sd) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                let first_line = std::fs::read_to_string(&path)
                    .ok()
                    .and_then(|s| {
                        s.lines()
                            .find(|l| !l.trim().is_empty() && !l.trim().starts_with("---"))
                            .map(|l| l.trim().trim_start_matches('#').trim().chars().take(60).collect::<String>())
                    })
                    .unwrap_or_else(|| format!("{harness} custom command"));
                push_unique(stem.to_string(), first_line);
            }
        }
    }
    cmds
}

fn discover_installed_skills(dir: &std::path::Path) -> Vec<(String, String, String)> {
    morpheus_runtime::SkillRegistry::discover_for(Some(dir))
        .skills()
        .iter()
        .map(|skill| {
            (
                skill.name.clone(),
                skill.description.clone(),
                skill.source.clone(),
            )
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HarnessFailure {
    Auth,
    Quota,
}

fn format_harness_failure_hint(
    harness: &str,
    provider: Option<&str>,
    kind: HarnessFailure,
) -> String {
    let has_login = login_command_for_harness(harness, provider).is_some();
    match kind {
        HarnessFailure::Auth => {
            if has_login {
                format!(
                    "auth issue on {harness} · run /login {harness} (or /auth) to sign in or switch to another account without leaving Morpheus"
                )
            } else {
                format!(
                    "auth issue on {harness} · run /auth to inspect credentials, or set API key / run /provider"
                )
            }
        }
        HarnessFailure::Quota => {
            if harness == "agy" {
                "quota/rate-limit on agy · run /login agy or /auth (press s) if you have another Google account to switch to, or press Ctrl+P to switch model/harness".to_string()
            } else if has_login {
                format!(
                    "quota/rate-limit on {harness} · run /login {harness} or /auth if you have another account to switch to, press Ctrl+P to switch harness, or enable Auto-failover in /settings"
                )
            } else {
                format!(
                    "quota/rate-limit on {harness} · run /auth or /provider to switch credentials, press Ctrl+P to switch harness, or enable Auto-failover in /settings"
                )
            }
        }
    }
}

fn classify_harness_failure(text: &str, footer_failed: bool) -> Option<HarnessFailure> {
    let lower = text.to_lowercase();
    let is_quota = lower.contains("resource_exhausted")
        || lower.contains("insufficient_quota")
        || lower.contains("quota exceeded")
        || lower.contains("out of quota")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("usage limit")
        || lower.contains("hit your limit")
        || lower.contains("limit reached")
        || lower.contains("exhausted your capacity")
        || lower.contains("too many requests")
        || (footer_failed && (lower.contains("429") || lower.contains("quota") || lower.contains("overloaded")));
    if is_quota {
        return Some(HarnessFailure::Quota);
    }
    let is_auth = lower.contains("unauthenticated")
        || lower.contains("invalid api key")
        || lower.contains("invalid_api_key")
        || lower.contains("not logged in")
        || lower.contains("login required")
        || lower.contains("expired token")
        || lower.contains("authentication failed")
        || (footer_failed && (lower.contains("401") || lower.contains("unauthorized") || lower.contains("please login")));
    if is_auth {
        return Some(HarnessFailure::Auth);
    }
    None
}

fn compact_tool_args(tool: &str, args: &serde_json::Value) -> String {
    let key = match tool {
        "bash" => "command",
        "read" | "write" | "edit" => "path",
        "read_handle" => "handle",
        _ => "",
    };
    let val = if !key.is_empty() {
        args.get(key).and_then(|v| v.as_str()).map(str::to_string)
    } else {
        None
    }
    .unwrap_or_else(|| args.to_string());
    let single = val.replace('\n', " ");
    if single.chars().count() > 64 {
        let mut out: String = single.chars().take(63).collect();
        out.push('…');
        out
    } else {
        single
    }
}

fn format_footer(
    exit_code: Option<i32>,
    elapsed: Duration,
    stats: Option<&RunStats>,
    next_fuel: u64,
    seq: u64,
) -> String {
    let status = match exit_code {
        Some(0) | None => "ok".to_string(),
        Some(code) => format!("exit {code}"),
    };
    let secs = stats
        .and_then(|s| s.duration_ms)
        .map(|ms| ms as f64 / 1000.0)
        .unwrap_or_else(|| elapsed.as_secs_f64());

    let mut parts = vec![status, format!("{secs:.1}s")];
    if let Some(s) = stats {
        if let Some(inp) = s.input_tokens {
            if let Some(cached) = s.cache_read_input_tokens.filter(|_| inp > 0) {
                let pct = (cached.saturating_mul(100)) / inp;
                parts.push(format!("{inp} in ({pct}% cached)"));
            } else {
                parts.push(format!("{inp} in"));
            }
        }
        if let Some(out) = s.output_tokens {
            parts.push(format!("{out} out"));
        }
    }
    parts.push(format!("fuel {next_fuel}"));
    parts.push(format!("seq {seq}"));
    parts.join(" · ")
}

fn role_description(role: &str) -> &'static str {
    match role {
        "orchestrator" => "read-only planner; dispatches implementer/reviewer via the built-in harness (Ctrl+G or /team to edit)",
        "implementer" => "scoped write, edit, and shell/test execution",
        "reviewer" => "adversarial audit & test repro (no repo writes; barricaded JSON verdict)",
        "verifier" => "deterministic non-LLM checks only; sole Mark issuer",
        "free" => "zero-friction full access: every toolset, repo write, and tests",
        _ => "custom role profile",
    }
}

fn native_session_harness(source: &SessionSource) -> Option<&'static str> {
    match source {
        SessionSource::Pi => Some("pi"),
        SessionSource::Claude => Some("claude"),
        SessionSource::Codex => Some("codex"),
        SessionSource::MorpheusTab | SessionSource::Agy | SessionSource::Reasonix => None,
    }
}

/// Rough in-memory size of one entry's owned text, used for transcript bounds.
fn entry_size(entry: &EntryKind) -> usize {
    match entry {
        EntryKind::User { text } => text.len(),
        EntryKind::Assistant {
            harness,
            text,
            tools,
            footer,
        } => {
            harness.len()
                + text.len()
                + footer.len()
                + tools
                    .iter()
                    .map(|tool| tool.tool.len() + tool.summary.len())
                    .sum::<usize>()
        }
        EntryKind::Refusal { reason, detail, hint, .. } => {
            reason.len() + detail.len() + hint.len()
        }
        EntryKind::System { title, body, .. } => title.len() + body.len(),
        EntryKind::ReplayedUser { text, .. } => text.len(),
        EntryKind::ReplayedAssistant {
            harness,
            text,
            tools,
            footer,
        } => {
            harness.len()
                + text.len()
                + footer.len()
                + tools
                    .iter()
                    .map(|tool| tool.tool.len() + tool.summary.len())
                    .sum::<usize>()
        }
        EntryKind::ContextBoundary {
            session_label,
            mode_label,
            target_label,
            wire_summary,
            file_path,
            handoff_verbatim,
            ..
        } => {
            session_label.len()
                + mode_label.len()
                + target_label.len()
                + wire_summary.len()
                + file_path.len()
                + handoff_verbatim.as_ref().map_or(0, String::len)
        }
    }
}

/// Trailing user/assistant turns for a handoff. Replayed turns are included
/// deliberately: a handoff is the one place where display-only history is
/// carried onto the wire, because the receiving agent needs to see what was
/// actually asked.
fn handoff_messages_from_entries(entries: &[EntryKind]) -> Vec<HandoffMessage> {
    let mut messages: Vec<HandoffMessage> = entries
        .iter()
        .filter_map(|entry| match entry {
            EntryKind::User { text } => Some(HandoffMessage::new("user", text)),
            EntryKind::Assistant { harness, text, .. } => {
                Some(HandoffMessage::new(format!("assistant ({harness})"), text))
            }
            EntryKind::ReplayedUser { text, .. } => {
                Some(HandoffMessage::new("user", text))
            }
            EntryKind::ReplayedAssistant { harness, text, .. } => {
                Some(HandoffMessage::new(format!("assistant ({harness})"), text))
            }
            _ => None,
        })
        .filter(|message| !message.text.trim().is_empty())
        .collect();
    let limit = morpheus_runtime::handoff::HANDOFF_RECENT_MESSAGES;
    if messages.len() > limit {
        messages.drain(..messages.len() - limit);
    }
    messages
}

fn build_full_context_dump_from_entries(
    entries: &[EntryKind],
    from_harness: &str,
    to_harness: &str,
) -> Option<(String, usize)> {
    let mut blocks = Vec::new();
    for entry in entries {
        match entry {
            EntryKind::User { text } | EntryKind::ReplayedUser { text, .. } => {
                blocks.push(format!("USER:\n{}", text.trim()));
            }
            EntryKind::Assistant { harness, text, .. }
            | EntryKind::ReplayedAssistant { harness, text, .. } => {
                blocks.push(format!("ASSISTANT ({harness}):\n{}", text.trim()));
            }
            _ => {}
        }
    }
    if blocks.is_empty() {
        return None;
    }
    let turns = blocks.len();
    let dump = format!(
        "[MORPHEUS NAKED CONTEXT DUMP · from {} -> {} · {} turns]\n{}\n---\n",
        from_harness,
        to_harness,
        turns,
        blocks.join("\n\n"),
    );
    Some((dump, turns))
}

fn execution_mode_label(harness: &str) -> &'static str {
    match harness {
        "morpheus" | "builtin" => "wire",
        "reasonix" | "agy" => "acp",
        other => {
            if is_acp_harness(other) {
                "acp"
            } else if adapter_for(other)
                .ok()
                .is_some_and(|s| s.tier == AdapterTier::WireOverlay && s.cli.is_none())
            {
                "wire"
            } else {
                "cli"
            }
        }
    }
}

fn harness_supports_freehand_in_tui(harness: &str) -> bool {
    matches!(harness, "morpheus" | "builtin")
}

fn harness_supports_thinking_in_tui(harness: &str) -> bool {
    matches!(harness, "morpheus" | "builtin" | "pi" | "claude" | "codex" | "opencode" | "agy")
}

#[cfg(test)]
fn extract_cli_session_id(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    extract_cli_session_id_val(&val)
}

fn extract_cli_session_id_val(val: &serde_json::Value) -> Option<String> {
    for key in ["session_id", "sessionID", "thread_id"] {
        if let Some(s) = val.get(key).and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            return Some(s.to_string());
        }
    }
    None
}

#[cfg(test)]
fn extract_cli_live_events(line: &str) -> Vec<WorkerMsg> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return Vec::new();
    };
    extract_cli_live_events_val(&val)
}

fn extract_cli_live_events_val(val: &serde_json::Value) -> Vec<WorkerMsg> {
    let mut out = Vec::new();
    let kind = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match kind {
        "thinking" | "reasoning" => {
            if let Some(t) = val.get("text").or_else(|| val.get("delta")).and_then(|v| v.as_str()) {
                if !t.is_empty() {
                    out.push(WorkerMsg::ThoughtChunk(t.to_string()));
                }
            }
        }
        "tool_use" | "tool_call" | "tool_execution_start" => {
            let tool = val
                .get("toolName")
                .or_else(|| val.get("name"))
                .or_else(|| val.get("tool"))
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            let summary = val
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            out.push(WorkerMsg::ToolStart { tool, summary });
        }
        "tool_execution_end" | "tool_result" => {
            let tool = val
                .get("toolName")
                .or_else(|| val.get("name"))
                .or_else(|| val.get("tool"))
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            let is_error = val
                .get("isError")
                .or_else(|| val.get("is_error"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            out.push(WorkerMsg::ToolEnd { tool, is_error });
        }
        "item.started" => {
            if let Some(item) = val.get("item") {
                let itype = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if itype == "command_execution" {
                    let cmd = item.get("command").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    out.push(WorkerMsg::ToolStart {
                        tool: "bash".into(),
                        summary: cmd,
                    });
                } else if itype == "reasoning" {
                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                        if !t.is_empty() {
                            out.push(WorkerMsg::ThoughtChunk(t.to_string()));
                        }
                    }
                }
            }
        }
        "item.completed" => {
            if let Some(item) = val.get("item") {
                let itype = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if itype == "command_execution" {
                    let exit = item.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(0);
                    out.push(WorkerMsg::ToolEnd {
                        tool: "bash".into(),
                        is_error: exit != 0,
                    });
                }
            }
        }
        "stream_event" => {
            if let Some(ev) = val.get("event") {
                match ev.get("type").and_then(|v| v.as_str()) {
                    Some("content_block_delta") => {
                        if let Some(delta) = ev.get("delta") {
                            if delta.get("type").and_then(|v| v.as_str()) == Some("thinking_delta") {
                                if let Some(t) = delta.get("thinking").and_then(|v| v.as_str()) {
                                    if !t.is_empty() {
                                        out.push(WorkerMsg::ThoughtChunk(t.to_string()));
                                    }
                                }
                            }
                        }
                    }
                    Some("content_block_start") => {
                        if let Some(cb) = ev.get("content_block") {
                            if cb.get("type").and_then(|v| v.as_str()) == Some("tool_use") {
                                let tool = cb
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("tool")
                                    .to_string();
                                out.push(WorkerMsg::ToolStart {
                                    tool,
                                    summary: String::new(),
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        "message_update" => {
            if let Some(ev) = val.get("assistantMessageEvent") {
                if ev.get("type").and_then(|v| v.as_str()) == Some("thinking_delta") {
                    if let Some(t) = ev.get("delta").and_then(|v| v.as_str()) {
                        if !t.is_empty() {
                            out.push(WorkerMsg::ThoughtChunk(t.to_string()));
                        }
                    }
                }
            }
        }
        _ => {}
    }
    if let Some(part) = val.get("part") {
        match part.get("type").and_then(|v| v.as_str()) {
            Some("reasoning") => {
                if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                    if !t.is_empty() {
                        out.push(WorkerMsg::ThoughtChunk(t.to_string()));
                    }
                }
            }
            Some("tool") => {
                let tool = part
                    .get("tool")
                    .or_else(|| part.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool")
                    .to_string();
                let status = part
                    .get("state")
                    .and_then(|s| s.get("status"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if status == "completed" || status == "error" {
                    out.push(WorkerMsg::ToolEnd {
                        tool,
                        is_error: status == "error",
                    });
                } else {
                    let summary = part
                        .get("state")
                        .and_then(|s| s.get("title"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    out.push(WorkerMsg::ToolStart { tool, summary });
                }
            }
            _ => {}
        }
    }
    out
}

fn refusal_code(reason: RefusalReason) -> &'static str {
    match reason {
        RefusalReason::BelowTierCrossover => "below_tier_crossover",
        RefusalReason::ToolsetNotGranted => "toolset_not_granted",
        RefusalReason::PromptSectionNotGranted => "prompt_section_not_granted",
        RefusalReason::UnboundReceipt => "unbound_receipt",
        RefusalReason::StalePolicy => "stale_policy",
        RefusalReason::UnknownHarness => "unknown_harness",
        RefusalReason::BudgetExhausted => "budget_exhausted",
        RefusalReason::UnsupportedAdapterAxis => "unsupported_adapter_axis",
        RefusalReason::MalformedBarricadeArtifact => "malformed_barricade_artifact",
    }
}

fn recent_handles(engine: &MorpheusEngine) -> Vec<String> {
    let mut handles = Vec::new();
    if let Ok(rows) = engine.ledger().rows() {
        for row in rows {
            for r in row.elided {
                if !handles.contains(&r.handle) {
                    handles.push(r.handle);
                }
            }
        }
    }
    if handles.len() > 8 {
        handles.drain(0..handles.len() - 8);
    }
    handles
}

fn last_seq(engine: &MorpheusEngine) -> u64 {
    engine
        .ledger()
        .rows()
        .ok()
        .and_then(|rows| rows.last().map(|r| r.seq))
        .unwrap_or(0)
}

fn suspend_terminal<W: Write>(
    terminal: &mut Terminal<CrosstermBackend<W>>,
    enhanced_keys: bool,
    mouse_capture: bool,
) -> io::Result<()> {
    use std::io::Write;
    if enhanced_keys {
        let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
    }
    disable_raw_mode()?;
    execute!(
        io::stdout(),
        cursor::Show,
        LeaveAlternateScreen,
        DisableBracketedPaste,
        DisableMouseCapture
    )?;
    let _ = io::stdout().flush();
    let pid = std::process::id().to_string();
    let _ = std::process::Command::new("kill")
        .args(["-TSTP", &pid])
        .status();
    enable_raw_mode()?;
    execute!(
        io::stdout(),
        EnterAlternateScreen,
        EnableBracketedPaste,
        cursor::Show
    )?;
    if mouse_capture {
        execute!(io::stdout(), EnableMouseCapture)?;
    } else {
        let _ = execute!(io::stdout(), DisableMouseCapture);
    }
    if enhanced_keys {
        let _ = execute!(
            io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }
    let _ = io::stdout().flush();
    let _ = terminal.autoresize();
    terminal.clear()?;
    // Reset Ratatui's internal cursor-visibility tracker so the next `draw()`
    // unconditionally re-emits `Show` + exact cursor coordinates after `fg`.
    let _ = terminal.hide_cursor();
    Ok(())
}

fn run_foreground_command<W: Write>(
    terminal: &mut Terminal<CrosstermBackend<W>>,
    program: &str,
    args: &[String],
    dir: &PathBuf,
    enhanced_keys: bool,
    mouse_capture: bool,
    banner: Option<&str>,
) -> io::Result<(String, bool)> {
    use std::io::Write;
    if enhanced_keys {
        let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
    }
    disable_raw_mode()?;
    execute!(
        io::stdout(),
        cursor::Show,
        LeaveAlternateScreen,
        DisableBracketedPaste,
        DisableMouseCapture
    )?;
    if let Some(msg) = banner {
        let _ = writeln!(io::stdout(), "\n◆ Morpheus · {msg}\n");
    }
    let _ = io::stdout().flush();
    // Ignore SIGINT in Morpheus while the child owns the terminal so pressing
    // Ctrl+C cancels only the child command and never terminates Morpheus.
    #[cfg(unix)]
    struct SigintIgnoreGuard(libc::sighandler_t);
    #[cfg(unix)]
    impl SigintIgnoreGuard {
        fn install() -> Self {
            // SAFETY: setting SIGINT to SIG_IGN around a synchronous child wait
            // is standard POSIX job control; previous handler is restored on Drop.
            let prev = unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
            Self(prev)
        }
    }
    #[cfg(unix)]
    impl Drop for SigintIgnoreGuard {
        fn drop(&mut self) {
            // SAFETY: restoring the exact handler returned by `signal`.
            unsafe {
                libc::signal(libc::SIGINT, self.0);
            }
        }
    }
    #[cfg(unix)]
    let _sigint_guard = SigintIgnoreGuard::install();
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(dir);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `signal(SIGINT, SIG_DFL)` is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            });
        }
    }
    let result = cmd.status();
    #[cfg(unix)]
    drop(_sigint_guard);
    enable_raw_mode()?;
    execute!(
        io::stdout(),
        EnterAlternateScreen,
        EnableBracketedPaste,
        cursor::Show
    )?;
    if mouse_capture {
        execute!(io::stdout(), EnableMouseCapture)?;
    } else {
        let _ = execute!(io::stdout(), DisableMouseCapture);
    }
    if enhanced_keys {
        let _ = execute!(
            io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }
    let _ = io::stdout().flush();
    let _ = terminal.autoresize();
    terminal.clear()?;
    let _ = terminal.hide_cursor();
    let (msg, ok) = match result {
        Ok(status) if status.success() => (
            format!("`{} {}` completed successfully.", program, args.join(" ")),
            true,
        ),
        Ok(status) => (
            format!(
                "`{} {}` exited with code {}.",
                program,
                args.join(" "),
                status.code().map(|c| c.to_string()).unwrap_or_else(|| "signal".into())
            ),
            false,
        ),
        Err(err) => (format!("failed to launch `{program}`: {err}"), false),
    };
    Ok((msg, ok))
}

fn login_command_for_harness(
    harness: &str,
    provider: Option<&str>,
) -> Option<(String, Vec<String>)> {
    match harness {
        "claude" => Some(("claude".into(), vec!["auth".into(), "login".into()])),
        "codex" => Some(("codex".into(), vec!["login".into()])),
        "pi" => {
            let prov = provider
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("anthropic");
            Some(("pi".into(), vec!["auth".into(), "login".into(), prov.into()]))
        }
        "agy" => Some(("agy".into(), vec!["acp".into(), "--login".into()])),
        "opencode" => Some(("opencode".into(), vec!["auth".into(), "login".into()])),
        "reasonix" => Some(("reasonix".into(), vec!["login".into()])),
        _ => None,
    }
}

fn run_background_logout(harness: &str, provider: Option<&str>, dir: &PathBuf) -> (bool, String) {
    match harness {
        "agy" => match run_acp_logout("agy", &["acp".to_string()], dir) {
            Ok(()) => (true, "signed out of agy (ACP logout)".into()),
            Err(err) => (false, format!("agy logout failed: {err}")),
        },
        "claude" => run_simple_logout("claude", &["auth", "logout"], dir),
        "codex" => run_simple_logout("codex", &["logout"], dir),
        "pi" => {
            let prov = provider
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("anthropic");
            run_simple_logout("pi", &["auth", "logout", prov], dir)
        }
        "reasonix" => run_simple_logout("reasonix", &["logout"], dir),
        other => (false, format!("no background logout command for '{other}'")),
    }
}

fn run_simple_logout(program: &str, args: &[&str], dir: &PathBuf) -> (bool, String) {
    match Command::new(program)
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
    {
        Ok(out) if out.status.success() => (
            true,
            format!("signed out of {program} (`{program} {}`)", args.join(" ")),
        ),
        Ok(out) => {
            let err_txt = String::from_utf8_lossy(&out.stderr);
            let out_txt = String::from_utf8_lossy(&out.stdout);
            let detail = err_txt.trim();
            let detail = if detail.is_empty() { out_txt.trim() } else { detail };
            let snippet = truncate_single_line(detail, 90);
            (
                false,
                if snippet.is_empty() {
                    format!("`{program} {}` exited with {:?}", args.join(" "), out.status.code())
                } else {
                    format!("{program} logout: {snippet}")
                },
            )
        }
        Err(err) => (false, format!("failed to run `{program}`: {err}")),
    }
}

fn parse_agy_usage_json(
    stdout: &str,
    stderr: &str,
    ok: bool,
) -> (AuthStatusKind, String, String, Vec<QuotaBucketInfo>) {
    let combined = format!("{stdout}\n{stderr}");
    let lower = combined.to_ascii_lowercase();
    if lower.contains("please sign in")
        || lower.contains("not signed in")
        || lower.contains("unauthenticated")
    {
        return (
            AuthStatusKind::SignedOut,
            "not signed in".into(),
            "press l to sign in with Google".into(),
            Vec::new(),
        );
    }

    if let Ok(v) = serde_json::from_str::<serde_json::Value>(stdout.trim()) {
        let status_ok = v
            .get("status")
            .and_then(|s| s.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("SUCCESS"));
        let mut buckets = Vec::new();
        if let Some(groups) = v
            .get("command")
            .and_then(|c| c.get("data"))
            .and_then(|d| d.get("groups"))
            .and_then(|g| g.as_array())
        {
            for g in groups {
                let raw_name = g.get("name").and_then(|n| n.as_str()).unwrap_or("models");
                let short_group = if raw_name.to_ascii_lowercase().contains("gemini") {
                    "Gemini".to_string()
                } else if raw_name.to_ascii_lowercase().contains("claude")
                    || raw_name.to_ascii_lowercase().contains("gpt")
                {
                    "Claude/GPT".to_string()
                } else {
                    raw_name.to_string()
                };
                if let Some(b_arr) = g.get("buckets").and_then(|b| b.as_array()) {
                    let chosen = b_arr
                        .iter()
                        .find(|b| b.get("window").and_then(|w| w.as_str()) == Some("weekly"))
                        .or_else(|| b_arr.first());
                    if let Some(b) = chosen {
                        let frac = b
                            .get("remaining_fraction")
                            .and_then(|f| f.as_f64())
                            .unwrap_or(1.0)
                            .clamp(0.0, 1.0);
                        let pct = (frac * 100.0).round() as u8;
                        let reset_hint = b
                            .get("reset_time")
                            .and_then(|r| r.as_str())
                            .filter(|s| !s.is_empty() && !s.starts_with("1970-"))
                            .map(|s| s.chars().take(16).collect::<String>().replace('T', " "));
                        buckets.push(QuotaBucketInfo {
                            group: short_group,
                            remaining_pct: pct,
                            reset_hint,
                        });
                    }
                }
            }
        }
        if status_ok || !buckets.is_empty() {
            let any_zero = buckets.iter().any(|b| b.remaining_pct == 0);
            let summary = if buckets.is_empty() {
                "Google account".to_string()
            } else {
                buckets
                    .iter()
                    .map(|b| format!("{} {}%", b.group, b.remaining_pct))
                    .collect::<Vec<_>>()
                    .join(" · ")
            };
            let reset_detail = buckets
                .iter()
                .find(|b| b.remaining_pct == 0)
                .and_then(|b| b.reset_hint.as_ref())
                .map(|r| format!("resets {r} UTC · /login agy or press s to switch account"))
                .unwrap_or_else(|| "Google account · /login agy or press s to switch".into());
            return (
                if any_zero {
                    AuthStatusKind::QuotaExhausted
                } else {
                    AuthStatusKind::SignedIn
                },
                summary,
                reset_detail,
                buckets,
            );
        }
    }

    if !ok {
        return (
            AuthStatusKind::SignedOut,
            "not signed in".into(),
            truncate_single_line(combined.trim(), 70),
            Vec::new(),
        );
    }
    (
        AuthStatusKind::SignedIn,
        "signed in".into(),
        "Google account".into(),
        Vec::new(),
    )
}

fn agy_model_bucket_exhausted<'a>(
    buckets: &'a [QuotaBucketInfo],
    model: &str,
) -> Option<&'a QuotaBucketInfo> {
    let lower = model.to_ascii_lowercase();
    let target_is_3p = lower.contains("claude")
        || lower.contains("gpt")
        || lower.contains("opus")
        || lower.contains("sonnet");
    buckets.iter().find(|b| {
        if b.remaining_pct > 0 {
            return false;
        }
        let g = b.group.to_ascii_lowercase();
        if target_is_3p {
            g.contains("claude") || g.contains("gpt")
        } else {
            g.contains("gemini")
        }
    })
}

fn parse_claude_auth_status(stdout: &str, ok: bool) -> (AuthStatusKind, String, String) {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(stdout.trim()) {
        let logged_in = v.get("loggedIn").and_then(|b| b.as_bool()).unwrap_or(false);
        if logged_in {
            let email = v
                .get("email")
                .and_then(|s| s.as_str())
                .unwrap_or("Anthropic account");
            let method = v
                .get("authMethod")
                .and_then(|s| s.as_str())
                .unwrap_or("oauth");
            return (
                AuthStatusKind::SignedIn,
                email.to_string(),
                format!("via {method}"),
            );
        }
        return (
            AuthStatusKind::SignedOut,
            "not signed in".into(),
            "press l to sign in".into(),
        );
    }
    if ok {
        (AuthStatusKind::SignedIn, "signed in".into(), String::new())
    } else {
        (
            AuthStatusKind::SignedOut,
            "not signed in".into(),
            "press l to sign in".into(),
        )
    }
}

fn parse_codex_login_status(
    stdout: &str,
    stderr: &str,
    ok: bool,
) -> (AuthStatusKind, String, String) {
    let text = format!("{stdout}\n{stderr}");
    let clean = text.trim();
    let lower = clean.to_ascii_lowercase();
    if ok && lower.contains("logged in") {
        let summary = clean
            .lines()
            .find(|l| l.to_ascii_lowercase().contains("logged in"))
            .unwrap_or("signed in")
            .trim()
            .to_string();
        return (AuthStatusKind::SignedIn, summary, "OpenAI / ChatGPT".into());
    }
    (
        AuthStatusKind::SignedOut,
        "not signed in".into(),
        "press l to sign in".into(),
    )
}

fn parse_pi_auth_providers(raw_json: &str) -> Vec<String> {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(raw_json)
    else {
        return Vec::new();
    };
    let mut keys: Vec<String> = map.keys().cloned().collect();
    keys.sort();
    keys
}

fn parse_opencode_auth_list(stdout: &str, ok: bool) -> (AuthStatusKind, String, String) {
    if !ok {
        return (
            AuthStatusKind::SignedOut,
            "not signed in".into(),
            "press l to connect an integration".into(),
        );
    }
    let mut names = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('─')
            || trimmed.starts_with('┌')
            || trimmed.starts_with('└')
        {
            continue;
        }
        if let Some(first) = trimmed.split("  ").next() {
            let label = first.trim();
            if !label.is_empty() && !label.eq_ignore_ascii_case("provider") {
                names.push(label.to_string());
            }
        }
    }
    if names.is_empty() {
        (
            AuthStatusKind::SignedOut,
            "no saved accounts".into(),
            "press l to connect".into(),
        )
    } else {
        let count = names.len();
        (
            AuthStatusKind::SignedIn,
            format!("{count} connected"),
            names.join(", "),
        )
    }
}

fn parse_reasonix_whoami(stdout: &str, stderr: &str, ok: bool) -> (AuthStatusKind, String, String) {
    let combined = format!("{stdout}\n{stderr}");
    let lower = combined.to_ascii_lowercase();
    if lower.contains("not signed in") || !ok {
        return (
            AuthStatusKind::ApiKeyReady,
            "local / API key".into(),
            "reasonix.io forum sign-in optional".into(),
        );
    }
    let first = combined.lines().next().unwrap_or("signed in").trim();
    (
        AuthStatusKind::SignedIn,
        truncate_single_line(first, 36),
        "reasonix.io".into(),
    )
}

fn probe_harness_auth(
    harness: &str,
    active_provider: Option<&str>,
    dir: &PathBuf,
) -> HarnessAuthEntry {
    let mut entry = HarnessAuthEntry::placeholder(harness);
    if !entry.installed {
        return entry;
    }

    match harness {
        "agy" => {
            let out = Command::new("agy")
                .args(["usage", "--json"])
                .current_dir(dir)
                .stdin(Stdio::null())
                .output();
            match out {
                Ok(o) => {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    let stderr = String::from_utf8_lossy(&o.stderr);
                    let (status, account, detail, buckets) =
                        parse_agy_usage_json(&stdout, &stderr, o.status.success());
                    entry.status = status;
                    entry.account = account;
                    entry.detail = detail;
                    entry.quota_buckets = buckets;
                }
                Err(e) => {
                    entry.status = AuthStatusKind::SignedOut;
                    entry.account = "unavailable".into();
                    entry.detail = e.to_string();
                }
            }
        }
        "claude" => {
            let out = Command::new("claude")
                .args(["auth", "status"])
                .current_dir(dir)
                .stdin(Stdio::null())
                .output();
            match out {
                Ok(o) => {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    let (status, account, detail) =
                        parse_claude_auth_status(&stdout, o.status.success());
                    entry.status = status;
                    entry.account = account;
                    entry.detail = detail;
                }
                Err(e) => {
                    entry.status = AuthStatusKind::SignedOut;
                    entry.account = "error".into();
                    entry.detail = e.to_string();
                }
            }
        }
        "codex" => {
            let out = Command::new("codex")
                .args(["login", "status"])
                .current_dir(dir)
                .stdin(Stdio::null())
                .output();
            match out {
                Ok(o) => {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    let stderr = String::from_utf8_lossy(&o.stderr);
                    let (status, account, detail) =
                        parse_codex_login_status(&stdout, &stderr, o.status.success());
                    entry.status = status;
                    entry.account = account;
                    entry.detail = detail;
                }
                Err(e) => {
                    entry.status = AuthStatusKind::SignedOut;
                    entry.account = "error".into();
                    entry.detail = e.to_string();
                }
            }
        }
        "pi" => {
            let auth_path = std::env::var("PI_CODING_AGENT_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var("HOME")
                        .ok()
                        .map(|h| PathBuf::from(h).join(".pi").join("agent"))
                })
                .map(|d| d.join("auth.json"));
            let providers = auth_path
                .and_then(|p| std::fs::read_to_string(p).ok())
                .map(|raw| parse_pi_auth_providers(&raw))
                .unwrap_or_default();
            entry.pi_providers = providers.clone();
            if providers.is_empty() {
                entry.status = AuthStatusKind::SignedOut;
                entry.account = "no providers".into();
                entry.detail = "press p to pick provider · l to login".into();
            } else {
                entry.status = AuthStatusKind::SignedIn;
                entry.account = format!("{} provider(s)", providers.len());
                entry.detail = providers.join(", ");
            }
        }
        "opencode" => {
            let out = Command::new("opencode")
                .args(["auth", "list"])
                .current_dir(dir)
                .stdin(Stdio::null())
                .output();
            match out {
                Ok(o) => {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    let (status, account, detail) =
                        parse_opencode_auth_list(&stdout, o.status.success());
                    entry.status = status;
                    entry.account = account;
                    entry.detail = detail;
                }
                Err(e) => {
                    entry.status = AuthStatusKind::SignedOut;
                    entry.account = "error".into();
                    entry.detail = e.to_string();
                }
            }
        }
        "reasonix" => {
            let out = Command::new("reasonix")
                .args(["whoami"])
                .current_dir(dir)
                .stdin(Stdio::null())
                .output();
            match out {
                Ok(o) => {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    let stderr = String::from_utf8_lossy(&o.stderr);
                    let (status, account, detail) =
                        parse_reasonix_whoami(&stdout, &stderr, o.status.success());
                    entry.status = status;
                    entry.account = account;
                    entry.detail = detail;
                }
                Err(e) => {
                    entry.status = AuthStatusKind::ApiKeyReady;
                    entry.account = "local".into();
                    entry.detail = e.to_string();
                }
            }
        }
        "morpheus" => {
            let prov_name = active_provider.unwrap_or("anthropic");
            if let Ok(preset) = ProviderConfig::resolve(prov_name, None) {
                let key_set = preset.key_optional
                    || std::env::var(&preset.api_key_env)
                        .ok()
                        .is_some_and(|v| !v.trim().is_empty());
                if key_set {
                    entry.status = AuthStatusKind::ApiKeyReady;
                    entry.account = format!("{prov_name} ready");
                    entry.detail = if preset.key_optional {
                        "local endpoint (no key needed)".into()
                    } else {
                        format!("{} is set", preset.api_key_env)
                    };
                } else {
                    entry.status = AuthStatusKind::ApiKeyMissing;
                    entry.account = format!("{prov_name} missing key");
                    entry.detail = format!("export {} or run /provider", preset.api_key_env);
                }
            } else {
                entry.status = AuthStatusKind::ApiKeyReady;
                entry.account = prov_name.to_string();
                entry.detail = "built-in runtime".into();
            }
        }
        _ => {}
    }

    entry
}

/// Conservative raw-byte cap for OSC 52 clipboard writes (many terminals drop >100 KiB).
const MAX_OSC52_RAW_BYTES: usize = 100 * 1024;

fn osc52_sequence(text: &str, in_tmux: bool) -> Result<String, String> {
    if text.len() > MAX_OSC52_RAW_BYTES {
        return Err(format!(
            "selection too large for OSC 52 clipboard ({} bytes > {} byte limit); use /export",
            text.len(),
            MAX_OSC52_RAW_BYTES
        ));
    }
    let encoded = encode_base64(text.as_bytes());
    if in_tmux {
        Ok(format!("\x1bPtmux;\x1b\x1b]52;c;{encoded}\x07\x1b\\"))
    } else {
        Ok(format!("\x1b]52;c;{encoded}\x07"))
    }
}

fn is_remote_ssh_without_display() -> bool {
    let in_ssh = ["SSH_TTY", "SSH_CONNECTION", "SSH_CLIENT"]
        .iter()
        .any(|var| std::env::var_os(var).is_some_and(|v| !v.is_empty()));
    if !in_ssh {
        return false;
    }
    let has_display = ["WAYLAND_DISPLAY", "DISPLAY"]
        .iter()
        .any(|var| std::env::var_os(var).is_some_and(|v| !v.is_empty()));
    !has_display
}

fn write_osc52_clipboard(text: &str) -> Result<&'static str, String> {
    if !io::stdout().is_terminal() {
        return Err("stdout is not a terminal for OSC 52 clipboard".into());
    }
    let in_tmux = std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
    let seq = osc52_sequence(text, in_tmux)?;
    let mut stdout = io::stdout();
    stdout
        .write_all(seq.as_bytes())
        .and_then(|_| stdout.flush())
        .map_err(|err| format!("OSC 52 clipboard write failed: {err}"))?;
    Ok(if in_tmux { "osc52 (tmux)" } else { "osc52" })
}

fn clipboard_commands(wayland: bool, macos: bool) -> [(&'static str, &'static [&'static str], &'static str); 4] {
    if macos {
        [
            ("pbcopy", &[][..], "pbcopy"),
            ("wl-copy", &[][..], "wl-copy"),
            ("xclip", &["-selection", "clipboard"][..], "xclip"),
            ("xsel", &["--clipboard", "--input"][..], "xsel"),
        ]
    } else if wayland {
        [
            ("wl-copy", &[][..], "wl-copy"),
            ("xclip", &["-selection", "clipboard"][..], "xclip"),
            ("xsel", &["--clipboard", "--input"][..], "xsel"),
            ("pbcopy", &[][..], "pbcopy"),
        ]
    } else {
        [
            ("xclip", &["-selection", "clipboard"][..], "xclip"),
            ("xsel", &["--clipboard", "--input"][..], "xsel"),
            ("wl-copy", &[][..], "wl-copy"),
            ("pbcopy", &[][..], "pbcopy"),
        ]
    }
}

fn copy_to_clipboard(text: &str) -> Result<&'static str, String> {
    if is_remote_ssh_without_display() {
        if let Ok(label) = write_osc52_clipboard(text) {
            return Ok(label);
        }
    }
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    for (cmd, args, label) in clipboard_commands(wayland, cfg!(target_os = "macos")) {
        if let Ok(mut child) = Command::new(cmd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().is_ok_and(|s| s.success()) {
                return Ok(label);
            }
        }
    }
    write_osc52_clipboard(text).map_err(|osc_err| {
        format!("no clipboard tool found (install pbcopy, wl-copy, xclip, or xsel; {osc_err})")
    })
}

const CLIPBOARD_IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];

fn pick_supported_image_mime(types_output: &str) -> Option<&'static str> {
    let offered: Vec<&str> = types_output.lines().map(str::trim).collect();
    CLIPBOARD_IMAGE_MIMES
        .iter()
        .copied()
        .find(|mime| offered.iter().any(|o| o.eq_ignore_ascii_case(mime)))
}

fn try_wl_paste_image() -> Result<Option<(String, Vec<u8>)>, bool> {
    let Ok(list) = Command::new("wl-paste")
        .arg("--list-types")
        .stdin(Stdio::null())
        .output()
    else {
        return Err(false);
    };
    if !list.status.success() {
        return Ok(None);
    }
    let offered = String::from_utf8_lossy(&list.stdout);
    let Some(mime) = pick_supported_image_mime(&offered) else {
        return Ok(None);
    };
    let Ok(data) = Command::new("wl-paste")
        .args(["--type", mime])
        .stdin(Stdio::null())
        .output()
    else {
        return Ok(None);
    };
    if !data.status.success() || data.stdout.is_empty() {
        return Ok(None);
    }
    let actual_mime = detect_image_media_type(&data.stdout).unwrap_or(mime);
    Ok(Some((actual_mime.to_string(), data.stdout)))
}

fn try_xclip_image() -> Result<Option<(String, Vec<u8>)>, bool> {
    let Ok(list) = Command::new("xclip")
        .args(["-selection", "clipboard", "-t", "TARGETS", "-o"])
        .stdin(Stdio::null())
        .output()
    else {
        return Err(false);
    };
    if !list.status.success() {
        return Ok(None);
    }
    let offered = String::from_utf8_lossy(&list.stdout);
    let Some(mime) = pick_supported_image_mime(&offered) else {
        return Ok(None);
    };
    let Ok(data) = Command::new("xclip")
        .args(["-selection", "clipboard", "-t", mime, "-o"])
        .stdin(Stdio::null())
        .output()
    else {
        return Ok(None);
    };
    if !data.status.success() || data.stdout.is_empty() {
        return Ok(None);
    }
    let actual_mime = detect_image_media_type(&data.stdout).unwrap_or(mime);
    Ok(Some((actual_mime.to_string(), data.stdout)))
}

fn try_pngpaste_image() -> Result<Option<(String, Vec<u8>)>, bool> {
    let Ok(data) = Command::new("pngpaste")
        .arg("-")
        .stdin(Stdio::null())
        .output()
    else {
        return Err(false);
    };
    if !data.status.success() || data.stdout.is_empty() {
        return Ok(None);
    }
    let Some(mime) = detect_image_media_type(&data.stdout) else {
        return Ok(None);
    };
    Ok(Some((mime.to_string(), data.stdout)))
}

type ClipboardImageAttempt = fn() -> Result<Option<(String, Vec<u8>)>, bool>;

fn read_clipboard_image() -> Result<Option<(String, Vec<u8>)>, String> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let mut any_tool_found = false;

    let attempts: [ClipboardImageAttempt; 3] = if wayland {
        [try_wl_paste_image, try_xclip_image, try_pngpaste_image]
    } else {
        [try_xclip_image, try_wl_paste_image, try_pngpaste_image]
    };

    for attempt in attempts {
        match attempt() {
            Ok(Some((mime, bytes))) => {
                if bytes.len() > MAX_IMAGE_ATTACHMENT_BYTES {
                    return Err(format!(
                        "clipboard image is too large ({} > {} max)",
                        format_image_bytes(bytes.len()),
                        format_image_bytes(MAX_IMAGE_ATTACHMENT_BYTES),
                    ));
                }
                return Ok(Some((mime, bytes)));
            }
            Ok(None) => {
                any_tool_found = true;
            }
            Err(_) => {}
        }
    }

    if any_tool_found {
        Ok(None)
    } else {
        Err("no clipboard image tool found (install wl-clipboard, xclip, or pngpaste)".into())
    }
}

fn read_clipboard_text() -> Option<String> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let commands: &[(&str, &[&str])] = if wayland {
        &[
            ("wl-paste", &["--no-newline", "--type", "text/plain"]),
            ("wl-paste", &["--no-newline"]),
            ("xclip", &["-selection", "clipboard", "-o"]),
            ("xsel", &["--clipboard", "--output"]),
            ("pbpaste", &[]),
        ]
    } else {
        &[
            ("xclip", &["-selection", "clipboard", "-o"]),
            ("xsel", &["--clipboard", "--output"]),
            ("wl-paste", &["--no-newline"]),
            ("pbpaste", &[]),
        ]
    };
    for (cmd, args) in commands {
        if let Ok(out) = Command::new(cmd)
            .args(*args)
            .stdin(Stdio::null())
            .output()
        {
            if out.status.success() {
                if let Ok(text) = String::from_utf8(out.stdout) {
                    if !text.is_empty() {
                        return Some(text);
                    }
                }
            }
        }
    }
    None
}

fn persist_clipboard_image(
    state_dir: &std::path::Path,
    media_type: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    let dir = state_dir.join("attachments");
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("cannot create attachments dir {}: {e}", dir.display()))?;
    let hash = morpheus_runtime::sha256_hex(bytes);
    let short = &hash[..hash.len().min(16)];
    let ext = image_extension_for_mime(media_type);
    let path = dir.join(format!("clip-{short}.{ext}"));
    if !path.exists() {
        std::fs::write(&path, bytes)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    Ok(std::fs::canonicalize(&path).unwrap_or(path))
}

fn format_image_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn percent_decode_uri_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn unescape_shell_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('\'') && trimmed.ends_with('\''))
            || (trimmed.starts_with('"') && trimmed.ends_with('"')))
    {
        return trimmed[1..trimmed.len() - 1].to_string();
    }
    if let Some(rest) = trimmed.strip_prefix("file://") {
        let path_part = rest.strip_prefix("localhost").unwrap_or(rest);
        return percent_decode_uri_path(path_part);
    }
    // Unescape backslash-escaped spaces/chars from terminal drag-and-drop.
    let mut out = String::with_capacity(trimmed.len());
    let mut chars = trimmed.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn resolve_user_path(raw: &str, cwd: &std::path::Path) -> Option<PathBuf> {
    let cleaned = unescape_shell_path(raw);
    if cleaned.is_empty() {
        return None;
    }
    let expanded = if let Some(rest) = cleaned.strip_prefix("~/") {
        std::env::var("HOME")
            .ok()
            .map(|h| PathBuf::from(h).join(rest))
            .unwrap_or_else(|| PathBuf::from(&cleaned))
    } else {
        let p = PathBuf::from(&cleaned);
        if p.is_absolute() { p } else { cwd.join(p) }
    };
    if expanded.is_file() {
        Some(expanded)
    } else {
        None
    }
}

fn has_image_extension(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif"
            )
        })
        .unwrap_or(false)
}

fn split_dragged_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for ch in raw.chars() {
        if escaped {
            current.push('\\');
            current.push(ch);
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            current.push(ch);
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '\'' | '"' => {
                quote = Some(ch);
                current.push(ch);
            }
            c if c.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn extract_pasted_image_paths(raw: &str, cwd: &std::path::Path) -> Option<Vec<PathBuf>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // First try treating the whole trimmed string as one path (handles unescaped spaces).
    if !trimmed.contains('\n') {
        if let Some(path) = resolve_user_path(trimmed, cwd) {
            if has_image_extension(&path) {
                return Some(vec![path]);
            }
        }
    }
    // Next try newline-separated paths (e.g. file manager copy / text/uri-list).
    let lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if lines.len() > 1 {
        let mut paths = Vec::with_capacity(lines.len());
        let mut all_images = true;
        for line in &lines {
            if let Some(path) = resolve_user_path(line, cwd) {
                if has_image_extension(&path) {
                    paths.push(path);
                    continue;
                }
            }
            all_images = false;
            break;
        }
        if all_images && !paths.is_empty() {
            return Some(paths);
        }
    }
    // Finally try shell-tokenized multi-file drag-and-drop on a single line.
    let tokens = split_dragged_tokens(trimmed);
    if tokens.is_empty() {
        return None;
    }
    let mut paths = Vec::with_capacity(tokens.len());
    for token in &tokens {
        let path = resolve_user_path(token, cwd)?;
        if !has_image_extension(&path) {
            return None;
        }
        paths.push(path);
    }
    Some(paths)
}

fn append_image_file_refs(prompt: &str, images: &[AttachedImage]) -> String {
    if images.is_empty() {
        return prompt.to_string();
    }
    let refs: Vec<String> = images
        .iter()
        .map(|img| format!("[Attached image: {}]", img.path.display()))
        .collect();
    if prompt.trim().is_empty() {
        refs.join("\n")
    } else {
        format!("{}\n\n{}", prompt.trim_end(), refs.join("\n"))
    }
}

fn export_transcript_markdown(
    tab: &str,
    harness: &str,
    model: &str,
    entries: &[EntryKind],
) -> String {
    let mut out = format!("# Morpheus Session: {tab}\n\n- Harness: `{harness}`\n- Model: `{model}`\n\n---\n\n");
    for entry in entries {
        match entry {
            EntryKind::User { text } => {
                out.push_str("## User\n\n");
                out.push_str(text.trim());
                out.push_str("\n\n");
            }
            EntryKind::Assistant { harness, text, footer, .. } => {
                out.push_str(&format!("## Assistant (`{harness}`)\n\n"));
                out.push_str(text.trim());
                out.push_str(&format!("\n\n_{footer}_\n\n"));
            }
            EntryKind::Refusal { reason, detail, .. } => {
                out.push_str(&format!("> **Refused (`{reason}`):** {detail}\n\n"));
            }
            EntryKind::System { .. }
            | EntryKind::ReplayedUser { .. }
            | EntryKind::ReplayedAssistant { .. }
            | EntryKind::ContextBoundary { .. } => {}
        }
    }
    out
}

fn build_compacted_context(
    entries: &[EntryKind],
    harness: &str,
    focus: &str,
) -> Option<(String, usize, usize)> {
    let mut turns = 0usize;
    let mut before_chars = 0usize;
    let mut bullets = Vec::new();
    for entry in entries {
        match entry {
            EntryKind::User { text } | EntryKind::ReplayedUser { text, .. } => {
                turns += 1;
                before_chars += text.len();
                let one_line: String = text
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(240)
                    .collect();
                bullets.push(format!("- USER: {one_line}"));
            }
            EntryKind::Assistant { text, .. }
            | EntryKind::ReplayedAssistant { text, .. } => {
                turns += 1;
                before_chars += text.len();
                let one_line: String = text
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(240)
                    .collect();
                bullets.push(format!("- ASSISTANT: {one_line}"));
            }
            _ => {}
        }
    }
    if turns == 0 {
        return None;
    }
    let focus_line = if focus.trim().is_empty() {
        String::new()
    } else {
        format!("Focus: {}\n", focus.trim())
    };
    let compacted = format!(
        "[MORPHEUS COMPACTED CONTEXT · {harness} · {turns} turns]\n{focus_line}{}\n---\n",
        bullets.join("\n")
    );
    Some((compacted, turns, before_chars))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeRowKind {
    User,
    Assistant,
    Refusal,
}

#[derive(Debug, Clone)]
enum TreeRow {
    /// A conversation-bearing entry: user, assistant, or a refusal.
    Turn {
        /// Index into `state.entries`; branching truncates after this entry.
        entry_idx: usize,
        kind: TreeRowKind,
        role: String,
        preview: String,
        replayed: bool,
    },
    /// One tool call inside an assistant turn. Selectable, and branching from
    /// it keeps the whole parent turn, so `entry_idx` points at the assistant.
    Tool {
        entry_idx: usize,
        tool: String,
        summary: String,
        is_error: bool,
        replayed: bool,
        last: bool,
    },
    Branch {
        branch_idx: usize,
        tab: String,
        turns: usize,
        preview: String,
    },
}

impl TreeRow {
    /// Text the modal's fuzzy filter matches against: what the row visibly
    /// says, so matches are explainable, plus the role/harness so `claude` or
    /// `bash` can be a jump point. Every user turn is labelled `you`, so that
    /// one role is skipped — searching it would match the entire history.
    fn search_text(&self) -> String {
        match self {
            TreeRow::Turn { role, preview, .. } => {
                if role == "you" {
                    preview.clone()
                } else {
                    format!("{role} {preview}")
                }
            }
            TreeRow::Tool { tool, summary, .. } => format!("{tool} {summary}"),
            TreeRow::Branch { tab, preview, .. } => format!("branch {tab} {preview}"),
        }
    }
}

/// Indexes into `rows` that survive the modal's fuzzy filter, best match
/// first. An empty query returns every row in tree order, so `/tree` still
/// reads oldest → newest and opens at the bottom.
fn filter_tree_rows(rows: &[TreeRow], query: &str) -> Vec<usize> {
    if query.trim().is_empty() {
        return (0..rows.len()).collect();
    }
    let mut scored: Vec<(i32, usize)> = rows
        .iter()
        .enumerate()
        .filter_map(|(idx, row)| fuzzy_score(query, &row.search_text()).map(|score| (score, idx)))
        .collect();
    // Best score first; ties keep tree order so equal matches stay chronological.
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, idx)| idx).collect()
}

fn tree_preview(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(max_chars.min(text.len()));
    let mut count = 0usize;
    let mut in_space = true;
    for ch in text.chars() {
        if ch.is_whitespace() {
            in_space = true;
            continue;
        }
        if in_space && count > 0 {
            if count >= max_chars {
                break;
            }
            out.push(' ');
            count += 1;
        }
        in_space = false;
        if count >= max_chars {
            break;
        }
        out.push(ch);
        count += 1;
    }
    out
}

/// Characters of a turn kept for the tree's one-line preview. The modal clips
/// it to the visible width, but the fuzzy filter searches all of it, so a
/// phrase remembered from deep inside a long message is still a jump point.
const TREE_TURN_PREVIEW_CHARS: usize = 640;

/// Build the rows shown by `/tree`.
///
/// Every conversation-bearing entry is included, not just live ones: resumed
/// history arrives as [`EntryKind::ReplayedUser`] / [`EntryKind::ReplayedAssistant`]
/// and used to be invisible here, which is why a long resumed session could
/// show only the handful of turns typed since `/resume`. Tool calls are rows of
/// their own, matching Pi's session tree, instead of hiding inside assistant
/// metadata.
fn build_tree_rows(state: &TuiState) -> Vec<TreeRow> {
    build_tree_rows_from(&state.entries, &state.branches)
}

fn build_tree_rows_from(entries: &[EntryKind], branches: &[SavedBranch]) -> Vec<TreeRow> {
    let mut rows = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        match entry {
            EntryKind::User { text } => rows.push(TreeRow::Turn {
                entry_idx: idx,
                kind: TreeRowKind::User,
                role: "you".into(),
                preview: tree_preview(text, TREE_TURN_PREVIEW_CHARS),
                replayed: false,
            }),
            EntryKind::ReplayedUser { text, .. } => rows.push(TreeRow::Turn {
                entry_idx: idx,
                kind: TreeRowKind::User,
                role: "you".into(),
                preview: tree_preview(text, TREE_TURN_PREVIEW_CHARS),
                replayed: true,
            }),
            EntryKind::Assistant {
                harness,
                text,
                tools,
                ..
            } => {
                rows.push(TreeRow::Turn {
                    entry_idx: idx,
                    kind: TreeRowKind::Assistant,
                    role: harness.clone(),
                    preview: tree_preview(text, TREE_TURN_PREVIEW_CHARS),
                    replayed: false,
                });
                push_tool_rows(&mut rows, idx, tools, false);
            }
            EntryKind::ReplayedAssistant {
                harness,
                text,
                tools,
                ..
            } => {
                rows.push(TreeRow::Turn {
                    entry_idx: idx,
                    kind: TreeRowKind::Assistant,
                    role: harness.clone(),
                    preview: tree_preview(text, TREE_TURN_PREVIEW_CHARS),
                    replayed: true,
                });
                push_tool_rows(&mut rows, idx, tools, true);
            }
            EntryKind::Refusal { reason, detail, .. } => {
                let preview = if detail.trim().is_empty() {
                    tree_preview(reason, 96)
                } else {
                    tree_preview(&format!("{reason} · {detail}"), 96)
                };
                rows.push(TreeRow::Turn {
                    entry_idx: idx,
                    kind: TreeRowKind::Refusal,
                    role: "refusal".into(),
                    preview,
                    replayed: false,
                });
            }
            // System notices, context boundaries, and the welcome page are not
            // conversation turns, so they stay out of the tree.
            _ => {}
        }
    }
    for (b_idx, branch) in branches.iter().enumerate() {
        let turns = branch
            .entries
            .iter()
            .filter(|entry| {
                matches!(
                    entry,
                    EntryKind::User { .. }
                        | EntryKind::Assistant { .. }
                        | EntryKind::ReplayedUser { .. }
                        | EntryKind::ReplayedAssistant { .. }
                )
            })
            .count();
        let preview = branch
            .entries
            .iter()
            .find_map(|entry| match entry {
                EntryKind::User { text }
                | EntryKind::ReplayedUser { text, .. } => Some(tree_preview(text, 72)),
                _ => None,
            })
            .filter(|preview| !preview.is_empty())
            .unwrap_or_else(|| "(no user turns)".into());
        rows.push(TreeRow::Branch {
            branch_idx: b_idx,
            tab: branch.tab.clone(),
            turns,
            preview,
        });
    }
    rows
}

fn push_tool_rows(rows: &mut Vec<TreeRow>, entry_idx: usize, tools: &[ToolPill], replayed: bool) {
    let count = tools.len();
    for (tool_idx, pill) in tools.iter().enumerate() {
        rows.push(TreeRow::Tool {
            entry_idx,
            tool: pill.tool.clone(),
            summary: tree_preview(&pill.summary, 88),
            is_error: pill.is_error,
            replayed,
            last: tool_idx + 1 == count,
        });
    }
}

fn handle_tree_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && key.code == KeyCode::Char('c') {
        state.tree_modal = None;
        return;
    }
    if ctrl && key.code == KeyCode::Char('u') {
        if let Some(m) = state.tree_modal.as_mut() {
            let rows = m.rows.clone();
            m.clear_query(&rows);
        }
        return;
    }
    let visible_len = match state.tree_modal.as_ref() {
        Some(m) => m.cached_visible().len(),
        None => return,
    };
    match key.code {
        KeyCode::Esc => {
            state.tree_modal = None;
        }
        KeyCode::Up => {
            if let Some(m) = state.tree_modal.as_mut() {
                m.selected = m.selected.saturating_sub(1);
            }
        }
        KeyCode::Down => {
            if let Some(m) = state.tree_modal.as_mut() {
                if visible_len > 0 && m.selected + 1 < visible_len {
                    m.selected += 1;
                }
            }
        }
        KeyCode::PageUp => {
            if let Some(m) = state.tree_modal.as_mut() {
                m.selected = m.selected.saturating_sub(TREE_PAGE_STEP);
            }
        }
        KeyCode::PageDown => {
            if let Some(m) = state.tree_modal.as_mut() {
                m.selected = (m.selected + TREE_PAGE_STEP).min(visible_len.saturating_sub(1));
            }
        }
        KeyCode::Home => {
            if let Some(m) = state.tree_modal.as_mut() {
                m.selected = 0;
            }
        }
        KeyCode::End => {
            if let Some(m) = state.tree_modal.as_mut() {
                m.selected = visible_len.saturating_sub(1);
            }
        }
        KeyCode::Backspace => {
            if let Some(m) = state.tree_modal.as_mut() {
                let rows = m.rows.clone();
                m.backspace(&rows);
            }
        }
        // Any other printable key narrows the tree to matching jump points.
        KeyCode::Char(c) if !ctrl => {
            if let Some(m) = state.tree_modal.as_mut() {
                let rows = m.rows.clone();
                m.push_char(&rows, c);
            }
        }
        KeyCode::Enter => {
            let Some(modal) = state.tree_modal.take() else {
                return;
            };
            let Some(&row_idx) = modal.cached_visible().get(modal.selected) else {
                return;
            };
            let Some(row) = modal.cached_rows().get(row_idx) else {
                return;
            };
            match row {
                // A tool row branches from the assistant turn that owns it,
                // keeping the whole turn rather than cutting mid-tool.
                TreeRow::Turn { entry_idx, .. } | TreeRow::Tool { entry_idx, .. } => {
                    branch_tree_at(state, *entry_idx);
                }
                TreeRow::Branch { branch_idx, .. } => {
                    switch_tree_branch(state, *branch_idx);
                }
            }
        }
        _ => {}
    }
}

/// Truncate after `entry_idx`, save the abandoned tail as an in-memory branch,
/// and reseed the live session from the retained context.
fn branch_tree_at(state: &mut TuiState, entry_idx: usize) {
    state.branches.push(SavedBranch {
        tab: state.tab.clone(),
        entries: state.entries.clone(),
        archived_turns: state.archived_turns,
    });
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    state.tab = format!("{}-b{:x}", state.tab, secs & 0xfff);
    state.entries.truncate(entry_idx + 1);
    state.pending_handoff = None;
    state.rebuild_rendered_entries();
    if let Some((dump, _)) = state.build_full_context_dump(&state.harness, &state.harness) {
        state.resumed_context = Some(dump);
    }
    state.reset_cli_session();
    state.reset_warm_acp();
    state.refresh_meta();
    state.prewarm_acp();
    state.role_toast = Some(format!(
        "branched to {} at turn #{}",
        state.tab,
        entry_idx + 1
    ));
}

/// Swap the live entries with a saved branch snapshot.
fn switch_tree_branch(state: &mut TuiState, branch_idx: usize) {
    if branch_idx >= state.branches.len() {
        return;
    }
    let target = state.branches.remove(branch_idx);
    state.branches.push(SavedBranch {
        tab: state.tab.clone(),
        entries: state.entries.clone(),
        archived_turns: state.archived_turns,
    });
    state.tab = target.tab;
    state.entries = target.entries;
    state.archived_turns = target.archived_turns;
    state.pending_handoff = None;
    state.rebuild_rendered_entries();
    if let Some((dump, _)) = state.build_full_context_dump(&state.harness, &state.harness) {
        state.resumed_context = Some(dump);
    }
    state.reset_cli_session();
    state.reset_warm_acp();
    state.refresh_meta();
    state.prewarm_acp();
    state.role_toast = Some(format!("switched to branch {}", state.tab));
}

fn draw_tree_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    modal: &TreeModal,
    state: &TuiState,
    p: &TuiPalette,
    hit: &mut UiHitMap,
) {
    let rows = modal.cached_rows();
    let visible = modal.cached_visible();
    let modal_w = ((area.width as f32 * 0.72) as u16).clamp(48, 92).min(area.width);
    let modal_h = ((area.height as f32 * 0.68) as u16).clamp(12, 26).min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(modal_w) / 2,
        y: area.y + area.height.saturating_sub(modal_h) / 2,
        width: modal_w,
        height: modal_h,
    };
    hit.modal_rect = Some(rect);
    frame.render_widget(Clear, rect);
    let block = Block::default().style(Style::default().bg(p.surface));
    frame.render_widget(block, rect);
    let inner = Rect {
        x: rect.x.saturating_add(2),
        y: rect.y.saturating_add(1),
        width: rect.width.saturating_sub(4),
        height: rect.height.saturating_sub(2),
    };
    let mut lines: Vec<Line<'static>> = vec![
        Line::from(vec![
            Span::styled(
                format!("SESSION TREE · {}", state.tab),
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "   ↑/↓ · PgUp/PgDn · Enter rewind/branch · Esc close",
                Style::default().fg(p.muted),
            ),
        ]),
        // Fuzzy jump-point input, on the line the modal used to leave blank.
        Line::from(vec![
            Span::styled("▎ ", Style::default().fg(p.accent).bg(p.surface_alt)),
            if modal.query.is_empty() {
                Span::styled(
                    "type to fuzzy-find a turn, tool call, or branch",
                    Style::default().fg(p.muted).bg(p.surface_alt),
                )
            } else {
                Span::styled(
                    format!(
                        "{}  · {} match{}",
                        modal.query,
                        visible.len(),
                        if visible.len() == 1 { "" } else { "es" }
                    ),
                    Style::default().fg(p.text).bg(p.surface_alt),
                )
            },
        ])
        .style(Style::default().bg(p.surface_alt)),
    ];
    if rows.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No turns yet. Start chatting, then use /tree or /fork to branch.",
            Style::default().fg(p.muted),
        )));
    } else if visible.is_empty() {
        lines.push(Line::from(Span::styled(
            format!(
                "  Nothing matches \"{}\". Backspace to widen, Ctrl+U to clear.",
                modal.query
            ),
            Style::default().fg(p.muted),
        )));
    } else {
        let selected = modal.selected.min(visible.len().saturating_sub(1));
        // Header + filter input + position footer.
        let max_vis = inner.height.saturating_sub(3) as usize;
        let start = selected.saturating_sub(max_vis.saturating_sub(1));
        hit.modal_list_area = Some(Rect {
            x: inner.x,
            y: inner.y.saturating_add(2),
            width: inner.width,
            height: inner.height.saturating_sub(2),
        });
        hit.modal_scroll_offset = start;
        for (vis_idx, &row_idx) in visible.iter().enumerate().skip(start).take(max_vis) {
            let Some(row) = rows.get(row_idx) else {
                continue;
            };
            let is_sel = vis_idx == selected;
            let row_bg = if is_sel { p.surface_alt } else { p.surface };
            let prefix = if is_sel { "▸ " } else { "  " };
            let gutter = Style::default().fg(p.muted).bg(row_bg);
            match row {
                TreeRow::Turn {
                    kind,
                    role,
                    preview,
                    replayed,
                    ..
                } => {
                    let role_color = match kind {
                        TreeRowKind::User => p.accent,
                        TreeRowKind::Assistant => p.accent_alt,
                        TreeRowKind::Refusal => p.error,
                    };
                    let mut spans = vec![
                        Span::styled(prefix, Style::default().fg(p.accent).bg(row_bg)),
                        Span::styled("├─ ", gutter),
                        Span::styled(
                            format!("{:<10} ", role),
                            Style::default()
                                .fg(role_color)
                                .bg(row_bg)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ];
                    if *replayed {
                        spans.push(Span::styled("↺ ", Style::default().fg(p.muted).bg(row_bg)));
                    }
                    spans.push(Span::styled(
                        preview.clone(),
                        Style::default()
                            .fg(if is_sel { p.text } else { p.text_dim })
                            .bg(row_bg),
                    ));
                    lines.push(Line::from(spans));
                }
                TreeRow::Tool {
                    tool,
                    summary,
                    is_error,
                    replayed,
                    last,
                    ..
                } => {
                    let mut spans = vec![
                        Span::styled(prefix, Style::default().fg(p.accent).bg(row_bg)),
                        Span::styled(if *last { "│  └ " } else { "│  ├ " }, gutter),
                        Span::styled(
                            format!("[{tool}]"),
                            Style::default()
                                .fg(if *is_error { p.error } else { p.muted })
                                .bg(row_bg),
                        ),
                    ];
                    if *replayed {
                        spans.push(Span::styled(" ↺", Style::default().fg(p.muted).bg(row_bg)));
                    }
                    if !summary.is_empty() {
                        spans.push(Span::styled(
                            format!(" {summary}"),
                            Style::default()
                                .fg(if *is_error {
                                    p.error
                                } else if is_sel {
                                    p.text
                                } else {
                                    p.text_dim
                                })
                                .bg(row_bg),
                        ));
                    }
                    lines.push(Line::from(spans));
                }
                TreeRow::Branch {
                    tab, turns, preview, ..
                } => {
                    lines.push(Line::from(vec![
                        Span::styled(prefix, Style::default().fg(p.success).bg(row_bg)),
                        Span::styled("╰─ ⎇ branch ", Style::default().fg(p.success).bg(row_bg)),
                        Span::styled(
                            format!("{tab} · {turns} turns · "),
                            Style::default()
                                .fg(if is_sel { p.text } else { p.text_dim })
                                .bg(row_bg)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            preview.clone(),
                            Style::default()
                                .fg(if is_sel { p.text } else { p.muted })
                                .bg(row_bg),
                        ),
                    ]));
                }
            }
        }
        let position = if modal.query.trim().is_empty() {
            format!("  ({}/{})", selected + 1, visible.len())
        } else {
            // Say how much of the history the filter is hiding.
            format!(
                "  ({}/{}) · {} rows in tree · Backspace widen · Ctrl+U clear",
                selected + 1,
                visible.len(),
                rows.len()
            )
        };
        lines.push(Line::from(Span::styled(
            position,
            Style::default().fg(p.muted),
        )));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

const SETTINGS_COUNT: usize = 14;

fn handle_approval_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let mut answer: Option<AcpPermissionAnswer> = None;
    let mut abort_turn = false;
    {
        let Some(modal) = state.approval_modal.as_mut() else {
            return;
        };
        let count = modal.request.options.len();
        let mut confirm = false;
        match key.code {
            KeyCode::Esc => answer = Some(AcpPermissionAnswer::Cancelled),
            KeyCode::Char('c') if ctrl => abort_turn = true,
            KeyCode::Up | KeyCode::Left | KeyCode::Char('k') | KeyCode::Char('h') => {
                modal.selected = modal.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Right | KeyCode::Char('j') | KeyCode::Char('l') => {
                if modal.selected + 1 < count {
                    modal.selected += 1;
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => confirm = true,
            KeyCode::Char(ch @ '1'..='9') => {
                let idx = ch as usize - '1' as usize;
                if idx < count {
                    modal.selected = idx;
                    confirm = true;
                }
            }
            _ => {}
        }
        if confirm {
            answer = Some(
                modal
                    .request
                    .options
                    .get(modal.selected)
                    .map(|option| AcpPermissionAnswer::Selected(option.option_id.clone()))
                    .unwrap_or(AcpPermissionAnswer::Cancelled),
            );
        }
    }
    if abort_turn {
        state.cancel_active_turn(true, "cancelled");
        return;
    }
    if let Some(answer) = answer {
        answer_approval(state, answer);
    }
}

/// Send the chosen answer to the blocked worker and close the card.
fn answer_approval(state: &mut TuiState, answer: AcpPermissionAnswer) {
    let Some(modal) = state.approval_modal.take() else {
        return;
    };
    let label = match &answer {
        AcpPermissionAnswer::Selected(option_id) => modal
            .request
            .options
            .iter()
            .find(|option| &option.option_id == option_id)
            .map(|option| option.name.clone())
            .unwrap_or_else(|| "selected".to_string()),
        AcpPermissionAnswer::Cancelled => "dismissed".to_string(),
    };
    if let Some(reply) = modal.reply {
        let _ = reply.send(answer);
    }
    let verb = if modal.request.is_question() {
        "answered"
    } else {
        "approval"
    };
    state.role_toast = Some(format!("{verb} · {label}"));
    state.live_status = Some("resuming…".into());
    state.live_last_event_at = Some(Instant::now());
}

fn handle_settings_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && key.code == KeyCode::Char('c') {
        state.settings_modal = None;
        return;
    }
    match key.code {
        KeyCode::Esc => {
            state.settings_modal = None;
        }
        KeyCode::Up => {
            if let Some(m) = state.settings_modal.as_mut() {
                m.selected = m.selected.saturating_sub(1);
            }
        }
        KeyCode::Down => {
            if let Some(m) = state.settings_modal.as_mut() {
                if m.selected + 1 < SETTINGS_COUNT {
                    m.selected += 1;
                }
            }
        }
        KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right | KeyCode::Left => {
            let idx = state.settings_modal.as_ref().map(|m| m.selected).unwrap_or(0);
            match idx {
                0 => {
                    let available: Vec<&'static str> = all_harness_specs()
                        .into_iter()
                        .filter(|h| h.name != "hashmal-py" && harness_is_available(h.name))
                        .map(|h| h.name)
                        .collect();
                    if available.len() <= 1 {
                        state.role_toast = Some("no other harness is installed".into());
                    } else {
                        let pos = available.iter().position(|&h| h == state.harness).unwrap_or(0);
                        let next = available[(pos + 1) % available.len()];
                        if let Ok(spec) = adapter_for(next) {
                            state.harness = spec.name.to_string();
                            state.adapter_tier = spec.tier;
                            if let Some(m) = default_model_for_harness(spec.name) {
                                state.model = m.id;
                                state.model_tier = m.tier;
                            }
                            state.reset_cli_session();
                            state.refresh_harness_commands();
                            state.record_current_role_binding();
                            state.save_prefs();
                            state.prewarm_acp();
                        }
                    }
                }
                1 => state.cycle_role(),
                2 => {
                    state.settings_modal = None;
                    state.open_team_modal();
                }
                3 => state.cycle_thinking(),
                4 => {
                    if !state.naked_mode {
                        state.naked_mode = true;
                        state.naked_archive = false;
                    } else if !state.naked_archive {
                        state.naked_archive = true;
                    } else {
                        state.naked_mode = false;
                        state.naked_archive = false;
                    }
                    state.save_prefs();
                }
                5 => {
                    let next = match state.effective_freehand() {
                        FreehandMode::On => FreehandMode::Off,
                        FreehandMode::Off => FreehandMode::On,
                    };
                    state.freehand_override = Some(next);
                    state.save_prefs();
                }
                6 => {
                    state.model_tier = match state.model_tier {
                        ModelTier::Frontier => ModelTier::Lower,
                        ModelTier::Lower => ModelTier::Frontier,
                    };
                    state.save_prefs();
                }
                7 => {
                    let themes = available_themes(&state.dir);
                    if themes.len() <= 1 {
                        state.role_toast = Some("no other theme is available".into());
                    } else {
                        let pos = themes.iter().position(|t| t == &state.palette.name).unwrap_or(0);
                        let next = &themes[(pos + 1) % themes.len()];
                        if let Ok(pal) = TuiPalette::resolve(&state.dir, Some(next)) {
                            state.palette = pal;
                            state.rebuild_rendered_entries();
                            state.save_prefs();
                        }
                    }
                }
                8 => {
                    state.dry_run = !state.dry_run;
                }
                9 => {
                    state.show_inspector = !state.show_inspector;
                    if state.show_inspector {
                        state.refresh_meta();
                    }
                }
                10 => {
                    state.show_hints = !state.show_hints;
                    state.save_prefs();
                }
                11 => {
                    state.auto_failover = !state.auto_failover;
                    state.save_prefs();
                }
                12 => {
                    state.mouse_capture = !state.mouse_capture;
                    state.mouse_capture_explicit = true;
                    state.save_prefs();
                }
                13 => {
                    state.set_permission(next_permission(state.permission));
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// Floating card for a blocking `session/request_permission`.
///
/// Tool approvals and `ask` questions share the wire shape, so the card changes
/// its title and hint based on `AcpPermissionRequest::is_question`.
fn draw_approval_modal(frame: &mut Frame<'_>, area: Rect, modal: &ApprovalModal, p: &TuiPalette) {
    let option_rows = modal.request.options.len().max(1) as u16;
    let modal_w = area.width.saturating_sub(8).clamp(40, 78).min(area.width);
    let modal_h = (option_rows + 9).min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(modal_w) / 2,
        y: area.y + area.height.saturating_sub(modal_h) / 2,
        width: modal_w,
        height: modal_h,
    };
    frame.render_widget(Clear, rect);
    frame.render_widget(Block::default().style(Style::default().bg(p.surface)), rect);
    let inner = Rect {
        x: rect.x.saturating_add(2),
        y: rect.y.saturating_add(1),
        width: rect.width.saturating_sub(4),
        height: rect.height.saturating_sub(2),
    };

    let is_question = modal.request.is_question();
    let heading = if is_question { "QUESTION" } else { "APPROVAL" };
    let subject = match (&modal.request.tool_name, &modal.request.tool_kind) {
        (Some(name), Some(kind)) => format!("{name} · {kind}"),
        (Some(name), None) => name.clone(),
        (None, Some(kind)) => kind.clone(),
        (None, None) => String::new(),
    };
    let title = truncate_single_line(
        &modal.request.title,
        inner.width.saturating_sub(2) as usize,
    );
    let hint = if is_question {
        "↑/↓ choose · Enter answer · Esc dismiss"
    } else {
        "←/→ or 1-9 choose · Enter confirm · Esc deny"
    };

    let mut lines: Vec<Line<'static>> = vec![
        Line::from(vec![
            Span::styled(
                heading,
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("   {subject}"), Style::default().fg(p.muted)),
        ]),
        Line::default(),
        Line::from(Span::styled(
            title,
            Style::default().fg(p.text).add_modifier(Modifier::BOLD),
        )),
        Line::default(),
    ];
    for (i, option) in modal.request.options.iter().enumerate() {
        let selected = i == modal.selected;
        let row_bg = if selected { p.surface_alt } else { p.surface };
        lines.push(Line::from(vec![
            Span::styled(
                if selected { "▸ " } else { "  " },
                Style::default().fg(p.accent).bg(row_bg),
            ),
            Span::styled(
                format!("{}. ", i + 1),
                Style::default().fg(p.muted).bg(row_bg),
            ),
            Span::styled(
                option.name.clone(),
                Style::default()
                    .fg(if selected { p.text } else { p.text_dim })
                    .bg(row_bg)
                    .add_modifier(if selected { Modifier::BOLD } else { Modifier::empty() }),
            ),
        ]));
    }
    if modal.request.options.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (no options offered)",
            Style::default().fg(p.muted),
        )));
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        hint,
        Style::default().fg(p.muted),
    )));
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_settings_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    modal: &SettingsModal,
    state: &TuiState,
    p: &TuiPalette,
    hit: &mut UiHitMap,
) {
    let modal_w = ((area.width as f32 * 0.62) as u16).clamp(48, 76).min(area.width);
    let modal_h = 19u16.min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(modal_w) / 2,
        y: area.y + area.height.saturating_sub(modal_h) / 2,
        width: modal_w,
        height: modal_h,
    };
    hit.modal_rect = Some(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(Block::default().style(Style::default().bg(p.surface)), rect);
    let inner = Rect {
        x: rect.x.saturating_add(2),
        y: rect.y.saturating_add(1),
        width: rect.width.saturating_sub(4),
        height: rect.height.saturating_sub(2),
    };
    hit.modal_list_area = Some(Rect {
        x: inner.x,
        y: inner.y.saturating_add(2),
        width: inner.width,
        height: inner.height.saturating_sub(2),
    });
    let naked_val = if state.naked_archive {
        "archive (O(N^2) disk)"
    } else if state.naked_mode {
        "on (in-memory)"
    } else {
        "off"
    };
    let permission_val = match state.permission {
        PermissionPosture::Reject => "reject (read-only)",
        PermissionPosture::Ask => "ask (approval cards)",
        PermissionPosture::Allow => "allow (YOLO · asks questions)",
    };
    let items: [(&str, String); SETTINGS_COUNT] = [
        ("Harness", format!("{} ({})", state.harness, execution_mode_label(&state.harness))),
        ("Role", state.role.clone()),
        ("Orchestrator team", state.orchestrator_team.settings_summary()),
        ("Thinking effort", state.thinking_level.clone().unwrap_or_else(|| "off".into())),
        ("Naked mode", naked_val.into()),
        ("Freehand mode", if state.effective_freehand() == FreehandMode::On { "on (bash-only)".into() } else { "off".into() }),
        ("Model tier", theme::model_tier_label(state.model_tier).into()),
        ("Theme", state.palette.name.clone()),
        ("Dry-run preview", if state.dry_run { "on".into() } else { "off".into() }),
        ("Inspector drawer", if state.show_inspector { "on".into() } else { "off".into() }),
        ("Smart hints", if state.show_hints { "on".into() } else { "off".into() }),
        ("Quota auto-failover", if state.auto_failover { "on".into() } else { "off".into() }),
        (
            "Mouse capture",
            if state.mouse_capture {
                "on (wheel & click)".into()
            } else {
                "off (native select)".into()
            },
        ),
        ("Permission", permission_val.into()),
    ];
    let mut lines: Vec<Line<'static>> = vec![
        Line::from(vec![
            Span::styled(
                "SETTINGS",
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "   ↑/↓ select · Space/Enter cycle · Esc close",
                Style::default().fg(p.muted),
            ),
        ]),
        Line::default(),
    ];
    for (i, (label, val)) in items.iter().enumerate() {
        let is_sel = i == modal.selected;
        let row_bg = if is_sel { p.surface_alt } else { p.surface };
        lines.push(Line::from(vec![
            Span::styled(
                if is_sel { "▸ " } else { "  " },
                Style::default().fg(p.accent).bg(row_bg),
            ),
            Span::styled(
                format!("{:<20}", label),
                Style::default()
                    .fg(if is_sel { p.text } else { p.text_dim })
                    .bg(row_bg)
                    .add_modifier(if is_sel { Modifier::BOLD } else { Modifier::empty() }),
            ),
            Span::styled(
                val.clone(),
                Style::default().fg(p.accent_alt).bg(row_bg),
            ),
        ]));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn new_req_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("req_{:x}", (nanos as u64) & 0x00ff_ffff_ffff)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct VisualLine {
    start: usize,
    end: usize,
    text: String,
    cols: usize,
    soft_wrapped: bool,
}

fn char_display_width(ch: char) -> usize {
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
fn grapheme_display_width(grapheme: &str) -> usize {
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

fn str_display_width(s: &str) -> usize {
    s.graphemes(true).map(grapheme_display_width).sum()
}

fn display_col_to_byte(s: &str, target_col: usize) -> usize {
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
fn layout_input(input: &str, width: usize) -> Vec<VisualLine> {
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
fn cursor_to_visual(lines: &[VisualLine], input: &str, cursor_byte: usize) -> (usize, usize) {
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
fn visual_to_cursor(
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
fn wrapped_line_count(lines: &[Line<'_>], width: u16) -> usize {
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

fn execute_auth_modal_action(state: &mut TuiState, action: AuthAction) {
    match action {
        AuthAction::CancelLogin => {
            if state
                .auth_modal
                .as_ref()
                .is_some_and(|m| m.active_login.is_some())
            {
                state.cancel_active_auth_login();
            } else if let Some(m) = state.auth_modal.as_mut() {
                m.api_key_prompt = None;
            }
            return;
        }
        AuthAction::OpenLoginUrl => {
            let url = state
                .auth_modal
                .as_ref()
                .and_then(|m| m.active_login.as_ref())
                .and_then(|l| l.last_url.clone());
            if let Some(url) = url {
                let res = crate::pty_login::open_url_in_browser(&url);
                if let Some(m) = state.auth_modal.as_mut() {
                    m.status_line = Some(match res {
                        Ok(prog) => (format!("opened sign-in URL via {prog}"), true),
                        Err(err) => (err, false),
                    });
                }
            }
            return;
        }
        AuthAction::CopyLoginUrl => {
            let url = state
                .auth_modal
                .as_ref()
                .and_then(|m| m.active_login.as_ref())
                .and_then(|l| l.last_url.clone());
            if let Some(url) = url {
                let res = copy_to_clipboard(&url);
                if let Some(m) = state.auth_modal.as_mut() {
                    m.status_line = Some(match res {
                        Ok(tool) => (format!("copied sign-in URL ({tool})"), true),
                        Err(err) => (err, false),
                    });
                }
            }
            return;
        }
        AuthAction::CopyDeviceCode => {
            let code = state
                .auth_modal
                .as_ref()
                .and_then(|m| m.active_login.as_ref())
                .and_then(|l| l.last_device_code.clone());
            if let Some(code) = code {
                let res = copy_to_clipboard(&code);
                if let Some(m) = state.auth_modal.as_mut() {
                    m.status_line = Some(match res {
                        Ok(tool) => (format!("copied device code {code} ({tool})"), true),
                        Err(err) => (err, false),
                    });
                }
            }
            return;
        }
        AuthAction::Refresh => {
            if let Some(m) = state.auth_modal.as_mut() {
                m.status_line = Some(("refreshing harness auth & quota…".into(), true));
            }
            state
                .auth_hub
                .probe_all(state.provider.clone(), state.dir.clone());
            return;
        }
        _ => {}
    }
    let idx = state
        .auth_modal
        .as_ref()
        .map(|m| m.selected)
        .unwrap_or(0);
    let Some(entry) = state.auth_hub.entries.get(idx).cloned() else {
        return;
    };
    if !entry.installed && entry.harness != "morpheus" {
        if let Some(m) = state.auth_modal.as_mut() {
            m.status_line = Some((
                format!("{} is not installed in PATH", entry.harness),
                false,
            ));
        }
        return;
    }
    match action {
        AuthAction::Login => {
            state.trigger_auth_login(&entry.harness, None, true);
        }
        AuthAction::Logout => {
            state.trigger_auth_logout(&entry.harness, None, true, false);
        }
        AuthAction::SwitchAccount => {
            state.trigger_auth_logout(&entry.harness, None, true, true);
        }
        AuthAction::UseHarness => {
            state.auth_modal = None;
            state.switch_harness_from_auth(&entry.harness);
        }
        _ => {}
    }
}

fn handle_auth_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    // 1. Embedded walled-garden PTY login session owns keys while running.
    if state
        .auth_modal
        .as_ref()
        .is_some_and(|m| m.active_login.is_some())
    {
        if key.code == KeyCode::Esc || (ctrl && key.code == KeyCode::Char('c')) {
            state.cancel_active_auth_login();
            return;
        }
        if ctrl {
            match key.code {
                KeyCode::Char('o') | KeyCode::Char('O') => {
                    execute_auth_modal_action(state, AuthAction::OpenLoginUrl);
                    return;
                }
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    execute_auth_modal_action(state, AuthAction::CopyLoginUrl);
                    return;
                }
                KeyCode::Char('k') | KeyCode::Char('K') => {
                    execute_auth_modal_action(state, AuthAction::CopyDeviceCode);
                    return;
                }
                KeyCode::Char('v') | KeyCode::Char('V') => {
                    if let Some(text) = read_clipboard_text() {
                        if let Some(login) = state
                            .auth_modal
                            .as_mut()
                            .and_then(|m| m.active_login.as_mut())
                        {
                            login.session.write_bytes(text.as_bytes());
                        }
                    }
                    return;
                }
                _ => {}
            }
        }
        if let Some(login) = state
            .auth_modal
            .as_mut()
            .and_then(|m| m.active_login.as_mut())
        {
            login.session.write_key(key);
        }
        return;
    }

    // 2. Masked API-key entry prompt for built-in Morpheus providers.
    if state
        .auth_modal
        .as_ref()
        .is_some_and(|m| m.api_key_prompt.is_some())
    {
        if key.code == KeyCode::Esc || (ctrl && key.code == KeyCode::Char('c')) {
            if let Some(m) = state.auth_modal.as_mut() {
                m.api_key_prompt = None;
                m.status_line = Some(("cancelled API key entry".into(), false));
            }
            return;
        }
        match key.code {
            KeyCode::Tab | KeyCode::Right => {
                if let Some(p) = state
                    .auth_modal
                    .as_mut()
                    .and_then(|m| m.api_key_prompt.as_mut())
                {
                    p.env_idx = (p.env_idx + 1) % MORPHEUS_API_KEY_ENVS.len();
                }
            }
            KeyCode::BackTab | KeyCode::Left => {
                if let Some(p) = state
                    .auth_modal
                    .as_mut()
                    .and_then(|m| m.api_key_prompt.as_mut())
                {
                    p.env_idx = (p.env_idx + MORPHEUS_API_KEY_ENVS.len() - 1)
                        % MORPHEUS_API_KEY_ENVS.len();
                }
            }
            KeyCode::Backspace => {
                if let Some(p) = state
                    .auth_modal
                    .as_mut()
                    .and_then(|m| m.api_key_prompt.as_mut())
                {
                    p.value.pop();
                }
            }
            KeyCode::Char('v') | KeyCode::Char('V') if ctrl => {
                if let Some(text) = read_clipboard_text() {
                    if let Some(p) = state
                        .auth_modal
                        .as_mut()
                        .and_then(|m| m.api_key_prompt.as_mut())
                    {
                        p.value.push_str(text.trim());
                    }
                }
            }
            KeyCode::Enter => {
                let submitted = state
                    .auth_modal
                    .as_mut()
                    .and_then(|m| m.api_key_prompt.take());
                if let Some(prompt) = submitted {
                    let (env_key, label) = MORPHEUS_API_KEY_ENVS[prompt.env_idx];
                    let trimmed = prompt.value.trim();
                    if trimmed.is_empty() {
                        if let Some(m) = state.auth_modal.as_mut() {
                            m.status_line =
                                Some((format!("{env_key} unchanged (empty input)"), false));
                        }
                    } else {
                        std::env::set_var(env_key, trimmed);
                        state
                            .auth_hub
                            .probe_one("morpheus", state.provider.clone(), state.dir.clone());
                        state.model_catalog.refresh();
                        if let Some(m) = state.auth_modal.as_mut() {
                            m.status_line = Some((
                                format!(
                                    "saved {label} key ({env_key}) for this session · export in shell rc to persist"
                                ),
                                true,
                            ));
                        }
                    }
                }
            }
            KeyCode::Char(c) if !ctrl => {
                if let Some(p) = state
                    .auth_modal
                    .as_mut()
                    .and_then(|m| m.api_key_prompt.as_mut())
                {
                    p.value.push(c);
                }
            }
            _ => {}
        }
        return;
    }

    // 3. Standard `/auth` hub list navigation.
    if ctrl && key.code == KeyCode::Char('c') {
        state.auth_modal = None;
        return;
    }
    let len = state.auth_hub.entries.len();
    match key.code {
        KeyCode::Esc => {
            state.auth_modal = None;
        }
        KeyCode::Up | KeyCode::Char('k') => {
            if let Some(m) = state.auth_modal.as_mut() {
                m.selected = m.selected.saturating_sub(1);
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if let Some(m) = state.auth_modal.as_mut() {
                if len > 0 && m.selected + 1 < len {
                    m.selected += 1;
                }
            }
        }
        KeyCode::Char('l') | KeyCode::Char('L') => {
            execute_auth_modal_action(state, AuthAction::Login);
        }
        KeyCode::Char('x') | KeyCode::Char('X') => {
            execute_auth_modal_action(state, AuthAction::Logout);
        }
        KeyCode::Char('s') | KeyCode::Char('S') => {
            execute_auth_modal_action(state, AuthAction::SwitchAccount);
        }
        KeyCode::Char('u') | KeyCode::Char('U') | KeyCode::Enter => {
            execute_auth_modal_action(state, AuthAction::UseHarness);
        }
        KeyCode::Char('r') | KeyCode::Char('R') => {
            execute_auth_modal_action(state, AuthAction::Refresh);
        }
        KeyCode::Char('p') | KeyCode::Char('P') | KeyCode::Tab => {
            if let Some(m) = state.auth_modal.as_mut() {
                m.pi_provider_idx = m.pi_provider_idx.wrapping_add(1);
            }
        }
        _ => {}
    }
}

fn draw_auth_login_subview(
    frame: &mut Frame,
    area: Rect,
    state: &mut TuiState,
    p: &TuiPalette,
) {
    let modal_w = area.width.saturating_sub(4).clamp(62, 108).min(area.width);
    let modal_h = area.height.saturating_sub(4).clamp(16, 28).min(area.height);
    let x = area.x + area.width.saturating_sub(modal_w) / 2;
    let y = area.y + area.height.saturating_sub(modal_h) / 2;
    let rect = Rect {
        x,
        y,
        width: modal_w,
        height: modal_h,
    };
    state.hit_map.modal_rect = Some(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(Block::default().style(Style::default().bg(p.surface)), rect);

    let inner = Rect {
        x: rect.x.saturating_add(2),
        y: rect.y.saturating_add(1),
        width: rect.width.saturating_sub(4),
        height: rect.height.saturating_sub(2),
    };
    if inner.width < 24 || inner.height < 10 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // header
            Constraint::Length(1), // detected OAuth URL / device code banner
            Constraint::Length(1), // clickable action bar
            Constraint::Length(1), // spacer
            Constraint::Min(6),    // embedded PTY viewport
            Constraint::Length(1), // footer hint / status
        ])
        .split(inner);

    // Resize PTY to match embedded pane (minus 2 cols for left accent gutter).
    let pty_rows = chunks[4].height.max(6);
    let pty_cols = chunks[4].width.saturating_sub(2).max(24);
    let (title, cmd_label, elapsed, snap, status_line) = {
        let Some(modal) = state.auth_modal.as_mut() else {
            return;
        };
        let status_line = modal.status_line.clone();
        let Some(login) = modal.active_login.as_mut() else {
            return;
        };
        login.session.resize(pty_rows, pty_cols);
        let snap = login.session.snapshot(p.text, p.surface_alt);
        if let Some(url) = snap.urls.last() {
            login.last_url = Some(url.clone());
        }
        if let Some(code) = &snap.device_code {
            login.last_device_code = Some(code.clone());
        }
        (
            login.title.clone(),
            login.command_label.clone(),
            login.session.elapsed_secs(),
            snap,
            status_line,
        )
    };

    let last_url = state
        .auth_modal
        .as_ref()
        .and_then(|m| m.active_login.as_ref())
        .and_then(|l| l.last_url.clone());
    let last_code = state
        .auth_modal
        .as_ref()
        .and_then(|m| m.active_login.as_ref())
        .and_then(|l| l.last_device_code.clone());

    let spin = SPINNER_FRAMES
        [((state.started_at.elapsed().as_millis() / 80) as usize) % SPINNER_FRAMES.len()];
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                format!("◆ {title} "),
                Style::default()
                    .fg(p.accent)
                    .bg(p.surface)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("· `{cmd_label}` · {spin} {elapsed}s"),
                Style::default().fg(p.muted).bg(p.surface),
            ),
        ])),
        chunks[0],
    );

    // Smart URL / device-code banner
    let banner_line = if let Some(code) = &last_code {
        let url_part = last_url
            .as_deref()
            .map(|u| format!(" · {}", truncate_single_line(u, chunks[1].width.saturating_sub(28) as usize)))
            .unwrap_or_default();
        Line::from(vec![
            Span::styled("  code ", Style::default().fg(p.muted).bg(p.surface)),
            Span::styled(
                format!(" {code} "),
                Style::default()
                    .fg(p.bg)
                    .bg(p.accent_alt)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(url_part, Style::default().fg(p.accent).bg(p.surface)),
        ])
    } else if let Some(url) = &last_url {
        let budget = chunks[1].width.saturating_sub(8) as usize;
        Line::from(vec![
            Span::styled("  url ", Style::default().fg(p.muted).bg(p.surface)),
            Span::styled(
                truncate_single_line(url, budget),
                Style::default()
                    .fg(p.accent)
                    .bg(p.surface)
                    .add_modifier(Modifier::UNDERLINED),
            ),
        ])
    } else {
        Line::from(Span::styled(
            "  running inside Morpheus · complete sign-in below or in your browser",
            Style::default().fg(p.text_dim).bg(p.surface),
        ))
    };
    frame.render_widget(Paragraph::new(banner_line), chunks[1]);

    // Clickable actions bar
    let mut actions: Vec<(&str, AuthAction, bool, ratatui::style::Color)> = Vec::new();
    if last_url.is_some() {
        actions.push((" [Ctrl+O] Open Browser ", AuthAction::OpenLoginUrl, true, p.accent));
        actions.push((" [Ctrl+Y] Copy URL ", AuthAction::CopyLoginUrl, true, p.accent_alt));
    }
    if last_code.is_some() {
        actions.push((" [Ctrl+K] Copy Code ", AuthAction::CopyDeviceCode, true, p.success));
    }
    actions.push((" [Esc] Cancel Login ", AuthAction::CancelLogin, true, p.warning));

    let mut btn_spans: Vec<Span<'static>> = Vec::new();
    let mut cur_x = chunks[2].x;
    for (idx, (label, action, enabled, color)) in actions.iter().enumerate() {
        if idx > 0 {
            btn_spans.push(Span::styled(" ", Style::default().bg(p.surface)));
            cur_x = cur_x.saturating_add(1);
        }
        let w = str_display_width(label) as u16;
        btn_spans.push(Span::styled(
            (*label).to_string(),
            Style::default()
                .fg(p.bg)
                .bg(*color)
                .add_modifier(Modifier::BOLD),
        ));
        if *enabled {
            state.hit_map.auth_action_buttons.push((
                Rect {
                    x: cur_x,
                    y: chunks[2].y,
                    width: w,
                    height: 1,
                },
                *action,
            ));
        }
        cur_x = cur_x.saturating_add(w);
    }
    frame.render_widget(Paragraph::new(Line::from(btn_spans)), chunks[2]);

    // Embedded themed PTY viewport
    let pty_area = chunks[4];
    frame.render_widget(
        Block::default().style(Style::default().bg(p.surface_alt)),
        pty_area,
    );
    let mut rendered: Vec<Line<'static>> = Vec::with_capacity(pty_area.height as usize);
    for line in snap.lines.into_iter().take(pty_area.height as usize) {
        let mut spans = vec![Span::styled(
            "▎ ",
            Style::default().fg(p.accent).bg(p.surface_alt),
        )];
        spans.extend(line.spans);
        rendered.push(Line::from(spans));
    }
    frame.render_widget(
        Paragraph::new(rendered).style(Style::default().bg(p.surface_alt)),
        pty_area,
    );

    if snap.cursor.2 {
        let cx = pty_area
            .x
            .saturating_add(2)
            .saturating_add(snap.cursor.1)
            .min(pty_area.x.saturating_add(pty_area.width.saturating_sub(1)));
        let cy = pty_area
            .y
            .saturating_add(snap.cursor.0)
            .min(pty_area.y.saturating_add(pty_area.height.saturating_sub(1)));
        frame.set_cursor_position((cx, cy));
    }

    let footer = if let Some((msg, ok)) = status_line {
        Line::from(vec![
            Span::styled(
                if ok { "✓ " } else { "⚠ " },
                Style::default()
                    .fg(if ok { p.success } else { p.warning })
                    .bg(p.surface),
            ),
            Span::styled(
                truncate_single_line(&msg, chunks[5].width.saturating_sub(3) as usize),
                Style::default().fg(p.text_dim).bg(p.surface),
            ),
        ])
    } else {
        Line::from(Span::styled(
            "Type or paste directly into the prompt · Ctrl+V paste · Esc or Ctrl+C cancels login only",
            Style::default().fg(p.muted).bg(p.surface),
        ))
    };
    frame.render_widget(Paragraph::new(footer), chunks[5]);
}

fn draw_api_key_subview(
    frame: &mut Frame,
    area: Rect,
    state: &mut TuiState,
    p: &TuiPalette,
) {
    let Some(prompt) = state
        .auth_modal
        .as_ref()
        .and_then(|m| m.api_key_prompt.as_ref())
    else {
        return;
    };
    let modal_w = area.width.saturating_sub(6).clamp(56, 82).min(area.width);
    let modal_h = 11u16.min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(modal_w) / 2,
        y: area.y + area.height.saturating_sub(modal_h) / 2,
        width: modal_w,
        height: modal_h,
    };
    state.hit_map.modal_rect = Some(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(Block::default().style(Style::default().bg(p.surface)), rect);
    let inner = Rect {
        x: rect.x.saturating_add(2),
        y: rect.y.saturating_add(1),
        width: rect.width.saturating_sub(4),
        height: rect.height.saturating_sub(2),
    };
    let (env_key, label) = MORPHEUS_API_KEY_ENVS[prompt.env_idx];
    let already_set = std::env::var(env_key).is_ok_and(|v| !v.trim().is_empty());
    let masked = if prompt.value.is_empty() {
        "paste or type API key…".to_string()
    } else {
        let dots = "•".repeat(prompt.value.chars().count().min(48));
        dots
    };
    let mut prov_spans = vec![Span::styled(
        "  provider: ",
        Style::default().fg(p.muted).bg(p.surface),
    )];
    for (idx, (_, name)) in MORPHEUS_API_KEY_ENVS.iter().enumerate() {
        if idx > 0 {
            prov_spans.push(Span::styled(" ", Style::default().bg(p.surface)));
        }
        let sel = idx == prompt.env_idx;
        prov_spans.push(Span::styled(
            format!(" {name} "),
            if sel {
                Style::default()
                    .fg(p.bg)
                    .bg(p.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(p.text_dim).bg(p.surface_alt)
            },
        ));
    }
    let lines = vec![
        Line::from(vec![
            Span::styled(
                "◆ built-in morpheus · API key ",
                Style::default()
                    .fg(p.accent)
                    .bg(p.surface)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("· Tab cycles provider", Style::default().fg(p.muted).bg(p.surface)),
        ]),
        Line::default(),
        Line::from(prov_spans),
        Line::from(vec![
            Span::styled(
                format!("  env var:  {env_key} "),
                Style::default().fg(p.text_dim).bg(p.surface),
            ),
            Span::styled(
                if already_set { "(currently set)" } else { "(not set)" },
                Style::default()
                    .fg(if already_set { p.success } else { p.warning })
                    .bg(p.surface),
            ),
        ]),
        Line::default(),
        Line::from(vec![
            Span::styled("▎ ", Style::default().fg(p.accent).bg(p.surface_alt)),
            Span::styled(
                masked,
                Style::default()
                    .fg(if prompt.value.is_empty() { p.muted } else { p.text })
                    .bg(p.surface_alt),
            ),
        ]),
        Line::default(),
        Line::from(Span::styled(
            format!("Enter save {label} key for this session · Ctrl+V paste · Esc cancel"),
            Style::default().fg(p.muted).bg(p.surface),
        )),
    ];
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_auth_modal(
    frame: &mut Frame,
    area: Rect,
    state: &mut TuiState,
    p: &TuiPalette,
) {
    if state
        .auth_modal
        .as_ref()
        .is_some_and(|m| m.active_login.is_some())
    {
        draw_auth_login_subview(frame, area, state, p);
        return;
    }
    if state
        .auth_modal
        .as_ref()
        .is_some_and(|m| m.api_key_prompt.is_some())
    {
        draw_api_key_subview(frame, area, state, p);
        return;
    }
    let Some(modal) = state.auth_modal.as_ref() else {
        return;
    };
    let modal_w = area.width.saturating_sub(6).clamp(58, 96).min(area.width);
    let modal_h = area.height.saturating_sub(4).clamp(15, 22).min(area.height);
    let x = area.x + area.width.saturating_sub(modal_w) / 2;
    let y = area.y + area.height.saturating_sub(modal_h) / 2;
    let rect = Rect {
        x,
        y,
        width: modal_w,
        height: modal_h,
    };
    state.hit_map.modal_rect = Some(rect);

    frame.render_widget(Clear, rect);
    frame.render_widget(Block::default().style(Style::default().bg(p.surface)), rect);

    let inner = Rect {
        x: rect.x.saturating_add(2),
        y: rect.y.saturating_add(1),
        width: rect.width.saturating_sub(4),
        height: rect.height.saturating_sub(2),
    };
    if inner.width < 20 || inner.height < 10 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // header
            Constraint::Length(1), // spacer
            Constraint::Length(state.auth_hub.entries.len() as u16), // harness rows
            Constraint::Length(1), // spacer
            Constraint::Length(2), // selected harness detail / quota / pi provider
            Constraint::Length(1), // action bar (clickable)
            Constraint::Min(1),    // status / busy feedback
        ])
        .split(inner);

    let spin = SPINNER_FRAMES[((state.started_at.elapsed().as_millis() / 80) as usize) % SPINNER_FRAMES.len()];
    let mut header_spans = vec![
        Span::styled(
            "◆ harness auth & accounts ",
            Style::default()
                .fg(p.accent)
                .bg(p.surface)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "· login, logout & switch accounts without leaving Morpheus",
            Style::default().fg(p.muted).bg(p.surface),
        ),
    ];
    if state.auth_hub.probing {
        header_spans.push(Span::styled(
            format!("  {spin}"),
            Style::default().fg(p.accent).bg(p.surface),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(header_spans)), chunks[0]);

    state.hit_map.modal_list_area = Some(chunks[2]);
    let mut rows: Vec<Line<'static>> = Vec::new();
    for (idx, entry) in state.auth_hub.entries.iter().enumerate() {
        let is_sel = idx == modal.selected;
        let is_active = entry.harness == state.harness;
        let row_bg = if is_sel { p.surface_alt } else { p.surface };
        let prefix = if is_sel {
            "▸ "
        } else if is_active {
            "● "
        } else {
            "  "
        };
        let (badge_glyph, badge_text, badge_color) = match entry.status {
            AuthStatusKind::Checking => (spin, "checking", p.muted),
            AuthStatusKind::SignedIn => ("●", "signed in", p.success),
            AuthStatusKind::QuotaExhausted => ("⚠", "quota 0%", p.error),
            AuthStatusKind::SignedOut => ("○", "signed out", p.warning),
            AuthStatusKind::NotInstalled => ("·", "missing", p.muted),
            AuthStatusKind::ApiKeyReady => ("●", "api ready", p.success),
            AuthStatusKind::ApiKeyMissing => ("○", "no key", p.warning),
        };
        let active_tag = if is_active { " [active]" } else { "" };
        let acct_budget = (chunks[2].width as usize).saturating_sub(38).max(10);
        let acct_clean = truncate_single_line(&entry.account, acct_budget);
        rows.push(Line::from(vec![
            Span::styled(
                prefix,
                Style::default()
                    .fg(if is_sel || is_active { p.accent } else { p.muted })
                    .bg(row_bg),
            ),
            Span::styled(
                format!("{:<11}", entry.harness),
                Style::default()
                    .fg(if is_sel { p.text } else { p.text_dim })
                    .bg(row_bg)
                    .add_modifier(if is_sel || is_active {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(
                format!("{badge_glyph} {:<11} ", badge_text),
                Style::default()
                    .fg(badge_color)
                    .bg(row_bg)
                    .add_modifier(if is_sel {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(
                acct_clean,
                Style::default()
                    .fg(if is_sel { p.text } else { p.text_dim })
                    .bg(row_bg),
            ),
            Span::styled(
                active_tag,
                Style::default()
                    .fg(p.accent_alt)
                    .bg(row_bg)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
    }
    frame.render_widget(Paragraph::new(rows), chunks[2]);

    // Selected harness detail block
    let sel_entry = state.auth_hub.entries.get(modal.selected);
    let mut detail_lines: Vec<Line<'static>> = Vec::new();
    if let Some(entry) = sel_entry {
        let mut line1 = vec![
            Span::styled("▎ ", Style::default().fg(p.accent).bg(p.surface)),
            Span::styled(
                format!("{} ", entry.display),
                Style::default()
                    .fg(p.text)
                    .bg(p.surface)
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        if !entry.detail.is_empty() {
            line1.push(Span::styled(
                format!("· {}", entry.detail),
                Style::default().fg(p.text_dim).bg(p.surface),
            ));
        }
        detail_lines.push(Line::from(line1));

        if entry.harness == "pi" {
            let target_prov = state.selected_pi_provider(None);
            detail_lines.push(Line::from(vec![
                Span::styled("  target provider: ", Style::default().fg(p.muted).bg(p.surface)),
                Span::styled(
                    target_prov,
                    Style::default()
                        .fg(p.accent_alt)
                        .bg(p.surface)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    "  (press p / Tab to cycle provider)",
                    Style::default().fg(p.muted).bg(p.surface),
                ),
            ]));
        } else if entry.harness == "agy" && !entry.quota_buckets.is_empty() {
            let mut qspans = vec![Span::styled(
                "  quota: ",
                Style::default().fg(p.muted).bg(p.surface),
            )];
            for (bi, b) in entry.quota_buckets.iter().enumerate() {
                if bi > 0 {
                    qspans.push(Span::styled(" · ", Style::default().fg(p.muted).bg(p.surface)));
                }
                let qcolor = if b.remaining_pct == 0 {
                    p.error
                } else if b.remaining_pct < 20 {
                    p.warning
                } else {
                    p.success
                };
                qspans.push(Span::styled(
                    format!("{} {}%", b.group, b.remaining_pct),
                    Style::default()
                        .fg(qcolor)
                        .bg(p.surface)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            detail_lines.push(Line::from(qspans));
        } else if entry.harness == "morpheus" {
            detail_lines.push(Line::from(Span::styled(
                "  press l to enter a provider API key inside Morpheus, or run /provider <name>",
                Style::default().fg(p.muted).bg(p.surface),
            )));
        } else if entry.can_login {
            detail_lines.push(Line::from(Span::styled(
                format!(
                    "  run /login {} if you have another account to switch to, or use the actions below",
                    entry.harness
                ),
                Style::default().fg(p.muted).bg(p.surface),
            )));
        } else {
            detail_lines.push(Line::from(Span::styled(
                "  click an action below or use keyboard shortcuts",
                Style::default().fg(p.muted).bg(p.surface),
            )));
        }
    }
    frame.render_widget(Paragraph::new(detail_lines), chunks[4]);

    // Clickable action buttons bar
    let can_login = sel_entry.is_some_and(|e| e.can_login);
    let can_logout = sel_entry.is_some_and(|e| e.can_logout);
    let can_switch = sel_entry.is_some_and(|e| e.can_switch);
    let can_use = sel_entry.is_some_and(|e| e.installed);

    let login_btn_label = if sel_entry.is_some_and(|e| e.harness == "morpheus") {
        " [l] Set API Key "
    } else {
        " [l] Login "
    };
    let buttons: [(&str, AuthAction, bool, ratatui::style::Color); 5] = [
        (login_btn_label, AuthAction::Login, can_login, p.success),
        (" [x] Logout ", AuthAction::Logout, can_logout, p.warning),
        (" [s] Switch Account ", AuthAction::SwitchAccount, can_switch, p.accent),
        (" [Enter] Use ", AuthAction::UseHarness, can_use, p.accent_alt),
        (" [r] Refresh ", AuthAction::Refresh, true, p.text_dim),
    ];
    let mut btn_spans: Vec<Span<'static>> = Vec::new();
    let mut cur_x = chunks[5].x;
    for (idx, (label, action, enabled, color)) in buttons.iter().enumerate() {
        if idx > 0 {
            btn_spans.push(Span::styled(" ", Style::default().bg(p.surface)));
            cur_x = cur_x.saturating_add(1);
        }
        let w = str_display_width(label) as u16;
        let style = if *enabled {
            Style::default()
                .fg(p.bg)
                .bg(*color)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(p.muted).bg(p.surface_alt)
        };
        btn_spans.push(Span::styled((*label).to_string(), style));
        if *enabled {
            state.hit_map.auth_action_buttons.push((
                Rect {
                    x: cur_x,
                    y: chunks[5].y,
                    width: w,
                    height: 1,
                },
                *action,
            ));
        }
        cur_x = cur_x.saturating_add(w);
    }
    frame.render_widget(Paragraph::new(Line::from(btn_spans)), chunks[5]);

    // Status / busy line
    let status_line = if let Some(busy) = &modal.busy_label {
        Line::from(vec![
            Span::styled(format!("{spin} "), Style::default().fg(p.accent).bg(p.surface)),
            Span::styled(busy.clone(), Style::default().fg(p.text).bg(p.surface)),
        ])
    } else if let Some((msg, ok)) = &modal.status_line {
        Line::from(vec![
            Span::styled(
                if *ok { "✓ " } else { "⚠ " },
                Style::default()
                    .fg(if *ok { p.success } else { p.warning })
                    .bg(p.surface),
            ),
            Span::styled(
                truncate_single_line(msg, chunks[6].width.saturating_sub(3) as usize),
                Style::default()
                    .fg(if *ok { p.text } else { p.warning })
                    .bg(p.surface),
            ),
        ])
    } else {
        Line::from(Span::styled(
            "Esc or click outside to close",
            Style::default().fg(p.muted).bg(p.surface),
        ))
    };
    frame.render_widget(Paragraph::new(status_line), chunks[6]);
}

fn handle_resume_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl {
        match key.code {
            KeyCode::Char('c') => {
                state.resume_picker = None;
                return;
            }
            KeyCode::Char('a') => {
                if let Some(picker) = state.resume_picker.as_mut() {
                    picker.move_home();
                }
                return;
            }
            KeyCode::Char('e') => {
                if let Some(picker) = state.resume_picker.as_mut() {
                    picker.move_end();
                }
                return;
            }
            KeyCode::Char('w') => {
                if let Some(picker) = state.resume_picker.as_mut() {
                    picker.delete_word_back(&state.session_index.sessions);
                }
                return;
            }
            KeyCode::Char('u') => {
                if let Some(picker) = state.resume_picker.as_mut() {
                    picker.kill_to_start(&state.session_index.sessions);
                }
                return;
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Esc => {
            state.resume_picker = None;
        }
        KeyCode::Tab => {
            if let Some(picker) = state.resume_picker.as_mut() {
                picker.cycle_source_filter();
                picker.clamp_selection(&state.session_index.sessions);
            }
        }
        KeyCode::Left => {
            if let Some(picker) = state.resume_picker.as_mut() {
                picker.move_left();
            }
        }
        KeyCode::Right => {
            if let Some(picker) = state.resume_picker.as_mut() {
                picker.move_right();
            }
        }
        KeyCode::Home => {
            if let Some(picker) = state.resume_picker.as_mut() {
                picker.move_home();
            }
        }
        KeyCode::End => {
            if let Some(picker) = state.resume_picker.as_mut() {
                picker.move_end();
            }
        }
        KeyCode::Up => {
            if let Some(picker) = state.resume_picker.as_mut() {
                picker.selected = picker.selected.saturating_sub(1);
            }
        }
        KeyCode::Down => {
            if let Some(picker) = state.resume_picker.as_mut() {
                let len = picker
                    .filtered_indices_cached(
                        &state.session_index.sessions,
                        state.session_index.version,
                    )
                    .len();
                if len > 0 && picker.selected + 1 < len {
                    picker.selected += 1;
                }
            }
        }
        KeyCode::Backspace => {
            if let Some(picker) = state.resume_picker.as_mut() {
                picker.backspace(&state.session_index.sessions);
            }
        }
        KeyCode::Delete => {
            if let Some(picker) = state.resume_picker.as_mut() {
                picker.delete_forward(&state.session_index.sessions);
            }
        }
        KeyCode::Enter => {
            let chosen = state.resume_picker.as_ref().and_then(|picker| {
                picker
                    .filtered(&state.session_index.sessions)
                    .get(picker.selected)
                    .copied()
                    .cloned()
            });
            state.resume_picker = None;
            if let Some(session) = chosen {
                state.apply_resume_session(session);
            }
        }
        KeyCode::Char(c) if !ctrl => {
            if let Some(picker) = state.resume_picker.as_mut() {
                picker.insert_char(c, &state.session_index.sessions);
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_resume_picker(
    frame: &mut Frame,
    area: Rect,
    picker: &mut ResumePicker,
    index: &SessionIndex,
    current_tab: &str,
    spin_tick: usize,
    p: &TuiPalette,
    hit: &mut UiHitMap,
) {
    let modal_w = area.width.saturating_sub(8).clamp(46, 94).min(area.width);
    let modal_h = area.height.saturating_sub(6).clamp(10, 22).min(area.height);
    let x = area.x + (area.width.saturating_sub(modal_w)) / 2;
    let y = area.y + (area.height.saturating_sub(modal_h)) / 2;
    let modal = Rect {
        x,
        y,
        width: modal_w,
        height: modal_h,
    };
    hit.modal_rect = Some(modal);

    frame.render_widget(Clear, modal);
    frame.render_widget(Block::default().style(Style::default().bg(p.surface)), modal);

    let inner = Rect {
        x: modal.x + 2,
        y: modal.y + 1,
        width: modal.width.saturating_sub(4),
        height: modal.height.saturating_sub(2),
    };
    if inner.width == 0 || inner.height < 4 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);

    let count_badge = if index.scanning {
        format!("({} · scanning…)", index.sessions.len())
    } else {
        format!("({})", index.sessions.len())
    };
    let title_str = "◆ resume ";
    let badge_str = format!("{count_badge}  ");
    let all_str = if picker.source_filter.is_none() {
        " ALL "
    } else {
        " all "
    };
    let mut pill_x = chunks[0]
        .x
        .saturating_add(str_display_width(title_str) as u16)
        .saturating_add(str_display_width(&badge_str) as u16);
    let all_w = str_display_width(all_str) as u16;
    hit.modal_filter_pills.push((
        Rect {
            x: pill_x,
            y: chunks[0].y,
            width: all_w,
            height: 1,
        },
        None,
    ));
    pill_x = pill_x.saturating_add(all_w);

    let mut header_spans = vec![
        Span::styled(
            title_str,
            Style::default()
                .fg(p.accent)
                .bg(p.surface)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(badge_str, Style::default().fg(p.muted).bg(p.surface)),
        Span::styled(
            all_str,
            if picker.source_filter.is_none() {
                Style::default()
                    .fg(p.bg)
                    .bg(p.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(p.muted).bg(p.surface)
            },
        ),
    ];
    for (idx, (_, label)) in RESUME_SOURCES.iter().enumerate() {
        let active = picker.source_filter == Some(idx);
        let pill_text = format!(" {label} ");
        pill_x = pill_x.saturating_add(1);
        let pw = str_display_width(&pill_text) as u16;
        hit.modal_filter_pills.push((
            Rect {
                x: pill_x,
                y: chunks[0].y,
                width: pw,
                height: 1,
            },
            Some(idx),
        ));
        pill_x = pill_x.saturating_add(pw);
        header_spans.push(Span::styled(" ", Style::default().bg(p.surface)));
        header_spans.push(Span::styled(
            pill_text,
            if active {
                Style::default()
                    .fg(p.bg)
                    .bg(p.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(p.text_dim).bg(p.surface)
            },
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(header_spans)), chunks[0]);

    hit.modal_search_inner = Some(chunks[1]);
    let search_line = Line::from(vec![
        Span::styled("▎ ", Style::default().fg(p.accent).bg(p.surface_alt)),
        if picker.query.is_empty() {
            Span::styled(
                "type to fuzzy-find (e.g. pi/, auth, nix) · Tab/click filters harness",
                Style::default().fg(p.muted).bg(p.surface_alt),
            )
        } else {
            Span::styled(
                picker.query.clone(),
                Style::default().fg(p.text).bg(p.surface_alt),
            )
        },
    ]);
    frame.render_widget(
        Paragraph::new(search_line).style(Style::default().bg(p.surface_alt)),
        chunks[1],
    );

    let selected = picker.selected;
    let max_rows = chunks[3].height as usize;
    let scroll_offset = if selected >= max_rows {
        selected + 1 - max_rows
    } else {
        0
    };
    hit.modal_list_area = Some(chunks[3]);
    hit.modal_scroll_offset = scroll_offset;

    let item_indices = picker.filtered_indices_cached(&index.sessions, index.version);
    let mut rows: Vec<Line<'static>> = Vec::new();
    if item_indices.is_empty() && index.scanning {
        let spin = SPINNER_FRAMES[spin_tick % SPINNER_FRAMES.len()];
        rows.push(Line::from(Span::styled(
            format!("  {spin} scanning Morpheus tabs & foreign sessions..."),
            Style::default().fg(p.accent).bg(p.surface),
        )));
    } else if item_indices.is_empty() {
        rows.push(Line::from(Span::styled(
            "  no matching sessions found",
            Style::default().fg(p.muted).bg(p.surface),
        )));
    } else {
        for (rel_idx, &sess_idx) in item_indices
            .iter()
            .skip(scroll_offset)
            .take(max_rows)
            .enumerate()
        {
            let Some(item) = index.sessions.get(sess_idx) else {
                continue;
            };
            let abs_idx = scroll_offset + rel_idx;
            let is_sel = abs_idx == selected;
            let is_cur = item.source == SessionSource::MorpheusTab && item.id == current_tab;
            let row_bg = if is_sel { p.surface_alt } else { p.surface };
            let prefix = if is_sel {
                "▸ "
            } else if is_cur {
                "● "
            } else {
                "  "
            };
            let source_color = match item.source {
                SessionSource::MorpheusTab => p.accent,
                SessionSource::Agy => p.accent,
                SessionSource::Claude => p.warning,
                SessionSource::Pi => p.success,
                SessionSource::Codex => p.accent_alt,
                SessionSource::Reasonix => p.code_fg,
            };
            let label = item.full_label();
            let short_label = if label.chars().count() > 28 {
                let mut s: String = label.chars().take(27).collect();
                s.push('…');
                s
            } else {
                label
            };
            let title_budget = (inner.width as usize).saturating_sub(36);
            let title_clean = item.title.replace(['\n', '\r'], " ");
            let short_title = if title_clean.chars().count() > title_budget {
                let mut s: String = title_clean.chars().take(title_budget.saturating_sub(1)).collect();
                s.push('…');
                s
            } else {
                title_clean
            };
            rows.push(Line::from(vec![
                Span::styled(
                    prefix,
                    Style::default()
                        .fg(if is_sel || is_cur { p.accent } else { p.muted })
                        .bg(row_bg),
                ),
                Span::styled(
                    format!("{:<29}", short_label),
                    Style::default()
                        .fg(source_color)
                        .bg(row_bg)
                        .add_modifier(if is_sel { Modifier::BOLD } else { Modifier::empty() }),
                ),
                Span::styled(
                    format!(" {}", short_title),
                    Style::default()
                        .fg(if is_sel { p.text } else { p.text_dim })
                        .bg(row_bg),
                ),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(rows), chunks[3]);

    let safe_cursor = picker.cursor.min(picker.query.len());
    let cursor_cols = str_display_width(&picker.query[..safe_cursor]) as u16;
    let cx = chunks[1].x.saturating_add(2).saturating_add(cursor_cols);
    frame.set_cursor_position((cx.min(chunks[1].x + chunks[1].width.saturating_sub(1)), chunks[1].y));
}

fn execute_team_modal_action(state: &mut TuiState, action: TeamAction) {
    let slot_idx = state.team_modal.as_ref().map(|m| m.selected).unwrap_or(0);
    let slot = TeamSlot::from_index(slot_idx);
    match action {
        TeamAction::PickModel => {
            state.model_picker = Some(ModelPicker::open_for_team_slot(&state.model_catalog, slot));
        }
        TeamAction::UseCurrent => {
            let binding = state.current_binding();
            let label = binding.label();
            state.orchestrator_team.set(slot, Some(binding.clone()));
            if slot == TeamSlot::Supervisor && state.role == "orchestrator" {
                state.apply_role_binding(&binding);
            }
            state.save_prefs();
            if let Some(m) = state.team_modal.as_mut() {
                m.status_line = Some((format!("{} -> {label} (current)", slot.name()), true));
            }
        }
        TeamAction::ClearSlot => {
            state.orchestrator_team.set(slot, None);
            state.save_prefs();
            if let Some(m) = state.team_modal.as_mut() {
                m.status_line = Some((format!("cleared {} slot", slot.name()), true));
            }
        }
        TeamAction::ActivateOrchestrator => {
            state.activate_orchestrator_role();
        }
    }
}

fn draw_orchestrator_team_strip(
    frame: &mut Frame,
    area: Rect,
    state: &mut TuiState,
    p: &TuiPalette,
) {
    if area.width < 12 || area.height == 0 {
        return;
    }
    let delegation = state.orchestrator_team.delegation_active();
    let badge_bg = if delegation { p.accent } else { p.warning };
    let badge_text = if delegation {
        " ◆ orchestrator team "
    } else {
        " ◆ orchestrator (solo) "
    };
    let action_text = if delegation {
        " Ctrl+G edit "
    } else {
        " Ctrl+G setup team "
    };

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut cur_x = area.x;
    let max_x = area.x.saturating_add(area.width);
    let action_w = str_display_width(action_text) as u16;

    // Leading orchestrator badge (clickable to open team modal).
    let badge_w = str_display_width(badge_text) as u16;
    if cur_x.saturating_add(badge_w) <= max_x {
        spans.push(Span::styled(
            badge_text.to_string(),
            Style::default()
                .fg(p.bg)
                .bg(badge_bg)
                .add_modifier(Modifier::BOLD),
        ));
        state.hit_map.orchestrator_strip_slots.push((
            Rect {
                x: cur_x,
                y: area.y,
                width: badge_w,
                height: 1,
            },
            None,
        ));
        cur_x = cur_x.saturating_add(badge_w);
    }

    // Reserve space for the trailing `[Ctrl+G edit]` button.
    let slots_limit_x = max_x.saturating_sub(action_w.saturating_add(1));
    let slot_specs: [(TeamSlot, &str); 3] = [
        (TeamSlot::Supervisor, "sup"),
        (TeamSlot::Implementer, "imp"),
        (TeamSlot::Reviewer, "rev"),
    ];
    let remaining_for_slots = slots_limit_x.saturating_sub(cur_x) as usize;
    let per_slot_budget = (remaining_for_slots / 3).saturating_sub(8).clamp(8, 28);

    for (slot, short_name) in slot_specs {
        let (val, is_set) = match state.orchestrator_team.get(slot) {
            Some(b) => (truncate_single_line(&b.label(), per_slot_budget), true),
            None if slot == TeamSlot::Supervisor => (
                truncate_single_line(&format!("{}/{}", state.harness, state.model), per_slot_budget),
                false,
            ),
            None => ("unset".to_string(), false),
        };
        let sep = " · ";
        let chip = format!("{short_name}:{val}");
        let sep_w = str_display_width(sep) as u16;
        let chip_w = str_display_width(&chip) as u16;
        if cur_x.saturating_add(sep_w).saturating_add(chip_w) > slots_limit_x {
            break;
        }
        spans.push(Span::styled(
            sep.to_string(),
            Style::default().fg(p.muted).bg(p.surface_alt),
        ));
        cur_x = cur_x.saturating_add(sep_w);

        let chip_fg = if is_set {
            p.accent_alt
        } else if slot == TeamSlot::Supervisor {
            p.text_dim
        } else {
            p.warning
        };
        spans.push(Span::styled(
            chip,
            Style::default()
                .fg(chip_fg)
                .bg(p.surface_alt)
                .add_modifier(if is_set { Modifier::BOLD } else { Modifier::empty() }),
        ));
        state.hit_map.orchestrator_strip_slots.push((
            Rect {
                x: cur_x,
                y: area.y,
                width: chip_w,
                height: 1,
            },
            Some(slot),
        ));
        cur_x = cur_x.saturating_add(chip_w);
    }

    if cur_x.saturating_add(action_w) <= max_x {
        let pad = max_x.saturating_sub(cur_x.saturating_add(action_w)) as usize;
        if pad > 0 {
            spans.push(Span::styled(
                " ".repeat(pad),
                Style::default().bg(p.surface_alt),
            ));
            cur_x = cur_x.saturating_add(pad as u16);
        }
        spans.push(Span::styled(
            action_text.to_string(),
            Style::default()
                .fg(p.bg)
                .bg(if delegation { p.accent_alt } else { p.warning })
                .add_modifier(Modifier::BOLD),
        ));
        state.hit_map.orchestrator_strip_slots.push((
            Rect {
                x: cur_x,
                y: area.y,
                width: action_w,
                height: 1,
            },
            None,
        ));
    }

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(p.surface_alt)),
        area,
    );
}

fn handle_team_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if (ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('g')))
        || (alt && matches!(key.code, KeyCode::Char('t') | KeyCode::Char('T')))
    {
        state.team_modal = None;
        return;
    }
    match key.code {
        KeyCode::Esc => {
            state.team_modal = None;
        }
        KeyCode::Tab => {
            if let Some(m) = state.team_modal.as_mut() {
                m.selected = (m.selected + 1) % TeamSlot::ALL.len();
            }
        }
        KeyCode::Char('1') => {
            if let Some(m) = state.team_modal.as_mut() {
                m.selected = TeamSlot::Supervisor.index();
            }
        }
        KeyCode::Char('2') => {
            if let Some(m) = state.team_modal.as_mut() {
                m.selected = TeamSlot::Implementer.index();
            }
        }
        KeyCode::Char('3') => {
            if let Some(m) = state.team_modal.as_mut() {
                m.selected = TeamSlot::Reviewer.index();
            }
        }
        KeyCode::Up | KeyCode::Char('k') => {
            if let Some(m) = state.team_modal.as_mut() {
                m.selected = m.selected.saturating_sub(1);
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if let Some(m) = state.team_modal.as_mut() {
                if m.selected + 1 < TeamSlot::ALL.len() {
                    m.selected += 1;
                }
            }
        }
        KeyCode::Enter | KeyCode::Char('p') | KeyCode::Char('P') => {
            execute_team_modal_action(state, TeamAction::PickModel);
        }
        KeyCode::Char('c') | KeyCode::Char('C') => {
            execute_team_modal_action(state, TeamAction::UseCurrent);
        }
        KeyCode::Char('x') | KeyCode::Char('X') | KeyCode::Backspace | KeyCode::Delete => {
            execute_team_modal_action(state, TeamAction::ClearSlot);
        }
        KeyCode::Char('a') | KeyCode::Char('A') => {
            execute_team_modal_action(state, TeamAction::ActivateOrchestrator);
        }
        _ => {}
    }
}

fn draw_team_modal(
    frame: &mut Frame,
    area: Rect,
    state: &mut TuiState,
    p: &TuiPalette,
) {
    let Some(modal) = state.team_modal.as_ref() else {
        return;
    };
    let modal_w = area.width.saturating_sub(6).clamp(60, 94).min(area.width);
    let modal_h = 16u16.min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(modal_w) / 2,
        y: area.y + area.height.saturating_sub(modal_h) / 2,
        width: modal_w,
        height: modal_h,
    };
    state.hit_map.modal_rect = Some(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(Block::default().style(Style::default().bg(p.surface)), rect);

    let inner = Rect {
        x: rect.x.saturating_add(2),
        y: rect.y.saturating_add(1),
        width: rect.width.saturating_sub(4),
        height: rect.height.saturating_sub(2),
    };
    if inner.width < 24 || inner.height < 10 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // header
            Constraint::Length(1), // delegation status banner
            Constraint::Length(1), // spacer
            Constraint::Length(6), // 3 slots x 2 lines
            Constraint::Length(1), // spacer
            Constraint::Length(1), // clickable action bar
            Constraint::Min(1),    // footer / status
        ])
        .split(inner);

    let role_badge = if state.role == "orchestrator" {
        (" active role ", p.success)
    } else {
        (" inactive role (Tab or press a) ", p.muted)
    };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                "◆ orchestrator team ",
                Style::default()
                    .fg(p.accent)
                    .bg(p.surface)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("· ", Style::default().fg(p.muted).bg(p.surface)),
            Span::styled(
                role_badge.0,
                Style::default()
                    .fg(if state.role == "orchestrator" { p.bg } else { p.text_dim })
                    .bg(if state.role == "orchestrator" { role_badge.1 } else { p.surface_alt })
                    .add_modifier(Modifier::BOLD),
            ),
        ])),
        chunks[0],
    );

    let delegation_line = if state.orchestrator_team.delegation_active() {
        Line::from(vec![
            Span::styled("● ", Style::default().fg(p.success).bg(p.surface)),
            Span::styled(
                "delegation active · supervisor dispatches sub-runs to assigned implementer/reviewer",
                Style::default().fg(p.text_dim).bg(p.surface),
            ),
        ])
    } else {
        Line::from(vec![
            Span::styled("○ ", Style::default().fg(p.accent).bg(p.surface)),
            Span::styled(
                "role-profile defaults · supervisor dispatches the profile implementer/reviewer; assign slots to override",
                Style::default().fg(p.text_dim).bg(p.surface),
            ),
        ])
    };
    frame.render_widget(Paragraph::new(delegation_line), chunks[1]);

    state.hit_map.modal_list_area = Some(chunks[3]);
    let mut rows: Vec<Line<'static>> = Vec::with_capacity(6);
    for (idx, slot) in TeamSlot::ALL.iter().enumerate() {
        let is_sel = idx == modal.selected;
        let row_bg = if is_sel { p.surface_alt } else { p.surface };
        let binding = state.orchestrator_team.get(*slot);
        let (val_text, val_color) = match binding {
            Some(b) => (b.label(), p.accent_alt),
            None if *slot == TeamSlot::Supervisor => (
                format!("(inherits active: {}/{})", state.harness, state.model),
                p.muted,
            ),
            None => ("(unset · click or press Enter to pick)".to_string(), p.muted),
        };
        rows.push(Line::from(vec![
            Span::styled(
                if is_sel { "▸ " } else { "  " },
                Style::default().fg(p.accent).bg(row_bg),
            ),
            Span::styled(
                format!("{:<13}", slot.name()),
                Style::default()
                    .fg(if is_sel { p.text } else { p.text_dim })
                    .bg(row_bg)
                    .add_modifier(if is_sel { Modifier::BOLD } else { Modifier::empty() }),
            ),
            Span::styled(
                truncate_single_line(&val_text, chunks[3].width.saturating_sub(17) as usize),
                Style::default()
                    .fg(val_color)
                    .bg(row_bg)
                    .add_modifier(if binding.is_some() { Modifier::BOLD } else { Modifier::empty() }),
            ),
        ]));
        rows.push(Line::from(vec![
            Span::styled("  ", Style::default().bg(row_bg)),
            Span::styled(
                truncate_single_line(slot.description(), chunks[3].width.saturating_sub(3) as usize),
                Style::default().fg(p.muted).bg(row_bg),
            ),
        ]));
    }
    frame.render_widget(Paragraph::new(rows), chunks[3]);

    let sel_slot = TeamSlot::from_index(modal.selected);
    let can_clear = state.orchestrator_team.get(sel_slot).is_some();
    let activate_label = if state.role == "orchestrator" {
        " [a] Orchestrator Active "
    } else {
        " [a] Switch to Orchestrator "
    };
    let buttons: [(&str, TeamAction, bool, ratatui::style::Color); 4] = [
        (" [Enter] Pick Model ", TeamAction::PickModel, true, p.accent),
        (" [c] Use Current ", TeamAction::UseCurrent, true, p.accent_alt),
        (" [x] Clear ", TeamAction::ClearSlot, can_clear, p.warning),
        (activate_label, TeamAction::ActivateOrchestrator, true, p.success),
    ];
    let mut btn_spans: Vec<Span<'static>> = Vec::new();
    let mut cur_x = chunks[5].x;
    for (idx, (label, action, enabled, color)) in buttons.iter().enumerate() {
        if idx > 0 {
            btn_spans.push(Span::styled(" ", Style::default().bg(p.surface)));
            cur_x = cur_x.saturating_add(1);
        }
        let w = str_display_width(label) as u16;
        let style = if *enabled {
            Style::default()
                .fg(p.bg)
                .bg(*color)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(p.muted).bg(p.surface_alt)
        };
        btn_spans.push(Span::styled((*label).to_string(), style));
        if *enabled {
            state.hit_map.team_action_buttons.push((
                Rect {
                    x: cur_x,
                    y: chunks[5].y,
                    width: w,
                    height: 1,
                },
                *action,
            ));
        }
        cur_x = cur_x.saturating_add(w);
    }
    frame.render_widget(Paragraph::new(Line::from(btn_spans)), chunks[5]);

    let footer = if let Some((msg, ok)) = &modal.status_line {
        Line::from(vec![
            Span::styled(
                if *ok { "✓ " } else { "⚠ " },
                Style::default()
                    .fg(if *ok { p.success } else { p.warning })
                    .bg(p.surface),
            ),
            Span::styled(
                truncate_single_line(msg, chunks[6].width.saturating_sub(3) as usize),
                Style::default().fg(p.text).bg(p.surface),
            ),
        ])
    } else {
        Line::from(Span::styled(
            "↑/↓ / Tab / 1-3 slot · Enter pick model · c current · x clear · a activate · Esc close",
            Style::default().fg(p.muted).bg(p.surface),
        ))
    };
    frame.render_widget(Paragraph::new(footer), chunks[6]);
}

fn handle_picker_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl {
        match key.code {
            KeyCode::Char('c') | KeyCode::Char('p') => {
                let return_slot = state.model_picker.as_ref().and_then(|p| p.target_slot);
                state.model_picker = None;
                if let Some(slot) = return_slot {
                    let mut modal = TeamModal::open();
                    modal.selected = slot.index();
                    state.team_modal = Some(modal);
                }
                return;
            }
            KeyCode::Char('a') => {
                if let Some(picker) = state.model_picker.as_mut() {
                    picker.move_home();
                }
                return;
            }
            KeyCode::Char('e') => {
                if let Some(picker) = state.model_picker.as_mut() {
                    picker.move_end();
                }
                return;
            }
            KeyCode::Char('w') => {
                if let Some(picker) = state.model_picker.as_mut() {
                    picker.delete_word_back();
                }
                return;
            }
            KeyCode::Char('u') => {
                if let Some(picker) = state.model_picker.as_mut() {
                    picker.kill_to_start();
                }
                return;
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Esc => {
            let return_slot = state.model_picker.as_ref().and_then(|p| p.target_slot);
            state.model_picker = None;
            if let Some(slot) = return_slot {
                let mut modal = TeamModal::open();
                modal.selected = slot.index();
                state.team_modal = Some(modal);
            }
        }
        KeyCode::Tab => {
            if let Some(picker) = state.model_picker.as_mut() {
                picker.cycle_harness_filter();
            }
        }
        KeyCode::Left => {
            if let Some(picker) = state.model_picker.as_mut() {
                picker.move_left();
            }
        }
        KeyCode::Right => {
            if let Some(picker) = state.model_picker.as_mut() {
                picker.move_right();
            }
        }
        KeyCode::Home => {
            if let Some(picker) = state.model_picker.as_mut() {
                picker.move_home();
            }
        }
        KeyCode::End => {
            if let Some(picker) = state.model_picker.as_mut() {
                picker.move_end();
            }
        }
        KeyCode::Up => {
            if let Some(picker) = state.model_picker.as_mut() {
                picker.selected = picker.selected.saturating_sub(1);
            }
        }
        KeyCode::Down => {
            if let Some(picker) = state.model_picker.as_mut() {
                let len = picker.filtered().len();
                if len > 0 && picker.selected + 1 < len {
                    picker.selected += 1;
                }
            }
        }
        KeyCode::Backspace => {
            if let Some(picker) = state.model_picker.as_mut() {
                picker.backspace();
            }
        }
        KeyCode::Delete => {
            if let Some(picker) = state.model_picker.as_mut() {
                picker.delete_forward();
            }
        }
        KeyCode::Enter => {
            let target_slot = state.model_picker.as_ref().and_then(|p| p.target_slot);
            let chosen = state.model_picker.as_ref().and_then(|picker| {
                let items = picker.filtered();
                items.get(picker.selected).map(|m| ModelChoice {
                    harness: m.harness.clone(),
                    adapter_tier: m.adapter_tier,
                    model_id: m.model_id.clone(),
                    provider: m.provider.clone(),
                    tier: m.tier,
                    source: m.source.clone(),
                    display_name: m.display_name.clone(),
                    available: m.available,
                    note: m.note.clone(),
                })
            });
            state.model_picker = None;
            if let Some(choice) = chosen {
                if let Some(slot) = target_slot {
                    state.apply_team_slot_choice(slot, choice);
                } else {
                    state.apply_model_choice(choice);
                }
            } else if let Some(slot) = target_slot {
                let mut modal = TeamModal::open();
                modal.selected = slot.index();
                state.team_modal = Some(modal);
            }
        }
        KeyCode::Char(c) if !ctrl => {
            if let Some(picker) = state.model_picker.as_mut() {
                picker.insert_char(c);
            }
        }
        _ => {}
    }
}

fn draw_model_picker(
    frame: &mut Frame,
    area: Rect,
    picker: &ModelPicker,
    current_harness: &str,
    current_model: &str,
    p: &TuiPalette,
    hit: &mut UiHitMap,
) {
    let modal_w = area.width.saturating_sub(8).clamp(40, 88).min(area.width);
    let modal_h = area.height.saturating_sub(6).clamp(10, 22).min(area.height);
    let x = area.x + (area.width.saturating_sub(modal_w)) / 2;
    let y = area.y + (area.height.saturating_sub(modal_h)) / 2;
    let modal = Rect {
        x,
        y,
        width: modal_w,
        height: modal_h,
    };
    hit.modal_rect = Some(modal);

    frame.render_widget(Clear, modal);
    frame.render_widget(Block::default().style(Style::default().bg(p.surface)), modal);

    let inner = Rect {
        x: modal.x + 2,
        y: modal.y + 1,
        width: modal.width.saturating_sub(4),
        height: modal.height.saturating_sub(2),
    };
    if inner.width == 0 || inner.height < 4 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);

    // Header + harness filter pills
    let title_owned = match picker.target_slot {
        Some(slot) => format!("◆ team {}  ", slot.name()),
        None => "◆ models  ".to_string(),
    };
    let title_str = title_owned.as_str();
    let all_str = if picker.harness_filter.is_none() {
        " ALL "
    } else {
        " all "
    };
    let mut pill_x = chunks[0]
        .x
        .saturating_add(str_display_width(title_str) as u16);
    let all_w = str_display_width(all_str) as u16;
    hit.modal_filter_pills.push((
        Rect {
            x: pill_x,
            y: chunks[0].y,
            width: all_w,
            height: 1,
        },
        None,
    ));
    pill_x = pill_x.saturating_add(all_w);

    let mut filter_spans = vec![
        Span::styled(
            title_str,
            Style::default()
                .fg(p.accent)
                .bg(p.surface)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            all_str,
            if picker.harness_filter.is_none() {
                Style::default()
                    .fg(p.bg)
                    .bg(p.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(p.muted).bg(p.surface)
            },
        ),
    ];
    for (idx, h) in picker.harnesses.iter().enumerate() {
        let active = picker.harness_filter == Some(idx);
        let pill_text = format!(" {h} ");
        pill_x = pill_x.saturating_add(1);
        let pw = str_display_width(&pill_text) as u16;
        hit.modal_filter_pills.push((
            Rect {
                x: pill_x,
                y: chunks[0].y,
                width: pw,
                height: 1,
            },
            Some(idx),
        ));
        pill_x = pill_x.saturating_add(pw);
        filter_spans.push(Span::styled(" ", Style::default().bg(p.surface)));
        filter_spans.push(Span::styled(
            pill_text,
            if active {
                Style::default()
                    .fg(p.bg)
                    .bg(p.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(p.text_dim).bg(p.surface)
            },
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(filter_spans)), chunks[0]);

    // Fuzzy search input line
    hit.modal_search_inner = Some(chunks[1]);
    let placeholder = if picker.all.iter().any(|choice| !choice.available) {
        "type to fuzzy-find · Tab filters · unavailable rows show the missing key/endpoint"
    } else {
        "type to fuzzy-find (e.g. opus, pi/, kimi) · Tab/click filters harness"
    };
    let search_line = Line::from(vec![
        Span::styled("▎ ", Style::default().fg(p.accent).bg(p.surface_alt)),
        if picker.query.is_empty() {
            Span::styled(
                placeholder,
                Style::default().fg(p.muted).bg(p.surface_alt),
            )
        } else {
            Span::styled(
                picker.query.clone(),
                Style::default().fg(p.text).bg(p.surface_alt),
            )
        },
    ]);
    frame.render_widget(
        Paragraph::new(search_line).style(Style::default().bg(p.surface_alt)),
        chunks[1],
    );

    // Filtered list
    let items = picker.filtered();
    let max_rows = chunks[3].height as usize;
    let scroll_offset = if picker.selected >= max_rows {
        picker.selected + 1 - max_rows
    } else {
        0
    };
    hit.modal_list_area = Some(chunks[3]);
    hit.modal_scroll_offset = scroll_offset;

    let mut rows: Vec<Line<'static>> = Vec::new();
    if items.is_empty() {
        rows.push(Line::from(Span::styled(
            "  no matching models (press Tab to widen harness filter)",
            Style::default().fg(p.muted).bg(p.surface),
        )));
    } else {
        for (rel_idx, item) in items.iter().skip(scroll_offset).take(max_rows).enumerate() {
            let abs_idx = scroll_offset + rel_idx;
            let is_sel = abs_idx == picker.selected;
            let is_cur = item.harness == current_harness && item.model_id == current_model;
            let row_bg = if is_sel { p.surface_alt } else { p.surface };
            let full = item.full_label();
            let tier_label = theme::model_tier_label(item.tier);
            let tier_color = if item.tier == ModelTier::Frontier {
                p.success
            } else {
                p.warning
            };
            let availability = if item.available {
                let base = item
                    .display_name
                    .as_deref()
                    .map(|name| format!("{name} · {}", execution_mode_label(&item.harness)))
                    .unwrap_or_else(|| execution_mode_label(&item.harness).to_string());
                if item.source == "fallback" {
                    format!("{base} · fallback")
                } else {
                    base
                }
            } else {
                item.note
                    .clone()
                    .unwrap_or_else(|| "unavailable".to_string())
            };
            let availability_color = if item.available { p.muted } else { p.warning };
            let prefix = if is_sel {
                "▸ "
            } else if is_cur {
                "● "
            } else {
                "  "
            };
            rows.push(Line::from(vec![
                Span::styled(
                    prefix,
                    Style::default()
                        .fg(if is_sel || is_cur { p.accent } else { p.muted })
                        .bg(row_bg),
                ),
                Span::styled(
                    format!("{:<44}", full),
                    Style::default()
                        .fg(if !item.available {
                            p.muted
                        } else if is_sel {
                            p.text
                        } else {
                            p.text_dim
                        })
                        .bg(row_bg)
                        .add_modifier(if is_sel { Modifier::BOLD } else { Modifier::empty() }),
                ),
                Span::styled(
                    format!(" {:<8}", tier_label),
                    Style::default()
                        .fg(if item.available { tier_color } else { p.muted })
                        .bg(row_bg),
                ),
                Span::styled(
                    format!("  {availability}"),
                    Style::default().fg(availability_color).bg(row_bg),
                ),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(rows), chunks[3]);

    // Position cursor inside the search box
    let safe_cursor = picker.cursor.min(picker.query.len());
    let cursor_cols = str_display_width(&picker.query[..safe_cursor]) as u16;
    let cx = chunks[1].x.saturating_add(2).saturating_add(cursor_cols);
    frame.set_cursor_position((cx.min(chunks[1].x + chunks[1].width.saturating_sub(1)), chunks[1].y));
}

fn harness_is_available(name: &str) -> bool {
    if name == "morpheus" {
        return true;
    }
    let Some(spec) = adapter_for(name).ok() else {
        return false;
    };
    let Some(cli) = spec.cli else {
        return false;
    };
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(cli.program).is_file())
}

/// Space-separated multi-token fuzzy subsequence matcher. Higher score = better match.
fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    let cand_lower = candidate.to_ascii_lowercase();
    let mut cand_chars_cache: Option<Vec<char>> = None;
    let mut total_score = 0i32;

    for token in query.split_whitespace() {
        let tok_lower = token.to_ascii_lowercase();
        if let Some(pos) = cand_lower.find(&tok_lower) {
            // Contiguous substring match gets a strong bonus, especially at start or after '/'.
            let boundary_bonus = if pos == 0
                || cand_lower[..pos].ends_with('/')
                || cand_lower[..pos].ends_with('-')
            {
                40
            } else {
                0
            };
            total_score += 100 + boundary_bonus - (pos as i32);
            continue;
        }

        // Fall back to ordered subsequence match (lazily allocate char vec only if needed).
        let cand_chars = cand_chars_cache.get_or_insert_with(|| cand_lower.chars().collect());
        let mut ci = 0usize;
        let mut prev_match: Option<usize> = None;
        let mut sub_score = 0i32;
        for qch in tok_lower.chars() {
            let mut found = None;
            while ci < cand_chars.len() {
                if cand_chars[ci] == qch {
                    found = Some(ci);
                    ci += 1;
                    break;
                }
                ci += 1;
            }
            let idx = found?;
            sub_score += 10;
            if prev_match == Some(idx.saturating_sub(1)) {
                sub_score += 8;
            }
            if idx == 0 || matches!(cand_chars[idx - 1], '/' | '-' | '_' | ':') {
                sub_score += 12;
            }
            prev_match = Some(idx);
        }
        total_score += sub_score;
    }

    Some(total_score)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_capture_defaults_on_and_ignores_stale_off_values() {
        let fresh: TuiPrefs = serde_json::from_str("{}").unwrap();
        assert!(
            fresh.mouse_capture_enabled(),
            "touchpad/wheel scrolling must be on by default; \
             a missing prefs key previously disabled mouse capture entirely"
        );

        // Older builds saved an explicit false before capture was on by
        // default. Without the explicit marker that value is stale and must not
        // kill wheel scrolling.
        let stale: TuiPrefs = serde_json::from_str(r#"{"mouse_capture": false}"#).unwrap();
        assert!(stale.mouse_capture_enabled());

        // A real /mouse off still works.
        let disabled: TuiPrefs = serde_json::from_str(
            r#"{"mouse_capture": false, "mouse_capture_explicit": true}"#,
        )
        .unwrap();
        assert!(!disabled.mouse_capture_enabled());

        let enabled: TuiPrefs = serde_json::from_str(
            r#"{"mouse_capture": true, "mouse_capture_explicit": true}"#,
        )
        .unwrap();
        assert!(enabled.mouse_capture_enabled());
    }

    #[test]
    fn reading_mode_survives_streaming_and_live_collapse() {
        // Incoming assistant/tool/system content must not steal the viewport.
        assert!(follows_new_entry(true, false));
        assert!(!follows_new_entry(false, false));
        // The user's own prompt still jumps to the bottom.
        assert!(follows_new_entry(false, true));

        // Scrolled up while content grows: absolute offset is preserved.
        assert_eq!(resolve_transcript_scroll(false, 40, 100, 80), (40, false));
        // At the old bottom while content grows: do not snap to follow mode.
        assert_eq!(resolve_transcript_scroll(false, 80, 100, 80), (80, false));
        // Reached the bottom of unchanged content: re-engage follow.
        assert_eq!(resolve_transcript_scroll(false, 100, 100, 100), (100, true));
        // A long live turn collapsed into a shorter final entry: clamp, but
        // stay in reading mode.
        assert_eq!(resolve_transcript_scroll(false, 100, 60, 100), (60, false));
        // Follow mode always pins to the bottom.
        assert_eq!(resolve_transcript_scroll(true, 0, 60, 100), (60, true));
    }

    #[test]
    fn permission_posture_cycles_and_persists() {
        assert_eq!(
            next_permission(PermissionPosture::Reject),
            PermissionPosture::Ask
        );
        assert_eq!(
            next_permission(PermissionPosture::Ask),
            PermissionPosture::Allow
        );
        assert_eq!(
            next_permission(PermissionPosture::Allow),
            PermissionPosture::Reject
        );

        let prefs: TuiPrefs = serde_json::from_str(r#"{"permission":"allow"}"#).unwrap();
        assert_eq!(
            prefs.permission.as_deref().and_then(PermissionPosture::parse),
            Some(PermissionPosture::Allow)
        );

        assert_eq!(
            acp_command_args("agy", PermissionPosture::Allow),
            vec!["acp", "--dangerously-skip-permissions"]
        );
        assert_eq!(
            acp_command_args("reasonix", PermissionPosture::Reject),
            vec!["acp", "-permission-mode", "read-only"]
        );
        assert_eq!(
            acp_command_args("reasonix", PermissionPosture::Ask),
            vec!["acp", "-permission-mode", "auto"]
        );
    }

    #[test]
    fn allow_posture_surfaces_ask_questions_but_auto_approves_tools() {
        use morpheus_runtime::AcpPermissionOption;

        let approval = AcpPermissionRequest {
            title: "Run curl?".into(),
            tool_name: Some("bash".into()),
            tool_kind: Some("execute".into()),
            options: vec![AcpPermissionOption {
                option_id: "allow-once".into(),
                name: "Allow once".into(),
                kind: Some("allow_once".into()),
            }],
        };
        let question = AcpPermissionRequest {
            title: "Which site?".into(),
            tool_name: Some("ask".into()),
            tool_kind: Some("other".into()),
            options: vec![AcpPermissionOption {
                option_id: "live".into(),
                name: "Live site".into(),
                kind: Some("allow_once".into()),
            }],
        };

        // YOLO auto-approves tool calls...
        assert!(!permission_needs_operator(
            PermissionPosture::Allow,
            &approval
        ));
        assert_eq!(
            approval.first_allow_answer(),
            AcpPermissionAnswer::Selected("allow-once".into())
        );
        // ...but an `ask` question still belongs to the operator.
        assert!(permission_needs_operator(
            PermissionPosture::Allow,
            &question
        ));

        // Ask surfaces everything; Reject surfaces nothing.
        assert!(permission_needs_operator(
            PermissionPosture::Ask,
            &approval
        ));
        assert!(!permission_needs_operator(
            PermissionPosture::Reject,
            &approval
        ));
    }

    #[test]
    fn tree_rows_include_replayed_history_tools_and_branch_previews() {
        let bash = ToolPill {
            tool: "bash".into(),
            summary: "cargo test".into(),
            elided: None,
            is_error: false,
            running: false,
            started_at: None,
            duration_ms: Some(12),
        };
        let entries = vec![
            EntryKind::ReplayedUser {
                text: "first question".into(),
                in_handoff: false,
            },
            EntryKind::ReplayedAssistant {
                harness: "reasonix".into(),
                text: "first answer".into(),
                tools: vec![bash.clone()],
                footer: "replayed".into(),
            },
            EntryKind::System {
                title: "note".into(),
                body: "not a turn".into(),
                tone: SystemTone::Accent,
            },
            EntryKind::User {
                text: "second question".into(),
            },
            EntryKind::Assistant {
                harness: "claude".into(),
                text: "second answer".into(),
                tools: vec![],
                footer: "ok".into(),
            },
            EntryKind::Refusal {
                reason: "lower tier".into(),
                detail: "freehand".into(),
                ledger: None,
                hint: String::new(),
            },
        ];
        let branches = vec![SavedBranch {
            tab: "main-b1".into(),
            entries: vec![EntryKind::User {
                text: "abandoned path".into(),
            }],
            archived_turns: 0,
        }];

        let rows = build_tree_rows_from(&entries, &branches);

        // Replayed user, replayed assistant, its tool, live user, live
        // assistant, refusal, saved branch. System notices are skipped.
        assert_eq!(rows.len(), 7);
        assert!(matches!(
            &rows[0],
            TreeRow::Turn {
                kind: TreeRowKind::User,
                replayed: true,
                ..
            }
        ));
        assert!(matches!(
            &rows[1],
            TreeRow::Turn {
                kind: TreeRowKind::Assistant,
                replayed: true,
                ..
            }
        ));
        match &rows[2] {
            TreeRow::Tool {
                entry_idx,
                tool,
                replayed,
                last,
                ..
            } => {
                assert_eq!(*entry_idx, 1);
                assert_eq!(tool, "bash");
                assert!(*replayed);
                assert!(*last);
            }
            other => panic!("expected tool row, got {other:?}"),
        }
        assert!(matches!(
            &rows[4],
            TreeRow::Turn {
                kind: TreeRowKind::Assistant,
                replayed: false,
                ..
            }
        ));
        assert!(matches!(
            &rows[5],
            TreeRow::Turn {
                kind: TreeRowKind::Refusal,
                ..
            }
        ));
        match &rows[6] {
            TreeRow::Branch {
                tab,
                turns,
                preview,
                ..
            } => {
                assert_eq!(tab, "main-b1");
                assert_eq!(*turns, 1);
                assert_eq!(preview, "abandoned path");
            }
            other => panic!("expected branch row, got {other:?}"),
        }
    }

    /// The tree is a jump-point index, not just a scrollback: it must open at
    /// the newest turn (so `↑` walks backwards through history) and let a
    /// remembered phrase — even one buried deep in a long message — pull its
    /// turn up to the cursor.
    #[test]
    fn tree_modal_opens_at_the_bottom_and_fuzzy_finds_jump_points() {
        let long_turn = format!(
            "{}and later, the PENTACHORON_CHECKPOINT marker",
            "rambling context ".repeat(20)
        );
        let bash = ToolPill {
            tool: "bash".into(),
            summary: "cargo test --workspace".into(),
            elided: None,
            is_error: false,
            running: false,
            started_at: None,
            duration_ms: Some(9),
        };
        let entries = vec![
            EntryKind::ReplayedUser {
                text: "older question about parsing".into(),
                in_handoff: false,
            },
            EntryKind::ReplayedAssistant {
                harness: "reasonix".into(),
                text: "older answer".into(),
                tools: vec![],
                footer: "replayed".into(),
            },
            EntryKind::User { text: long_turn },
            EntryKind::Assistant {
                harness: "claude".into(),
                text: "ran the checks".into(),
                tools: vec![bash],
                footer: "ok".into(),
            },
        ];
        let branches = vec![SavedBranch {
            tab: "main-b1".into(),
            entries: vec![EntryKind::User {
                text: "abandoned experiment".into(),
            }],
            archived_turns: 0,
        }];
        let rows = build_tree_rows_from(&entries, &branches);

        // Opens on the last row: the modal sits at the bottom of the tree.
        let mut modal = TreeModal::open(&rows, "");
        assert_eq!(modal.selected, rows.len() - 1);
        assert_eq!(modal.query, "");
        assert_eq!(modal.visible(&rows), (0..rows.len()).collect::<Vec<_>>());

        // A phrase past the old 96-char preview still finds its turn, and the
        // typed query re-anchors the cursor on the best match.
        for c in "pentachoron_checkpoint".chars() {
            modal.push_char(&rows, c);
        }
        let visible = modal.visible(&rows);
        assert_eq!(visible.len(), 1, "only the long user turn holds that phrase");
        assert!(matches!(
            &rows[visible[0]],
            TreeRow::Turn {
                kind: TreeRowKind::User,
                ..
            }
        ));
        assert_eq!(modal.selected, 0);

        // Tool calls and branch tabs are jump points of their own.
        assert!(filter_tree_rows(&rows, "cargo test").iter().any(|&idx| {
            matches!(&rows[idx], TreeRow::Tool { tool, .. } if tool == "bash")
        }));
        assert!(filter_tree_rows(&rows, "main-b1")
            .iter()
            .any(|&idx| matches!(&rows[idx], TreeRow::Branch { .. })));

        // `/tree <phrase>` opens already filtered, with the best match under
        // the cursor.
        let prefilled = TreeModal::open(&rows, "abandoned experiment");
        assert_eq!(
            prefilled
                .visible(&rows)
                .iter()
                .filter(|&&idx| matches!(&rows[idx], TreeRow::Branch { .. }))
                .count(),
            1
        );
        assert_eq!(prefilled.selected, 0);

        // Backspacing back to empty restores the full tree, cursor at the end.
        while !modal.query.is_empty() {
            modal.backspace(&rows);
        }
        assert_eq!(modal.visible(&rows), (0..rows.len()).collect::<Vec<_>>());
        assert_eq!(modal.selected, rows.len() - 1);

        // Nothing matching yields an empty list rather than the whole tree.
        assert!(filter_tree_rows(&rows, "zzzz-no-such-turn").is_empty());
    }

    #[test]
    fn tree_filter_ranks_contiguous_matches_and_keeps_tree_order_without_query() {
        let entries = vec![
            EntryKind::User {
                text: "run cargo now".into(),
            },
            EntryKind::User {
                text: "cargo".into(),
            },
            EntryKind::User {
                text: "unrelated".into(),
            },
        ];
        let rows = build_tree_rows_from(&entries, &[]);

        // "cargo" at the start of the row outranks the same word mid-sentence.
        assert_eq!(filter_tree_rows(&rows, "cargo"), vec![1, 0]);
        // No query: chronological, which is what keeps /tree opening at the
        // bottom instead of on the best match.
        assert_eq!(filter_tree_rows(&rows, "   "), vec![0, 1, 2]);
    }

    #[test]
    fn fuzzy_matches_harness_slash_model_and_multi_token() {
        assert!(fuzzy_score("pi/", "pi/ollama/kimi-k2.6:cloud").is_some());
        assert!(fuzzy_score("pi kimi", "pi/ollama/kimi-k2.6:cloud").is_some());
        assert!(fuzzy_score("opus", "claude/claude-opus-4-6").is_some());
        assert!(fuzzy_score("claude/", "pi/ollama/kimi-k2.6:cloud").is_none());

        let exact_prefix = fuzzy_score("opus", "claude/claude-opus-4-6").unwrap();
        let scattered = fuzzy_score("opus", "opencode/google/user-test").unwrap();
        assert!(exact_prefix > scattered);
    }

    #[test]
    fn slash_palette_navigation_wraps_and_scrolls_selection_into_view() {
        // Down from the last row wraps to the first; Up from the first wraps
        // to the last.
        assert_eq!(next_slash_selection(0, 3, true), Some(1));
        assert_eq!(next_slash_selection(2, 3, true), Some(0));
        assert_eq!(next_slash_selection(0, 3, false), Some(2));
        assert_eq!(next_slash_selection(1, 3, false), Some(0));
        assert_eq!(next_slash_selection(0, 0, true), None);

        // A 10-row window follows the highlight through longer match sets.
        assert_eq!(slash_window_start(3, 0, 10), 0);
        assert_eq!(slash_window_start(12, 0, 10), 0);
        assert_eq!(slash_window_start(12, 9, 10), 0);
        assert_eq!(slash_window_start(12, 10, 10), 1);
        assert_eq!(slash_window_start(12, 11, 10), 2);
    }

    #[test]
    fn slash_palette_renders_the_highlighted_row_and_navigation_hint() {
        use ratatui::backend::TestBackend;

        let p = TuiPalette::morpheus();
        let matches = vec![
            SlashMatch {
                cmd: "/model".into(),
                desc: "fuzzy-find models".into(),
                harness: None,
            },
            SlashMatch {
                cmd: "/new".into(),
                desc: "start a fresh session".into(),
                harness: None,
            },
        ];
        let backend = TestBackend::new(64, 3);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            let area = f.area();
            draw_slash_hints(f, area, &matches, 0, 1, &p);
        })
        .unwrap();

        let buf = term.backend().buffer();
        let mut screen = String::new();
        for y in 0..3 {
            for x in 0..64 {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(
            screen.contains("▸ /new"),
            "second row must carry the selection cursor:\n{screen}"
        );
        assert!(
            !screen.contains("▸ /model"),
            "unselected rows must not carry the cursor:\n{screen}"
        );
        assert!(
            screen.contains("↑/↓ move · Enter choose · Tab complete"),
            "palette must teach the keyboard controls:\n{screen}"
        );
    }

    #[test]
    fn naked_context_dump_preserves_every_turn_verbatim() {
        let entries = vec![
            EntryKind::System {
                title: "banner".into(),
                body: "ignored".into(),
                tone: SystemTone::Accent,
            },
            EntryKind::User {
                text: "first question".into(),
            },
            EntryKind::Assistant {
                harness: "opencode".into(),
                text: "first answer".into(),
                tools: Vec::new(),
                footer: "ok".into(),
            },
            EntryKind::User {
                text: "second question".into(),
            },
        ];
        let (dump, turns) =
            build_full_context_dump_from_entries(&entries, "opencode", "claude").unwrap();
        assert_eq!(turns, 3);
        assert!(dump.contains("from opencode -> claude · 3 turns"));
        assert!(dump.contains("USER:\nfirst question"));
        assert!(dump.contains("ASSISTANT (opencode):\nfirst answer"));
        assert!(dump.contains("USER:\nsecond question"));
        assert!(!dump.contains("ignored"));
    }

    #[test]
    fn native_session_and_cli_session_id_extraction_work() {
        assert_eq!(native_session_harness(&SessionSource::Pi), Some("pi"));
        assert_eq!(native_session_harness(&SessionSource::Claude), Some("claude"));
        assert_eq!(native_session_harness(&SessionSource::Codex), Some("codex"));
        assert_eq!(native_session_harness(&SessionSource::Agy), None);

        assert_eq!(
            extract_cli_session_id(r#"{"type":"system","session_id":"abc-123"}"#).as_deref(),
            Some("abc-123")
        );
        assert_eq!(
            extract_cli_session_id(r#"{"type":"thread.started","thread_id":"thr-9"}"#).as_deref(),
            Some("thr-9")
        );
        assert_eq!(
            extract_cli_session_id(r#"{"type":"step","sessionID":"ses_42"}"#).as_deref(),
            Some("ses_42")
        );
        assert_eq!(extract_cli_session_id("plain text"), None);
    }

    #[test]
    fn absorbed_harness_commands_exclude_morpheus_overlap_and_tag_harness() {
        let harness_cmds = vec![
            ("grill-me".into(), "Interactive Q&A".into()),
            ("compact".into(), "Overlaps with Morpheus".into()),
        ];
        let matches = matching_slash_commands("/gr", "agy", &harness_cmds);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].cmd, "/grill-me");
        assert_eq!(matches[0].harness.as_deref(), Some("agy"));

        // Morpheus's own /compact wins; absorbed /compact is filtered out.
        let compact = matching_slash_commands("/compact", "agy", &harness_cmds);
        assert_eq!(compact.len(), 1);
        assert_eq!(compact[0].harness, None);
    }

    #[test]
    fn morpheus_mcp_command_shadows_every_harness_mcp() {
        for harness in ["claude", "codex", "opencode", "pi"] {
            let matches = matching_slash_commands(
                "/mcp",
                harness,
                &[("mcp".into(), "native MCP command".into())],
            );
            assert_eq!(matches.len(), 1, "harness {harness}: {matches:?}");
            assert_eq!(matches[0].cmd, "/mcp");
            assert_eq!(matches[0].harness, None);
        }
    }

    #[test]
    fn failure_classifier_detects_auth_and_quota_cleanly() {
        assert_eq!(
            classify_harness_failure("Error 401: Unauthorized - not logged in", true),
            Some(HarnessFailure::Auth)
        );
        assert_eq!(
            classify_harness_failure("RESOURCE_EXHAUSTED: quota exceeded for model", false),
            Some(HarnessFailure::Quota)
        );
        assert_eq!(
            classify_harness_failure("You've hit your usage limit for now.", false),
            Some(HarnessFailure::Quota)
        );
        assert_eq!(
            classify_harness_failure("Here is your refactored Rust function.", false),
            None
        );

        for harness in ["agy", "claude", "codex", "opencode", "pi", "reasonix"] {
            let quota_hint = format_harness_failure_hint(harness, None, HarnessFailure::Quota);
            let auth_hint = format_harness_failure_hint(harness, None, HarnessFailure::Auth);
            assert!(
                quota_hint.contains(&format!("/login {harness}")),
                "quota hint for {harness} must mention /login {harness}: {quota_hint}"
            );
            assert!(
                auth_hint.contains(&format!("/login {harness}")),
                "auth hint for {harness} must mention /login {harness}: {auth_hint}"
            );
        }
        let morpheus_hint = format_harness_failure_hint("morpheus", None, HarnessFailure::Quota);
        assert!(
            !morpheus_hint.contains("/login morpheus"),
            "API-key-only morpheus should not suggest /login morpheus: {morpheus_hint}"
        );
    }

    #[test]
    fn pasted_image_paths_and_clipboard_persistence_work() {
        let dir = std::env::temp_dir().join(format!(
            "morpheus-tui-img-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload";
        let shot = dir.join("my screenshot.png");
        let second = dir.join("diagram.webp");
        let txt = dir.join("notes.txt");
        std::fs::write(&shot, png_bytes).unwrap();
        std::fs::write(&second, b"RIFF\x00\x00\x00\x00WEBPdata").unwrap();
        std::fs::write(&txt, b"hello").unwrap();

        // Quoted, file:// URI with %20, escaped spaces, and multi-line paste all resolve.
        let quoted = format!("'{}'", shot.display());
        assert_eq!(
            extract_pasted_image_paths(&quoted, &dir),
            Some(vec![shot.clone()])
        );
        let uri = format!(
            "file://{}",
            shot.display().to_string().replace(' ', "%20")
        );
        assert_eq!(
            extract_pasted_image_paths(&uri, &dir),
            Some(vec![shot.clone()])
        );
        let multi = format!("{}\n{}", shot.display(), second.display());
        assert_eq!(
            extract_pasted_image_paths(&multi, &dir),
            Some(vec![shot.clone(), second.clone()])
        );
        // Non-image files are ignored so normal text/path pasting is untouched.
        assert_eq!(
            extract_pasted_image_paths(&txt.display().to_string(), &dir),
            None
        );

        // Clipboard persistence deduplicates by SHA-256 and formats refs cleanly.
        let saved1 = persist_clipboard_image(&dir, "image/png", png_bytes).unwrap();
        let saved2 = persist_clipboard_image(&dir, "image/png", png_bytes).unwrap();
        assert_eq!(saved1, saved2);
        assert_eq!(std::fs::read(&saved1).unwrap(), png_bytes);

        let attached = AttachedImage {
            tag: "[image #1 · png · 24 B]".into(),
            path: saved1.clone(),
            media_type: "image/png".into(),
            base64_data: encode_base64(png_bytes),
            bytes: png_bytes.len(),
        };
        let refs = append_image_file_refs("what is broken here?", &[attached]);
        assert!(refs.contains("what is broken here?"));
        assert!(refs.contains(&format!("[Attached image: {}]", saved1.display())));
        assert_eq!(format_image_bytes(512), "512 B");
        assert_eq!(format_image_bytes(2048), "2.0 KB");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bounded_live_tool_window_and_post_turn_folding_work() {
        let mk = |tool: &str, running: bool, is_error: bool, ms: Option<u64>| ToolPill {
            tool: tool.into(),
            summary: "arg".into(),
            elided: None,
            is_error,
            running,
            started_at: None,
            duration_ms: ms,
        };
        let tools = vec![
            mk("read", false, false, Some(120)),
            mk("read", false, true, Some(200)),
            mk("edit", false, false, Some(300)),
            mk("bash", false, false, Some(1400)),
            mk("read", false, false, Some(80)),
            mk("bash", true, false, None),
        ];
        let (hidden, visible) = select_live_tools(&tools, 3);
        // Active running tool, recent trailing tools, AND the earlier error all stay visible.
        assert!(visible.iter().any(|t| t.running));
        assert!(visible.iter().any(|t| t.is_error));
        assert_eq!(hidden.len() + visible.len(), tools.len());
        assert_eq!(summarize_tool_counts(&tools.iter().collect::<Vec<_>>()), "read×3, edit, bash×2");

        // Width clamping collapses multi-line summaries into one bounded line.
        assert_eq!(truncate_single_line("line1\n  line2   line3", 12), "line1 line2…");
        assert_eq!(format_duration_ms(450), "450ms");
        assert_eq!(format_duration_ms(2400), "2.4s");
        assert_eq!(format_duration_ms(65_000), "1m05s");

        // Finished entry folds >2 tools into 1 summary line + errored tools, and expands on Ctrl+O.
        let p = TuiPalette::morpheus();
        let entry = EntryKind::Assistant {
            harness: "agy".into(),
            text: "Done.".into(),
            tools: tools.clone(),
            footer: "ok".into(),
        };
        let mut folded = Vec::new();
        render_entry(&mut folded, &entry, &p, false, HistoryViewMode::Full);
        let mut expanded = Vec::new();
        render_entry(&mut expanded, &entry, &p, true, HistoryViewMode::Full);
        assert!(folded.len() < expanded.len());
    }

    #[test]
    fn composer_layout_has_zero_boundary_jitter_and_accurate_vertical_navigation() {
        // Exact boundary (len == width): stays on row 0 with cursor at col == width
        // (strictly inside avail_w = width + 1), never creating a phantom row.
        let exact = "abcdefghij";
        let lines = layout_input(exact, 10);
        assert_eq!(lines.len(), 1);
        assert_eq!(cursor_to_visual(&lines, exact, exact.len()), (0, 10));

        // One char past boundary: wraps onto row 1 smoothly.
        let over = "abcdefghijk";
        let lines_over = layout_input(over, 10);
        assert_eq!(lines_over.len(), 2);
        assert_eq!(cursor_to_visual(&lines_over, over, over.len()), (1, 1));

        // Word-boundary wrapping keeps words intact instead of mid-word chopping.
        let phrase = "hello world again";
        let wrapped = layout_input(phrase, 8);
        assert_eq!(wrapped[0].text, "hello ");
        assert_eq!(wrapped[1].text, "world ");
        assert_eq!(wrapped[2].text, "again");

        // Every byte boundary maps strictly inside `0..wrapped.len()`.
        for (byte_idx, _) in phrase.char_indices() {
            let (r, c) = cursor_to_visual(&wrapped, phrase, byte_idx);
            assert!(r < wrapped.len());
            assert!(c <= 8);
        }
        let (end_r, end_c) = cursor_to_visual(&wrapped, phrase, phrase.len());
        assert_eq!((end_r, end_c), (2, 5));

        // Moving up from row 2 col 3 lands on row 1 col 3 ("wor|ld ").
        let up_byte = visual_to_cursor(&wrapped, phrase, 1, 3);
        assert_eq!(&phrase[up_byte..up_byte + 2], "ld");
        assert_eq!(cursor_to_visual(&wrapped, phrase, up_byte), (1, 3));

        // Moving up to row 0 with a large desired column stays on row 0 (never spills to row 1).
        let clamp_byte = visual_to_cursor(&wrapped, phrase, 0, 50);
        let (r0, _) = cursor_to_visual(&wrapped, phrase, clamp_byte);
        assert_eq!(r0, 0);

        // Hard newlines and multi-byte UTF-8 stay invariant-safe.
        let multi = "first line\nsecond 🚀 line\n";
        let mlines = layout_input(multi, 12);
        assert!(mlines.len() >= 3);
        let (mr, mc) = cursor_to_visual(&mlines, multi, multi.len());
        assert_eq!((mr, mc), (mlines.len() - 1, 0));

        // Transcript wrapped_line_count accounts for word boundaries (not naive div_ceil).
        let chat_lines = vec![Line::from("aaaa bbbb ccccc")];
        assert_eq!(wrapped_line_count(&chat_lines, 8), 3);
    }

    #[test]
    fn replayed_turns_render_natively_and_carry_into_explicit_context_dumps() {
        let p = TuiPalette::morpheus();
        let tools = vec![
            ToolPill {
                tool: "Read".into(),
                summary: "morpheus-cli/src/tui.rs".into(),
                elided: None,
                is_error: false,
                running: false,
                started_at: None,
                duration_ms: Some(45),
            },
            ToolPill {
                tool: "Bash".into(),
                summary: "cargo test".into(),
                elided: None,
                is_error: true,
                running: false,
                started_at: None,
                duration_ms: Some(1200),
            },
            ToolPill {
                tool: "Edit".into(),
                summary: "morpheus-runtime/src/sessions.rs".into(),
                elided: None,
                is_error: false,
                running: false,
                started_at: None,
                duration_ms: Some(90),
            },
        ];
        let entries = vec![
            EntryKind::ReplayedUser {
                text: "Prior question".into(),
                in_handoff: true,
            },
            EntryKind::ReplayedAssistant {
                harness: "claude".into(),
                text: "Prior **answer**".into(),
                tools,
                footer: "claude-opus-5-5 · 3 tools".into(),
            },
            EntryKind::ContextBoundary {
                session_label: "claude/abc123".into(),
                turns: 2,
                tools: 3,
                source_bytes: 64_000,
                mode_label: "sealed handoff".into(),
                target_label: "codex (cli) · gpt-5".into(),
                wire_summary: "sealed handoff sha256:deadbeef · 120 chars wire".into(),
                packet_hash: Some("deadbeef".into()),
                mark_state: Some("Pending".into()),
                handle_count: 1,
                wire_payload_chars: 120,
                handoff_verbatim: Some("Prior question".into()),
                file_path: "/tmp/claude-abc123.jsonl".into(),
                is_native: false,
                delivered: false,
            },
        ];

        let flatten = |lines: &[Line<'static>]| -> String {
            lines
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };

        // Full conversation view renders user, assistant markdown, folded tools + error pill,
        // metadata footer, and the sleek context boundary seam.
        let mut full_folded = Vec::new();
        for e in &entries {
            render_entry(&mut full_folded, e, &p, false, HistoryViewMode::Full);
        }
        let flat_full = flatten(&full_folded);
        assert!(flat_full.contains("Prior question"));
        assert!(flat_full.contains("◈"));
        assert!(flat_full.contains("Prior answer"));
        assert!(flat_full.contains("3 tools"));
        assert!(flat_full.contains("Bash"));
        assert!(flat_full.contains("resumed claude/abc123"));
        assert!(flat_full.contains("Ctrl+T"));

        // Expanding tools (Ctrl+O) expands replayed tool pills too.
        let mut full_expanded = Vec::new();
        for e in &entries {
            render_entry(&mut full_expanded, e, &p, true, HistoryViewMode::Full);
        }
        assert!(full_expanded.len() > full_folded.len());
        assert!(flatten(&full_expanded).contains("morpheus-runtime/src/sessions.rs"));

        // Agent Context view hides replayed turns completely (0 lines each) and
        // expands the boundary into the exact wire context card.
        let mut agent_lines = Vec::new();
        for (idx, e) in entries.iter().enumerate() {
            let mut per_entry = Vec::new();
            render_entry(&mut per_entry, e, &p, false, HistoryViewMode::AgentContext);
            if idx < 2 {
                assert!(per_entry.is_empty(), "replayed turns hidden in AgentContext view");
            }
            agent_lines.extend(per_entry);
        }
        let flat_agent = flatten(&agent_lines);
        assert!(flat_agent.contains("AGENT WIRE CONTEXT"));
        assert!(flat_agent.contains("sha256:deadbeef"));
        assert!(flat_agent.contains("Prior question"));
        assert!(!flat_agent.contains("Prior answer"));

        // Explicit context dumps (naked switch, branch, /compact) now carry the
        // replayed turns; ordinary prompts still do not.
        let (dump, _turns) = build_full_context_dump_from_entries(&entries, "agy", "claude")
            .expect("replayed turns carry into explicit context dumps");
        assert!(dump.contains("Prior question"));
        assert!(dump.contains("Prior **answer**"));
        let (compact, turns, _) = build_compacted_context(&entries, "agy", "")
            .expect("replayed turns are compactable");
        assert!(turns >= 2);
        assert!(compact.contains("Prior question"));
    }

    #[test]
    fn wrapped_line_count_matches_ratatui_paragraph_including_long_urls() {
        let cases = [
            ("", 10),
            ("short", 10),
            ("abcdefghij", 10),
            ("abcdefghijk", 10),
            ("hello world again", 8),
            ("hello world", 5),
            ("aaaa bbbb ccccc", 8),
            (
                "  - Terminal mouse capture ([tui.rs](file:///home/user/Documents/morpheus/morpheus-cli/src/tui.rs#L446-L468), [tui.rs](file:///home/user/Documents/morpheus/morpheus-cli/src/tui.rs#L7485-L7535)): enabled EnableMouseCapture on TUI entry.",
                80,
            ),
            ("emoji 🚀 wrap boundary test", 11),
        ];
        for (text, width) in cases {
            let single = vec![Line::from(text)];
            let expected = Paragraph::new(single.clone())
                .wrap(Wrap { trim: false })
                .line_count(width as u16);
            assert_eq!(
                wrapped_line_count(&single, width as u16),
                expected,
                "mismatch for {text:?} at width {width}"
            );
            let mid = text
                .char_indices()
                .nth(text.chars().count() / 2)
                .map(|(i, _)| i)
                .unwrap_or(0);
            let split = vec![Line::from(vec![
                Span::raw(&text[..mid]),
                Span::raw(&text[mid..]),
            ])];
            let expected_split = Paragraph::new(split.clone())
                .wrap(Wrap { trim: false })
                .line_count(width as u16);
            assert_eq!(
                wrapped_line_count(&split, width as u16),
                expected_split,
                "multi-span mismatch for {text:?} at width {width}"
            );
        }
    }

    #[test]
    fn extract_cli_live_events_handles_claude_stream_events_and_pi_thoughts() {
        let claude_think = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"planning"}}}"#;
        let evs = extract_cli_live_events(claude_think);
        assert!(matches!(evs.as_slice(), [WorkerMsg::ThoughtChunk(t)] if t == "planning"));

        let claude_tool = r#"{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"tool_use","name":"Read"}}}"#;
        let evs = extract_cli_live_events(claude_tool);
        assert!(matches!(evs.as_slice(), [WorkerMsg::ToolStart { tool, .. }] if tool == "Read"));

        let pi_think = r#"{"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","delta":"checking"}}"#;
        let evs = extract_cli_live_events(pi_think);
        assert!(matches!(evs.as_slice(), [WorkerMsg::ThoughtChunk(t)] if t == "checking"));
    }

    #[test]
    fn wrap_thought_tail_shows_newest_streaming_words_not_frozen_prefix() {
        let long_paragraph = "Initial setup text that should scroll away once newer reasoning tokens arrive at the live streaming tail of the paragraph right now.";
        let lines = wrap_thought_tail(long_paragraph, 28, 3);
        assert_eq!(lines.len(), 3);
        let joined = lines.join(" ");
        assert!(
            joined.contains("right now."),
            "must show the live streaming tail, got: {joined:?}"
        );
        assert!(
            !joined.contains("Initial setup"),
            "must scroll past frozen prefix, got: {joined:?}"
        );

        // Activity wave cycles cleanly across all frames.
        let frames: Vec<&str> = (0..8).map(render_activity_wave).collect();
        assert_eq!(frames.len(), 8);
        assert_ne!(frames[0], frames[4]);
    }

    #[test]
    fn transcript_bottom_message_and_footer_are_never_hidden_behind_composer() {
        use ratatui::backend::TestBackend;

        let p = TuiPalette::morpheus();
        // Build a long transcript with multi-line URLs, bullets, and a brand-new user message
        // at the bottom, then render into a small 80x16 viewport.
        let entries = vec![
            EntryKind::Assistant {
                harness: "agy".into(),
                text: concat!(
                    "- Terminal mouse capture ([tui.rs](file:///home/user/Documents/morpheus/morpheus-cli/src/tui.rs#L446-L468), ",
                    "[tui.rs](file:///home/user/Documents/morpheus/morpheus-cli/src/tui.rs#L7485-L7535)): enabled EnableMouseCapture on TUI entry.\n",
                    "- Smooth coalesced scrolling ([tui.rs](file:///home/user/Documents/morpheus/morpheus-cli/src/tui.rs#L4677-L4752)): added handle_mouse.\n",
                    "  - Main transcript scrolls 3 lines per wheel tick and re-engages auto_scroll at bottom.\n",
                    "  - Also scrolls selection in floating modals (/resume, /model, /tree, /settings).\n",
                    "  - Ignores pointer movement events so hovering causes zero unnecessary redraws.\n\n",
                    "Verified with cargo test --workspace (169/169 passing, zero warnings)."
                ).into(),
                tools: Vec::new(),
                footer: "ok · warm acp · 2.1s".into(),
            },
            EntryKind::User {
                text: "MY_BRAND_NEW_SENT_MESSAGE".into(),
            },
        ];

        let mut rendered_entries = Vec::new();
        let mut heights = Vec::new();
        let width: u16 = 76;
        let viewport_h: u16 = 12;
        let mut history_rows = 0usize;
        for e in &entries {
            let mut r = Vec::new();
            render_entry(&mut r, e, &p, false, HistoryViewMode::Full);
            let h = wrapped_line_count(&r, width).saturating_add(1);
            history_rows += h;
            heights.push((width, h));
            rendered_entries.push(r);
        }

        let live_lines = vec![Line::from("●•··· thinking  0.1s")];
        let live_rows = wrapped_line_count(&live_lines, width);
        let total_lines = history_rows + live_rows;
        assert!(total_lines > viewport_h as usize);

        let max_scroll = total_lines.saturating_sub(viewport_h as usize);
        let view_start = max_scroll;
        let view_end = view_start + viewport_h as usize;

        let mut lines = Vec::new();
        let mut row_cursor = 0usize;
        let mut started = false;
        for (rendered, &(_, entry_h)) in rendered_entries.iter().zip(heights.iter()) {
            let entry_end = row_cursor + entry_h;
            if !started && entry_end <= view_start {
                row_cursor = entry_end;
                continue;
            }
            if row_cursor >= view_end {
                break;
            }
            started = true;
            lines.extend(rendered.iter().cloned());
            lines.push(Line::default());
            row_cursor = entry_end;
        }
        if history_rows < view_end {
            lines.extend(live_lines);
        }

        let para = Paragraph::new(lines).wrap(Wrap { trim: false });
        let local_scroll = para
            .line_count(width)
            .saturating_sub(viewport_h as usize) as u16;

        let backend = TestBackend::new(width, viewport_h);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|frame| {
            let area = frame.area();
            frame.render_widget(para.scroll((local_scroll, 0)), area);
        })
        .unwrap();

        let buf = term.backend().buffer();
        let mut screen = String::new();
        for y in 0..viewport_h {
            for x in 0..width {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        assert!(
            screen.contains("ok · warm acp · 2.1s"),
            "assistant footer must be visible, screen:\n{screen}"
        );
        assert!(
            screen.contains("MY_BRAND_NEW_SENT_MESSAGE"),
            "just-sent user message must be visible, screen:\n{screen}"
        );
        assert!(
            screen.contains("thinking  0.1s"),
            "live status row must be visible at bottom, screen:\n{screen}"
        );
    }

    #[test]
    fn title_page_scrolls_away_with_the_conversation_instead_of_pinning() {
        use ratatui::backend::TestBackend;

        let p = TuiPalette::morpheus();
        let width: u16 = 76;
        let viewport_h: usize = 12;

        let hero = welcome_lines("free", 1.25, width, 60, &p);
        let hero_rows = wrapped_line_count(&hero, width);
        assert!(
            hero_rows > viewport_h,
            "the title page should own the initial viewport"
        );

        let mut rendered_entries = Vec::new();
        let mut heights = Vec::new();
        let mut history_rows = 0usize;
        for i in 0..4 {
            let mut rendered = Vec::new();
            render_entry(
                &mut rendered,
                &EntryKind::User {
                    text: format!("message number {i}"),
                },
                &p,
                false,
                HistoryViewMode::Full,
            );
            let h = wrapped_line_count(&rendered, width).saturating_add(1);
            history_rows += h;
            heights.push((width, h));
            rendered_entries.push(rendered);
        }

        let total_lines = hero_rows + history_rows;
        let max_scroll = total_lines.saturating_sub(viewport_h);

        let render = |view_start: usize| -> String {
            let (lines, skipped_rows) = compose_transcript_view(
                &hero,
                hero_rows,
                &rendered_entries,
                &heights,
                history_rows,
                Vec::new(),
                view_start,
                viewport_h,
            );
            let para = Paragraph::new(lines).wrap(Wrap { trim: false });
            let local_scroll = view_start.saturating_sub(skipped_rows) as u16;
            let backend = TestBackend::new(width, viewport_h as u16);
            let mut term = Terminal::new(backend).unwrap();
            term.draw(|f| {
                let area = f.area();
                f.render_widget(para.scroll((local_scroll, 0)), area);
            })
            .unwrap();

            let buf = term.backend().buffer();
            let mut screen = String::new();
            for y in 0..viewport_h as u16 {
                for x in 0..width {
                    screen.push_str(buf[(x, y)].symbol());
                }
                screen.push('\n');
            }
            screen
        };

        let has_braille = |s: &str| s.chars().any(|c| ('\u{2800}'..='\u{28ff}').contains(&c));

        let top = render(0);
        assert!(
            has_braille(&top),
            "pentachoron must be visible at the top of the scrollback:\n{top}"
        );

        let bottom = render(max_scroll);
        assert!(
            !has_braille(&bottom),
            "the title page must scroll away instead of pinning over the conversation:\n{bottom}"
        );
        assert!(
            bottom.contains("message number 3"),
            "latest turn must be visible at the bottom:\n{bottom}"
        );
    }

    #[test]
    fn pentachoron_row_budget_matches_emblem_and_off_frame_cull() {
        let p = TuiPalette::morpheus();
        let width: u16 = 76;
        for height in [14u16, 20, 30, 40, 60] {
            let emblem = render_3d_morpheus_emblem(1.25, width, height, &p);
            assert_eq!(
                emblem.len(),
                welcome_emblem_rows(height),
                "emblem row budget must match the rendered braille block at height {height}"
            );
        }

        // Once the title page is scrolled fully above the fold, draw_transcript
        // passes an empty hero slice: the row budget still culls its space, but
        // no pentachoron lines are built or drawn.
        let hero_rows = welcome_block_rows("free", width, 40, &p);
        let emblem_rows = welcome_emblem_rows(40);
        assert!(emblem_rows < hero_rows);

        let mut rendered = Vec::new();
        render_entry(
            &mut rendered,
            &EntryKind::User {
                text: "below the fold".into(),
            },
            &p,
            false,
            HistoryViewMode::Full,
        );
        let entry_h = wrapped_line_count(&rendered, width).saturating_add(1);
        let (lines, skipped_rows) = compose_transcript_view(
            &[],
            hero_rows,
            std::slice::from_ref(&rendered),
            &[(width, entry_h)],
            entry_h,
            Vec::new(),
            hero_rows,
            12,
        );
        assert_eq!(
            skipped_rows, hero_rows,
            "the title page rows must still be skipped while culled"
        );
        let has_braille = |s: &str| s.chars().any(|c| ('\u{2800}'..='\u{28ff}').contains(&c));
        assert!(
            !lines.iter().any(|line| {
                line.spans
                    .iter()
                    .any(|span| has_braille(span.content.as_ref()))
            }),
            "an off-frame title page must not render any pentachoron rows"
        );
        assert!(
            lines.iter().any(|line| {
                line.spans
                    .iter()
                    .any(|span| span.content.contains("below the fold"))
            }),
            "the transcript must still render below the culled title page"
        );
    }

    #[test]
    fn pentachoron_projection_skipped_while_wordmark_tail_stays_in_frame() {
        let p = TuiPalette::morpheus();
        let width: u16 = 76;
        let height: u16 = 40;
        let emblem_rows = welcome_emblem_rows(height);
        let hero_rows = welcome_block_rows("free", width, height, &p);
        assert!(emblem_rows < hero_rows, "the tail lives below the emblem");

        let full = welcome_lines("free", 1.25, width, height, &p);
        let culled = welcome_lines_culled("free", 1.25, width, height, &p, false);
        let mut full_page = full.clone();
        full_page.push(Line::default());
        let mut culled_page = culled.clone();
        culled_page.push(Line::default());

        // Same geometry, so scroll offsets do not shift when the emblem is
        // skipped...
        assert_eq!(full.len(), culled.len());
        assert_eq!(
            wrapped_line_count(&full_page, width),
            hero_rows,
            "the cached title-page height must match the projected page"
        );
        assert_eq!(
            wrapped_line_count(&culled_page, width),
            hero_rows,
            "the culled placeholder rows must preserve the scroll height"
        );

        let has_braille = |lines: &[Line<'static>]| {
            lines.iter().any(|line| {
                line.spans.iter().any(|span| {
                    span.content
                        .chars()
                        .any(|c| ('\u{2800}'..='\u{28ff}').contains(&c))
                })
            })
        };
        assert!(has_braille(&full), "the emblem is in frame at scroll 0");
        assert!(
            !has_braille(&culled),
            "scrolling the emblem above the fold must skip the 4D projection"
        );
        assert!(
            culled.iter().any(|line| line
                .spans
                .iter()
                .any(|span| span.content.contains("P A R E T O"))),
            "the wordmark tail must survive while the emblem is culled"
        );
    }

    #[test]
    fn resume_and_model_picker_cursors_edit_and_click_accurately() {
        let mut rp = ResumePicker::open("hello world".into());
        assert_eq!(rp.cursor, 11);
        rp.move_left();
        rp.move_left();
        rp.insert_char('X', &[]);
        assert_eq!(rp.query, "hello worXld");
        rp.move_home();
        rp.insert_str("pi/ ", &[]);
        assert_eq!(rp.query, "pi/ hello worXld");
        rp.set_cursor_col(4);
        rp.delete_forward(&[]);
        assert_eq!(rp.query, "pi/ ello worXld");
        rp.move_end();
        rp.delete_word_back(&[]);
        assert_eq!(rp.query, "pi/ ello ");
        rp.kill_to_start(&[]);
        assert_eq!(rp.query, "");
        assert_eq!(rp.cursor, 0);

        let mut mp = ModelPicker {
            all: Vec::new(),
            harnesses: vec!["agy".into(), "claude".into()],
            harness_filter: None,
            query: "gemini".into(),
            cursor: 6,
            selected: 0,
            target_slot: None,
            filter_cache: std::cell::RefCell::new(None),
        };
        mp.set_cursor_col(3);
        mp.insert_char('-');
        assert_eq!(mp.query, "gem-ini");
        mp.backspace();
        assert_eq!(mp.query, "gemini");
    }

    fn model_choice(
        harness: &str,
        id: &str,
        display_name: Option<&str>,
        available: bool,
    ) -> ModelChoice {
        ModelChoice {
            harness: harness.into(),
            adapter_tier: AdapterTier::WireOverlay,
            model_id: id.into(),
            provider: None,
            tier: ModelTier::Frontier,
            source: "test".into(),
            display_name: display_name.map(str::to_string),
            available,
            note: (!available).then(|| "needs TEST_API_KEY".into()),
        }
    }

    #[test]
    fn model_picker_orders_usable_models_first_and_searches_display_names() {
        let mut picker = ModelPicker {
            all: vec![
                model_choice("morpheus", "no-key", Some("No Key"), false),
                model_choice("claude", "claude-opus-5-5", Some("Opus 5.5"), true),
            ],
            harnesses: vec!["morpheus".into(), "claude".into()],
            harness_filter: None,
            query: String::new(),
            cursor: 0,
            selected: 0,
            target_slot: None,
            filter_cache: std::cell::RefCell::new(None),
        };
        let ordered = picker.filtered();
        assert_eq!(ordered[0].model_id, "claude-opus-5-5");
        assert_eq!(ordered[1].model_id, "no-key");

        picker.query = "5.5".into();
        let searched = picker.filtered();
        assert!(searched.iter().any(|choice| choice.model_id == "claude-opus-5-5"));
    }

    #[test]
    fn prompt_history_persists_multiline_dedups_and_cycles_smoothly() {
        let tmp = std::env::temp_dir().join(format!("morpheus-hist-test-{}", new_req_id()));
        let path = tmp.join("history.jsonl");
        append_prompt_history_to(&path, "first prompt");
        append_prompt_history_to(&path, "line one\nline two\nline three");
        append_prompt_history_to(&path, "line one\nline two\nline three");
        append_prompt_history_to(&path, "latest prompt");

        let loaded = load_prompt_history_from(&path);
        assert_eq!(
            loaded,
            vec![
                "first prompt".to_string(),
                "line one\nline two\nline three".to_string(),
                "latest prompt".to_string(),
            ]
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn auth_parsers_and_login_commands_cover_all_harnesses() {
        // agy signed-in with Gemini 0% exhausted and Claude/GPT 45%
        let agy_json = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"weekly","remaining_fraction":0,"reset_time":"2026-12-12T21:51:28Z"}]},{"name":"Claude and GPT models","buckets":[{"window":"weekly","remaining_fraction":0.45,"reset_time":"2026-12-12T19:00:23Z"}]}]}}}"#;
        let (status, account, _detail, buckets) = parse_agy_usage_json(agy_json, "", true);
        assert_eq!(status, AuthStatusKind::QuotaExhausted);
        assert!(account.contains("Gemini 0%"));
        assert!(account.contains("Claude/GPT 45%"));
        assert!(agy_model_bucket_exhausted(&buckets, "gemini-4-neon").is_some());
        assert!(agy_model_bucket_exhausted(&buckets, "claude-opus-5-5").is_none());

        // agy signed-out
        let (so_status, _, _, so_buckets) = parse_agy_usage_json(
            "",
            "Error: Please sign in to view account usage.",
            false,
        );
        assert_eq!(so_status, AuthStatusKind::SignedOut);
        assert!(so_buckets.is_empty());

        // claude JSON
        let (cs, ca, _) = parse_claude_auth_status(
            r#"{"loggedIn":true,"authMethod":"claude.ai","email":"dev@example.com"}"#,
            true,
        );
        assert_eq!(cs, AuthStatusKind::SignedIn);
        assert_eq!(ca, "dev@example.com");

        // codex status
        let (xs, xa, _) = parse_codex_login_status("Logged in using ChatGPT\n", "", true);
        assert_eq!(xs, AuthStatusKind::SignedIn);
        assert!(xa.contains("ChatGPT"));

        // pi keys only (never exposes tokens)
        let pi_keys = parse_pi_auth_providers(
            r#"{"openrouter":{"apiKey":"secret"},"openai-codex":{"token":"secret"}}"#,
        );
        assert_eq!(pi_keys, vec!["openai-codex", "openrouter"]);

        // opencode list
        let (os, oa, od) = parse_opencode_auth_list(
            "DeepSeek        API key    stored\nGitHub Copilot  OAuth      stored\n",
            true,
        );
        assert_eq!(os, AuthStatusKind::SignedIn);
        assert_eq!(oa, "2 connected");
        assert!(od.contains("DeepSeek"));

        // login commands use the verified CLI subcommands
        assert_eq!(
            login_command_for_harness("claude", None),
            Some(("claude".into(), vec!["auth".into(), "login".into()]))
        );
        assert_eq!(
            login_command_for_harness("agy", None),
            Some(("agy".into(), vec!["acp".into(), "--login".into()]))
        );
        assert_eq!(
            login_command_for_harness("pi", Some("openai-codex")),
            Some((
                "pi".into(),
                vec!["auth".into(), "login".into(), "openai-codex".into()]
            ))
        );
        assert_eq!(
            login_command_for_harness("codex", None),
            Some(("codex".into(), vec!["login".into()]))
        );
    }

    #[test]
    fn finished_turn_never_terminates_or_retires_a_replacement_turn() {
        // The warm ACP child is shared across turns. A cancel watchdog armed
        // for turn 1 must not terminate it once turn 1 has finished and a
        // replacement turn has taken over the session (force-send).
        let finished = TurnToken::new(1);
        finished.finish();
        assert!(finished.is_done(), "finished turns suppress the watchdog");

        let replacement = TurnToken::new(2);
        assert!(!replacement.is_done(), "a live turn keeps its watchdog armed");

        // Turn 1's cleanup only retires its own registration.
        let mut active = Some(replacement.clone());
        if active.as_ref().is_some_and(|t| t.id == finished.id) {
            active = None;
        }
        assert_eq!(
            active.map(|t| t.id),
            Some(2),
            "stale cleanup must not clear the replacement turn's cancel handle"
        );

        // Cancellation is scoped to the interrupted turn.
        finished.mark_cancelled();
        assert!(finished.was_cancelled());
        assert!(!replacement.was_cancelled());
    }

    #[test]
    fn anim_clock_keeps_the_grid_but_drops_missed_frames() {
        let interval = EMBLEM_FRAME_INTERVAL;
        let t0 = Instant::now();

        // On time, and mildly late (normal timer skew): stay on the fixed grid
        // so the cadence never stretches.
        assert_eq!(
            advance_anim_clock(t0, interval, t0 + interval),
            t0 + interval
        );
        assert_eq!(
            advance_anim_clock(t0, interval, t0 + interval + Duration::from_millis(2)),
            t0 + interval
        );

        // A stall that missed a whole frame must not schedule a catch-up frame
        // almost immediately (that reads as a stutter-burst): resync to now.
        let stalled_until = t0 + Duration::from_millis(45);
        assert_eq!(
            advance_anim_clock(t0, interval, stalled_until),
            stalled_until
        );
    }

    #[test]
    fn sync_frame_writer_flushes_entire_frame_in_one_atomic_write() {
        struct CountingWriter {
            writes: usize,
            bytes: Vec<u8>,
        }
        impl Write for CountingWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut writer = SyncFrameWriter::new(CountingWriter {
            writes: 0,
            bytes: Vec::new(),
        });
        for _ in 0..50 {
            writer.write_all(b"cell-escape-seq").unwrap();
        }
        assert_eq!(writer.inner.writes, 0, "writes must stay buffered until flush");
        writer.flush().unwrap();
        assert_eq!(
            writer.inner.writes, 1,
            "entire synchronized frame must emit in one single write()"
        );
        let out = String::from_utf8_lossy(&writer.inner.bytes);
        assert!(out.starts_with("\x1b[?2026h"), "must start with BeginSynchronizedUpdate");
        assert!(out.ends_with("\x1b[?2026l"), "must end with EndSynchronizedUpdate");
    }

    #[test]
    fn pentachoron_emblem_coalesces_spans_and_elides_blank_rows() {
        let p = TuiPalette::morpheus();
        let emblem = render_3d_morpheus_emblem(1.25, 80, 40, &p);
        assert_eq!(emblem.len(), welcome_emblem_rows(40));
        let total_spans: usize = emblem.iter().map(|l| l.spans.len()).sum();
        assert!(
            total_spans < 350,
            "coalesced emblem must emit far fewer spans than 76*28=2128, got {total_spans}"
        );
        assert!(
            emblem.iter().any(|l| l.spans.is_empty()),
            "completely blank rows should emit zero-span Line::default()"
        );
    }

    #[test]
    fn prev_word_boundary_is_utf8_safe_on_multibyte_whitespace() {
        let s = "hello\u{00a0}world";
        let cut = prev_word_boundary(s);
        assert!(s.is_char_boundary(cut));
        assert_eq!(&s[cut..], "world");

        let s2 = "alpha\u{3000}beta";
        let cut2 = prev_word_boundary(s2);
        assert!(s2.is_char_boundary(cut2));
        assert_eq!(&s2[cut2..], "beta");
    }


    #[test]
    fn grapheme_widths_collapse_joined_emoji_and_keycaps() {
        assert_eq!(str_display_width("👨‍👩‍👧‍👦"), 2);
        assert_eq!(str_display_width("👍🏽"), 2);
        assert_eq!(str_display_width("🇺🇸"), 2);
        assert_eq!(str_display_width("1️⃣"), 2);
        assert_eq!(str_display_width("👨‍👩‍👧‍👦x"), 3);

        let family = "👨‍👩‍👧‍👦";
        assert_eq!(display_col_to_byte(&format!("{family}x"), 2), family.len());
        let lines = layout_input(&format!("{family}x"), 2);
        assert_eq!(lines.len(), 2, "family occupies one 2-col cell, x wraps");
        assert_eq!(lines[0].text, family);
    }
    #[test]
    fn wrapped_line_count_matches_ratatui_for_whitespace_only_lines() {
        for raw in ["", "   ", "          ", "  hello  ", "a\tb"] {
            let line = vec![Line::from(raw)];
            let expected = Paragraph::new(line.clone())
                .wrap(Wrap { trim: false })
                .line_count(10);
            assert_eq!(
                wrapped_line_count(&line, 10),
                expected,
                "mismatch for {raw:?}"
            );
        }
    }

    #[test]
    fn incremental_live_markdown_matches_full_render() {
        let p = TuiPalette::morpheus();
        let full = "# Heading\n\nSome **bold** and `code` text.\n- item 1\n- item 2\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n> quote line\ntrailing partial";

        let mut complete_lines = Vec::new();
        let mut parsed_bytes = 0usize;
        let mut in_code = false;
        let mut tail_line: Option<Line<'static>> = None;

        // Feed in small irregular chunks (including mid-line and multi-line chunks),
        // mirroring `update_live_markdown_cache`.
        let mut acc = String::new();
        for chunk in full.as_bytes().chunks(7) {
            acc.push_str(std::str::from_utf8(chunk).unwrap());
            let remainder = &acc[parsed_bytes..];
            let mut cursor = 0usize;
            while let Some(nl_rel) = remainder[cursor..].find('\n') {
                let line_end = cursor + nl_rel;
                let raw = remainder[cursor..line_end].trim_end_matches('\r');
                render_markdown_line(&mut complete_lines, &mut in_code, raw, &p);
                cursor = line_end + 1;
            }
            parsed_bytes += cursor;
            let tail = remainder[cursor..].trim_end_matches('\r');
            if tail.is_empty() {
                tail_line = None;
            } else {
                let mut tmp_in_code = in_code;
                let mut tmp_lines = Vec::with_capacity(1);
                render_markdown_line(&mut tmp_lines, &mut tmp_in_code, tail, &p);
                tail_line = tmp_lines.into_iter().next();
            }
        }
        if let Some(tail) = tail_line {
            complete_lines.push(tail);
        }

        let mut expected = Vec::new();
        render_markdown(&mut expected, full, &p);
        assert_eq!(complete_lines, expected);
    }

    #[test]
    fn orchestrator_team_slots_and_delegation_state_update_cleanly() {
        let mut team = OrchestratorTeam::default();
        assert_eq!(team.configured_count(), 0);
        assert!(!team.delegation_active());
        assert!(team.settings_summary().contains("defaults"));

        let sup = RoleBinding {
            harness: "agy".into(),
            model: "gemini-4-neon".into(),
            model_tier: "frontier".into(),
            provider: None,
        };
        team.set(TeamSlot::Supervisor, Some(sup));
        assert_eq!(team.configured_count(), 1);
        assert!(!team.delegation_active());
        assert!(team.settings_summary().contains("supervisor only"));

        let imp = RoleBinding {
            harness: "codex".into(),
            model: "gpt-5.4".into(),
            model_tier: "frontier".into(),
            provider: None,
        };
        team.set(TeamSlot::Implementer, Some(imp));
        assert_eq!(team.configured_count(), 2);
        assert!(team.delegation_active());
        assert!(team.settings_summary().contains("2/3"));

        team.set(TeamSlot::Implementer, None);
        assert_eq!(team.configured_count(), 1);
        assert!(!team.delegation_active());
    }

    #[test]
    fn dispatch_config_prefers_team_bindings_and_falls_back_to_profiles() {
        use morpheus_runtime::profiles::default_profiles;

        let profiles = default_profiles();
        let workspace =
            std::env::temp_dir().join(format!("morpheus-dispatch-config-{}", new_req_id()));
        std::fs::create_dir_all(&workspace).unwrap();
        let team = OrchestratorTeam {
            implementer: Some(RoleBinding {
                harness: "codex".into(),
                model: "gpt-5.4".into(),
                model_tier: "frontier".into(),
                provider: Some("openai".into()),
            }),
            ..Default::default()
        };

        let config = dispatch_config_for_team(
            &team,
            &profiles,
            "main",
            PermissionPosture::Ask,
            &workspace,
            None,
        );
        let implementer = config.implementer.as_ref().expect("implementer target");
        assert_eq!(implementer.harness, "codex");
        assert_eq!(implementer.model, "gpt-5.4");
        assert_eq!(implementer.provider.as_deref(), Some("openai"));

        let reviewer = config.reviewer.as_ref().expect("reviewer fallback");
        assert_eq!(reviewer.harness, "claude");
        assert_eq!(reviewer.model, "claude-opus-5-5");
        assert_eq!(config.tab, "main");
        assert_eq!(config.permission, Some(PermissionPosture::Ask));
        let _ = std::fs::remove_dir_all(&workspace);
    }





    #[test]
    fn raw_transcript_is_bounded_and_archives_into_one_marker() {
        let dir = std::env::temp_dir().join(format!("morpheus-transcript-bound-{}", new_req_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = App {
            dir: dir.clone(),
            tab: "main".into(),
            json: false,
            theme: theme::Theme::detect(true),
            tui_theme_name: None,
            permission: None,
        };
        let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
        let mut state =
            TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();
        for index in 0..(MAX_TRANSCRIPT_ENTRIES + 300) {
            state.push_entry(EntryKind::System {
                title: format!("note {index}"),
                body: "body".into(),
                tone: SystemTone::Accent,
            });
        }
        assert!(
            state.entries.len() <= MAX_TRANSCRIPT_ENTRIES,
            "in-memory history is bounded: {}",
            state.entries.len()
        );
        assert!(state.archived_turns > 0);
        assert_eq!(state.rendered_entries.len(), state.entries.len());
        assert_eq!(state.rendered_entry_heights.len(), state.entries.len());
        assert!(
            state.transcript_bytes <= COMPACT_TRANSCRIPT_BYTES + 512,
            "byte budget respected: {}",
            state.transcript_bytes
        );
        match &state.entries[0] {
            EntryKind::System { title, body, .. } => {
                assert_eq!(title, "history archived");
                assert!(body.contains("earlier turns released from memory"));
            }
            other => panic!("expected archive marker, got {other:?}"),
        }

        // A reader scrolled up is never compacted underneath.
        state.auto_scroll = false;
        let before = state.entries.len();
        for index in 0..100 {
            state.push_entry(EntryKind::System {
                title: format!("extra {index}"),
                body: "body".into(),
                tone: SystemTone::Accent,
            });
        }
        assert!(state.entries.len() > before);

        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn render_cache_keeps_the_tail_and_measures_evicted_entries() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let dir = std::env::temp_dir().join(format!("morpheus-render-cache-{}", new_req_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = App {
            dir: dir.clone(),
            tab: "main".into(),
            json: false,
            theme: theme::Theme::detect(true),
            tui_theme_name: None,
            permission: None,
        };
        let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
        let mut state =
            TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();
        for index in 0..260 {
            state.push_entry(EntryKind::System {
                title: format!("note {index}"),
                body: "body text".into(),
                tone: SystemTone::Accent,
            });
        }
        assert!(
            state.rendered_entries[0].is_none(),
            "old rendered lines are evicted from RAM"
        );
        assert!(
            state.rendered_entries[259].is_some(),
            "the recent tail stays rendered"
        );

        let backend = TestBackend::new(100, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| draw(frame, &mut state)).unwrap();
        let measured_width = state.rendered_entry_heights[0].0;
        assert!(measured_width > 0);
        assert!(state
            .rendered_entry_heights
            .iter()
            .all(|(w, _)| *w == measured_width));
        assert!(
            state.rendered_entry_heights[0].1 > 0,
            "evicted entries keep a measured scroll height"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn switch_handoff_queues_recent_turns_and_survives_a_retry() {
        let dir = std::env::temp_dir().join(format!("morpheus-switch-handoff-{}", new_req_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = App {
            dir: dir.clone(),
            tab: "main".into(),
            json: false,
            theme: theme::Theme::detect(true),
            tui_theme_name: None,
            permission: None,
        };
        let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
        let mut state =
            TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();
        state.entries.push(EntryKind::User {
            text: "fix the parser bug".into(),
        });
        state.entries.push(EntryKind::Assistant {
            harness: "reasonix".into(),
            text: "I found the tokenizer edge case.".into(),
            tools: Vec::new(),
            footer: String::new(),
        });
        // Simulate restored history: no last_prompt, but entries exist.
        state.last_prompt = None;

        let note = state.queue_switch_handoff(&engine, "reasonix", "claude");
        assert!(note.contains("verbatim msgs"), "note: {note}");
        let block = state
            .resumed_context
            .clone()
            .expect("switch queues a handoff block");
        assert!(block.contains("[MORPHEUS HANDOFF"));
        assert!(block.contains("fix the parser bug"));
        assert!(block.contains("tokenizer edge case"));
        assert!(block.contains("packet reference:"));

        // A dry-run/refused turn must put the block back for the next prompt.
        state.pending_handoff = state.resumed_context.take();
        assert!(state.resumed_context.is_none());
        state.restore_pending_handoff();
        assert!(state.resumed_context.is_some());

        // Resuming a different session clears every pending artifact.
        state.pending_handoff = state.resumed_context.take();
        state.last_prompt = Some("stale".into());
        state.reset_pending_session_context();
        assert!(state.resumed_context.is_none());
        assert!(state.pending_handoff.is_none());
        assert!(state.last_prompt.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }


    #[test]
    fn recalled_multiline_history_moves_between_lines_before_older_entries() {
        let dir = std::env::temp_dir().join(format!("morpheus-history-lines-{}", new_req_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = App {
            dir: dir.clone(),
            tab: "main".into(),
            json: false,
            theme: theme::Theme::detect(true),
            tui_theme_name: None,
            permission: None,
        };
        let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
        let mut state =
            TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();
        state.composer_wrap_width = 40;
        state.history = vec!["older".into(), "one\ntwo".into()];

        state.history_up();
        assert_eq!(state.input, "one\ntwo");
        state.move_up();
        assert_eq!(state.input, "one\ntwo", "Up stays inside the recalled entry");
        assert!(state.cursor < state.input.len());
        state.move_up();
        assert_eq!(state.input, "older", "Up at the first line browses history");

        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn slash_arguments_submit_and_help_lists_keys() {
        let dir = std::env::temp_dir().join(format!("morpheus-slash-args-{}", new_req_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = App {
            dir: dir.clone(),
            tab: "main".into(),
            json: false,
            theme: theme::Theme::detect(true),
            tui_theme_name: None,
            permission: None,
        };
        let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
        let mut state =
            TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();

        state.input = "/model opus".into();
        state.cursor = state.input.len();
        handle_key(&mut state, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let picker = state.model_picker.as_ref().expect("model picker opens");
        assert_eq!(picker.query, "opus", "arguments reach the picker query");

        state.model_picker = None;
        state.input.clear();
        state.handle_slash("help");
        let help = state
            .entries
            .iter()
            .rev()
            .find_map(|entry| match entry {
                EntryKind::System { title, body, .. } if title == "commands & keys" => {
                    Some(body.clone())
                }
                _ => None,
            })
            .expect("help entry");
        assert!(help.contains("KEYS"));
        assert!(help.contains("Ctrl+G team"));

        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn composer_ignores_unbound_chords_and_preserves_a_normal_draft_on_esc() {
        let dir = std::env::temp_dir().join(format!("morpheus-input-{}", new_req_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = App {
            dir: dir.clone(),
            tab: "main".into(),
            json: false,
            theme: theme::Theme::detect(true),
            tui_theme_name: None,
            permission: None,
        };
        let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
        let mut state =
            TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();

        // Unbound Ctrl/Alt chords must not type their letter into the composer.
        state.input.clear();
        state.cursor = 0;
        handle_key(&mut state, KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        handle_key(&mut state, KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT));
        assert_eq!(state.input, "");
        handle_key(&mut state, KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert_eq!(state.input, "x");

        // Ctrl+Backspace / Ctrl+Delete remove words.
        state.input = "alpha beta gamma".into();
        state.cursor = 6;
        handle_key(&mut state, KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL));
        assert_eq!(state.input, "alpha gamma");
        state.cursor = 6;
        handle_key(&mut state, KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL));
        assert_eq!(state.input, "gamma");

        // Esc preserves a real draft but still dismisses a slash palette.
        state.input = "please refactor the parser".into();
        state.cursor = state.input.len();
        state.role_toast = None;
        handle_key(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(state.input, "please refactor the parser");
        state.input = "/mod".into();
        state.cursor = 4;
        handle_key(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(state.input.is_empty());

        // Tabs are inserted as spaces so the display matches what is sent.
        state.input.clear();
        state.cursor = 0;
        state.insert_char('\t');
        assert_eq!(state.input, "    ");

        // A single Ctrl+C with a draft warns instead of quitting.
        state.input = "unsent work".into();
        state.cursor = state.input.len();
        state.should_quit = false;
        handle_key(&mut state, KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!state.should_quit);
        assert_eq!(state.input, "unsent work");
        handle_key(&mut state, KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(state.should_quit);

        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn orchestrator_role_integrates_team_strip_modal_shortcuts_and_role_cmd() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let dir = std::env::temp_dir().join(format!("morpheus-orch-ux-{}", new_req_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = App {
            dir: dir.clone(),
            tab: "main".into(),
            json: false,
            theme: theme::Theme::detect(true),
            tui_theme_name: None,
            permission: None,
        };
        let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
        let mut state =
            TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();
        state.orchestrator_team = OrchestratorTeam::default();
        state.role_models.remove("orchestrator");

        // 1. Ctrl+G opens TeamModal; 1/2/3/Tab navigate slots; Ctrl+G toggles it closed.
        handle_key(&mut state, KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(state.team_modal.is_some());
        assert_eq!(state.team_modal.as_ref().unwrap().selected, 0);
        handle_key(&mut state, KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
        assert_eq!(state.team_modal.as_ref().unwrap().selected, 2);
        handle_key(&mut state, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(state.team_modal.as_ref().unwrap().selected, 0);
        handle_key(&mut state, KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
        assert_eq!(state.team_modal.as_ref().unwrap().selected, 1);
        handle_key(&mut state, KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL));
        assert!(state.team_modal.is_none());

        // 2. Tab cycling from free -> orchestrator does NOT trap the user in a modal,
        // clears role_toast so the persistent team strip shows immediately, and lets
        // another Tab move cleanly to implementer.
        assert_eq!(state.role, "free");
        handle_key(&mut state, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(state.role, "orchestrator");
        assert_eq!(
            state.harness, "morpheus",
            "orchestrator must fall back to the profile's built-in harness"
        );
        assert!(state.team_modal.is_none());
        assert!(state.role_toast.is_none());

        // 3. Drawing while in orchestrator renders the clickable persistent team strip
        // with per-slot hit targets; clicking the reviewer chip opens TeamModal on Reviewer.
        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| draw(frame, &mut state))
            .expect("render orchestrator frame");
        let rev_rect = state
            .hit_map
            .orchestrator_strip_slots
            .iter()
            .find_map(|(r, slot)| (*slot == Some(TeamSlot::Reviewer)).then_some(*r))
            .expect("orchestrator strip must expose clickable reviewer slot");
        let click = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: rev_rect.x,
            row: rev_rect.y,
            modifiers: KeyModifiers::NONE,
        };
        assert!(handle_mouse(&mut state, click));
        assert_eq!(
            state.team_modal.as_ref().map(|m| m.selected),
            Some(TeamSlot::Reviewer.index())
        );
        handle_key(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(state.team_modal.is_none());

        // Second Tab continues past orchestrator to implementer cleanly.
        handle_key(&mut state, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(state.role, "implementer");

        // 4. Explicit `/role orchestrator` with unset team auto-opens TeamModal.
        state.handle_slash("role orchestrator");
        assert_eq!(state.role, "orchestrator");
        assert!(
            state.team_modal.is_some(),
            "/role orchestrator with solo/unset team should open TeamModal immediately"
        );
        state.team_modal = None;

        // Once delegation is configured, `/role orchestrator` does not pop the modal.
        state.role = "free".into();
        state.orchestrator_team.implementer = Some(RoleBinding {
            harness: "reasonix".into(),
            model: "deepseek-flash".into(),
            model_tier: "frontier".into(),
            provider: None,
        });
        state.handle_slash("role orchestrator");
        assert_eq!(state.role, "orchestrator");
        assert!(state.team_modal.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_index_refresh_discovers_newly_created_morpheus_tab() {
        let dir = std::env::temp_dir().join(format!("morpheus-idx-refresh-{}", new_req_id()));
        let logs = dir.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let host = "testhost";

        let main_ledger = logs.join(format!("{host}-main.jsonl"));
        std::fs::write(
            &main_ledger,
            "{\"seq\":1,\"recorded_at_unix_ms\":1000,\"kind\":\"RequestShaped\",\"request_id\":\"req_1\",\"harness\":\"agy\"}\n",
        )
        .unwrap();

        let mut index = SessionIndex::start(&dir, host);
        let deadline = Instant::now() + Duration::from_secs(30);
        while index.scanning && Instant::now() < deadline {
            index.poll(true);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            index
                .sessions
                .iter()
                .any(|s| s.source == SessionSource::MorpheusTab && s.id == "main"),
            "initial scan should discover main tab"
        );

        let new_ledger = logs.join(format!("{host}-tab-fresh.jsonl"));
        std::fs::write(
            &new_ledger,
            "{\"seq\":1,\"recorded_at_unix_ms\":2000,\"kind\":\"RequestShaped\",\"request_id\":\"req_2\",\"harness\":\"agy\"}\n",
        )
        .unwrap();

        index.refresh(&dir, host);
        let deadline = Instant::now() + Duration::from_secs(30);
        while index.scanning && Instant::now() < deadline {
            index.poll(true);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            index
                .sessions
                .iter()
                .any(|s| s.source == SessionSource::MorpheusTab && s.id == "tab-fresh"),
            "refresh() must discover tabs created after startup without restarting Morpheus"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handoff_messages_keep_last_five_turns_including_replayed_history() {
        let mut entries: Vec<EntryKind> = (0..7)
            .map(|i| {
                if i % 2 == 0 {
                    EntryKind::User {
                        text: format!("user {i}"),
                    }
                } else {
                    EntryKind::Assistant {
                        harness: "agy".into(),
                        text: format!("assistant {i}"),
                        tools: Vec::new(),
                        footer: String::new(),
                    }
                }
            })
            .collect();
        entries.push(EntryKind::ReplayedUser {
            text: "replayed question".into(),
            in_handoff: false,
        });
        entries.push(EntryKind::System {
            title: "note".into(),
            body: "system text is not a conversation turn".into(),
            tone: SystemTone::Accent,
        });

        let messages = handoff_messages_from_entries(&entries);
        let texts: Vec<&str> = messages.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "assistant 3",
                "user 4",
                "assistant 5",
                "user 6",
                "replayed question",
            ]
        );
        assert_eq!(messages.len(), 5, "system entries are skipped");
        assert_eq!(messages.last().unwrap().role, "user");
        assert_eq!(messages[0].role, "assistant (agy)");
        assert_eq!(messages[1].role, "user");
    }

    #[test]
    fn osc52_sequence_formats_plain_tmux_and_rejects_oversized() {
        let plain = osc52_sequence("hello", false).unwrap();
        assert_eq!(plain, "\x1b]52;c;aGVsbG8=\x07");

        let tmux = osc52_sequence("hello", true).unwrap();
        assert_eq!(tmux, "\x1bPtmux;\x1b\x1b]52;c;aGVsbG8=\x07\x1b\\");

        let huge = "a".repeat(MAX_OSC52_RAW_BYTES + 1);
        assert!(osc52_sequence(&huge, false).is_err());

        assert_eq!(clipboard_commands(false, true)[0].0, "pbcopy");
        assert_eq!(clipboard_commands(true, false)[0].0, "wl-copy");
        assert_eq!(clipboard_commands(false, false)[0].0, "xclip");
    }
}
