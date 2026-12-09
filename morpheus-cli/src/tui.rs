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
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use morpheus_core::{
    AdapterTier, BudgetMeterMode, EdgMode, FreehandMode, Grant, MarkState, ModelTier, PolicyAxes,
    ReceiptsMode, RefusalReason,
};
use morpheus_runtime::builtin_loop::{
    preview_builtin_turn, run_builtin_loop, BuiltinEvent, BuiltinLoopRequest, EventSink,
};
use morpheus_runtime::models::{default_model_for_harness, discover_models_for_harness};
use morpheus_runtime::profiles::{workspace_mask, RoleProfile};
use morpheus_runtime::providers::{provider_for, ProviderConfig};
use morpheus_runtime::sessions::{
    discover_resumable_sessions_streaming, resume_foreign_session, ResumableSession, SessionSource,
};
use morpheus_runtime::{
    adapter_for, detect_image_media_type, encode_base64, image_extension_for_mime, AcpEvent,
    AcpSession, ImagePart, MorpheusEngine, RowKind, RuntimeError, ShapeAccounting,
    HARNESS_REGISTRY, MAX_IMAGE_ATTACHMENT_BYTES,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const LIVE_TOOL_WINDOW: usize = 4;
const FOLD_TOOL_THRESHOLD: usize = 2;

const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/model", "[name|#]  fuzzy-find models across all harnesses"),
    ("/new", "[name]  start a fresh session / tab (clears context & warm ACP)"),
    ("/resume", "[query]  resume a Morpheus tab or foreign session (agy/pi/claude/codex/reasonix)"),
    ("/fork", "[name]  branch current conversation into a new tab"),
    ("/tree", "browse turns & saved branches; rewind or switch branches"),
    ("/compact", "[focus]  compact context & reset warm session to free tokens"),
    ("/copy", "copy last assistant reply to clipboard"),
    ("/image", "[path|clear]  attach an image file (or press Ctrl+V to paste from clipboard)"),
    ("/export", "[path]  export conversation transcript to Markdown"),
    ("/name", "<name>  rename the current session tab"),
    ("/settings", "interactive TUI settings editor"),
    ("/profile", "[name]  switch or create an isolated memory profile (remembered per dir)"),
    ("/team", "[supervisor|implementer|reviewer] [harness/model]  configure orchestrator team"),
    ("/skills", "[query]  list installed skills across all harnesses"),
    ("/login", "[harness]  run interactive harness auth without leaving Morpheus"),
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

// Real-time 30fps 4D Pentachoron (5-cell / hyperpyramid) renderer in Unicode Braille.
// Performs true 4D rotation (XW, YW, and XZ planes), projects 4D -> 3D -> 2D with
// perspective, adds gentle vertical bobbing, and shades edges + glowing vertex
// nodes by 4D depth (w + z) so the hyperpyramid turns inside-out hypnotically.
fn render_3d_morpheus_emblem(
    elapsed_secs: f64,
    max_width: u16,
    max_height: u16,
    p: &TuiPalette,
) -> Vec<Line<'static>> {
    let cols = (max_width.saturating_sub(6) as usize).clamp(36, 76);
    let rows = (max_height.saturating_sub(11) as usize).clamp(14, 28);
    let w = cols * 2;
    let h = rows * 4;

    // 4 depth layers per cell: far (muted), mid-violet (accent_alt), near (text), hyper-near (accent)
    let mut layer_far = vec![vec![0u8; cols]; rows];
    let mut layer_mid = vec![vec![0u8; cols]; rows];
    let mut layer_near = vec![vec![0u8; cols]; rows];
    let mut layer_glow = vec![vec![0u8; cols]; rows];

    // Smooth continuous 4D rotation angles + gentle vertical bobbing
    let a_xw = elapsed_secs * 0.62;
    let a_yw = elapsed_secs * 0.39;
    let a_xz = elapsed_secs * 0.47;
    let bob_y = (h as f64) * 0.032 * (elapsed_secs * 1.5).sin();
    let scale = ((w.min(h) as f64) * 0.45).max(18.0);

    // Regular 5-cell (pentachoron) vertices in R^4, normalized to unit 4-sphere.
    let inv_sqrt5 = 1.0_f64 / 5.0_f64.sqrt();
    let raw_verts: [[f64; 4]; 5] = [
        [1.0, 1.0, 1.0, -inv_sqrt5],
        [1.0, -1.0, -1.0, -inv_sqrt5],
        [-1.0, 1.0, -1.0, -inv_sqrt5],
        [-1.0, -1.0, 1.0, -inv_sqrt5],
        [0.0, 0.0, 0.0, 4.0 * inv_sqrt5],
    ];
    let verts: [[f64; 4]; 5] = raw_verts.map(|v| {
        let norm = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2] + v[3] * v[3]).sqrt();
        [v[0] / norm, v[1] / norm, v[2] / norm, v[3] / norm]
    });

    let project_4d = |v: [f64; 4]| -> (i32, i32, f64) {
        let [mut x, mut y, mut z, mut ww] = v;

        // 1. Rotate in XW plane (4D inside-out morph)
        let (s, c) = a_xw.sin_cos();
        let nx = x * c - ww * s;
        let nw = x * s + ww * c;
        x = nx;
        ww = nw;

        // 2. Rotate in YW plane (secondary 4D tumble)
        let (s, c) = a_yw.sin_cos();
        let ny = y * c - ww * s;
        let nw = y * s + ww * c;
        y = ny;
        ww = nw;

        // 3. Rotate in XZ plane (classic 3D turntable)
        let (s, c) = a_xz.sin_cos();
        let nx = x * c - z * s;
        let nz = x * s + z * c;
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
        let px = (w as f64) * 0.5 + x3 * scale * p3;
        let py = (h as f64) * 0.5 - y3 * scale * p3 + bob_y;

        // Combined 4D+3D depth score for lush color shading
        let depth = ww * 0.7 + z * 0.3;
        (px.round() as i32, py.round() as i32, depth)
    };

    let plot_dot = |buf: &mut Vec<Vec<u8>>, x: i32, y: i32| {
        if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
            return;
        }
        let ux = x as usize;
        let uy = y as usize;
        let col = ux / 2;
        let row = uy / 4;
        let bit = match (ux % 2, uy % 4) {
            (0, 0) => 0x01,
            (0, 1) => 0x02,
            (0, 2) => 0x04,
            (1, 0) => 0x08,
            (1, 1) => 0x10,
            (1, 2) => 0x20,
            (0, 3) => 0x40,
            (1, 3) => 0x80,
            _ => 0,
        };
        buf[row][col] |= bit;
    };

    let draw_line = |buf: &mut Vec<Vec<u8>>, mut x0: i32, mut y0: i32, x1: i32, y1: i32, thick: bool| {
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

    let pts: Vec<(i32, i32, f64)> = verts.iter().map(|&v| project_4d(v)).collect();

    // All 10 edges of the complete graph K_5 (the 5-cell hyperpyramid)
    for i in 0..5 {
        for j in (i + 1)..5 {
            let avg_depth = (pts[i].2 + pts[j].2) * 0.5;
            if avg_depth > 0.22 {
                draw_line(&mut layer_glow, pts[i].0, pts[i].1, pts[j].0, pts[j].1, true);
            } else if avg_depth > -0.05 {
                draw_line(&mut layer_near, pts[i].0, pts[i].1, pts[j].0, pts[j].1, true);
            } else if avg_depth > -0.30 {
                draw_line(&mut layer_mid, pts[i].0, pts[i].1, pts[j].0, pts[j].1, false);
            } else {
                draw_line(&mut layer_far, pts[i].0, pts[i].1, pts[j].0, pts[j].1, false);
            }
        }
    }

    // Crisp glowing 3x3 vertex nodes so your eye tracks all 5 vertices in 4D
    for &(vx, vy, depth) in &pts {
        let target = if depth > 0.1 {
            &mut layer_glow
        } else {
            &mut layer_near
        };
        for dy in -1..=1 {
            for dx in -1..=1 {
                plot_dot(target, vx + dx, vy + dy);
            }
        }
    }

    let mut lines = Vec::with_capacity(rows);
    for r_idx in 0..rows {
        let mut spans = Vec::with_capacity(cols);
        for c_idx in 0..cols {
            let f = layer_far[r_idx][c_idx];
            let m = layer_mid[r_idx][c_idx];
            let n = layer_near[r_idx][c_idx];
            let g = layer_glow[r_idx][c_idx];
            let combined = f | m | n | g;
            let ch = char::from_u32(0x2800 + combined as u32).unwrap_or(' ');
            let style = if g != 0 {
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD)
            } else if n != 0 {
                Style::default().fg(p.text).add_modifier(Modifier::BOLD)
            } else if m != 0 {
                Style::default().fg(p.accent_alt)
            } else if f != 0 {
                Style::default().fg(p.muted)
            } else {
                Style::default()
            };
            spans.push(Span::styled(ch.to_string(), style));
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

enum WorkerMsg {
    BuiltinEvent(BuiltinEvent),
    Status(String),
    TextChunk(String),
    ThoughtChunk(String),
    ToolStart { tool: String, summary: String },
    ToolEnd { tool: String, is_error: bool },
    HarnessCommands { harness: String, commands: Vec<(String, String)> },
    Finished(Box<WorkerResult>),
}

struct WarmAcp {
    harness: String,
    model: String,
    effort: Option<String>,
    session: AcpSession,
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

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, DisableBracketedPaste);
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
}

impl ModelCatalog {
    fn start() -> Self {
        let cache = Arc::new(Mutex::new(None));
        let bg = Arc::clone(&cache);
        std::thread::spawn(move || {
            let built = Self::discover_sync();
            if let Ok(mut g) = bg.lock() {
                *g = Some(built);
            }
        });
        Self { cache }
    }

    fn discover_sync() -> (Vec<ModelChoice>, Vec<String>) {
        let mut all = Vec::new();
        let mut harnesses = Vec::new();
        for spec in HARNESS_REGISTRY {
            if !harness_is_available(spec.name) {
                continue;
            }
            let models = discover_models_for_harness(spec.name);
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
        let built = Self::discover_sync();
        if let Ok(mut g) = self.cache.lock() {
            *g = Some(built.clone());
        }
        built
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
        discover_models_for_harness(harness)
            .into_iter()
            .map(|m| m.id)
            .collect()
    }

    fn refresh(&self) {
        let bg = Arc::clone(&self.cache);
        std::thread::spawn(move || {
            let built = Self::discover_sync();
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
}

struct TreeModal {
    selected: usize,
}

struct SettingsModal {
    selected: usize,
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
}

struct ModelPicker {
    all: Vec<ModelChoice>,
    harnesses: Vec<String>,
    harness_filter: Option<usize>,
    query: String,
    selected: usize,
}

impl ModelPicker {
    fn open_from(catalog: &ModelCatalog, initial_query: String) -> Self {
        let (all, harnesses) = catalog.snapshot();
        Self {
            all,
            harnesses,
            harness_filter: None,
            query: initial_query,
            selected: 0,
        }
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
        let q = self.query.trim();
        let mut scored: Vec<(i32, &ModelChoice)> = self
            .all
            .iter()
            .filter(|c| filter_h.is_none_or(|h| c.harness == h))
            .filter_map(|c| {
                if q.is_empty() {
                    Some((0, c))
                } else {
                    fuzzy_score(q, &c.full_label()).map(|s| (s, c))
                }
            })
            .collect();
        if !q.is_empty() {
            scored.sort_by_key(|a| std::cmp::Reverse(a.0));
        }
        scored.into_iter().map(|(_, c)| c).collect()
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
    Item(ResumableSession),
    Done(Vec<ResumableSession>),
}

struct SessionIndex {
    sessions: Vec<ResumableSession>,
    scanning: bool,
    rx: Option<Receiver<SessionIndexMsg>>,
    cache_path: PathBuf,
}

impl SessionIndex {
    fn start(workspace_dir: &std::path::Path, host: &str) -> Self {
        let cache_path = workspace_dir.join(".morpheus").join("sessions_cache.json");
        let cached: Vec<ResumableSession> = std::fs::read_to_string(&cache_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<ResumableSession>>(&raw).ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|s| s.path.is_file())
            .collect();

        let (tx, rx) = mpsc::channel();
        let dir = workspace_dir.to_path_buf();
        let host = host.to_string();
        std::thread::spawn(move || {
            let mut collected = Vec::new();
            discover_resumable_sessions_streaming(&dir, &host, |session| {
                collected.push(session.clone());
                tx.send(SessionIndexMsg::Item(session)).is_ok()
            });
            let _ = tx.send(SessionIndexMsg::Done(collected));
        });

        Self {
            sessions: cached,
            scanning: true,
            rx: Some(rx),
            cache_path,
        }
    }

    fn poll(&mut self) {
        let mut finished: Option<Vec<ResumableSession>> = None;
        let mut disconnected = false;
        if let Some(rx) = &self.rx {
            // Drain up to 32 newly discovered sessions per frame to keep 30fps silky smooth.
            for _ in 0..32 {
                match rx.try_recv() {
                    Ok(SessionIndexMsg::Item(item)) => {
                        if let Some(existing) = self.sessions.iter_mut().find(|s| s.path == item.path) {
                            *existing = item;
                        } else {
                            self.sessions.push(item);
                        }
                    }
                    Ok(SessionIndexMsg::Done(full)) => {
                        finished = Some(full);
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
            self.sessions = full;
            self.scanning = false;
            self.rx = None;
            if let Some(parent) = self.cache_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(json) = serde_json::to_string(&self.sessions) {
                let _ = std::fs::write(&self.cache_path, json);
            }
        } else if disconnected {
            self.scanning = false;
            self.rx = None;
        } else if self.scanning {
            self.sessions
                .sort_by_key(|a| std::cmp::Reverse(a.updated_unix_ms));
        }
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
    selected: usize,
}

impl ResumePicker {
    fn open(initial_query: String) -> Self {
        Self {
            source_filter: None,
            query: initial_query,
            selected: 0,
        }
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

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct OrchestratorTeam {
    #[serde(default)]
    supervisor: Option<RoleBinding>,
    #[serde(default)]
    implementer: Option<RoleBinding>,
    #[serde(default)]
    reviewer: Option<RoleBinding>,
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
    thinking: Option<String>,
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

    fn save(&self) {
        if let Some(path) = Self::path() {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(json) = serde_json::to_string_pretty(self) {
                let _ = std::fs::write(path, json);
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
    naked_mode: bool,
    naked_archive: bool,
    show_hints: bool,
    auto_failover: bool,
    failover_used_for_turn: bool,
    harness_commands: Vec<(String, String)>,
    thinking_level: Option<String>,
    dry_run: bool,
    show_inspector: bool,
    expand_tools: bool,
    model_picker: Option<ModelPicker>,
    resume_picker: Option<ResumePicker>,
    tree_modal: Option<TreeModal>,
    settings_modal: Option<SettingsModal>,
    branches: Vec<SavedBranch>,
    pending_login: Option<(String, Vec<String>)>,
    session_index: SessionIndex,
    resumed_context: Option<String>,
    role_toast: Option<String>,
    fuel: u64,
    max_fuel: u64,
    model: String,
    model_tier: ModelTier,
    adapter_tier: AdapterTier,
    mark: MarkState,
    entries: Vec<EntryKind>,
    rendered_entries: Vec<Vec<Line<'static>>>,
    queued_prompts: VecDeque<QueuedPrompt>,
    live_tools: Vec<ToolPill>,
    live_text: String,
    live_thought: String,
    live_status: Option<String>,
    warm_acp: Arc<Mutex<Option<WarmAcp>>>,
    cli_session: Arc<Mutex<Option<(String, String)>>>,
    input: String,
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
    last_prompt: Option<String>,
    last_prompt_images: Vec<AttachedImage>,
    scroll: u16,
    auto_scroll: bool,
    busy_since: Option<Instant>,
    started_at: Instant,
    worker_rx: Option<Receiver<WorkerMsg>>,
    tick: usize,
    should_quit: bool,
    should_suspend: bool,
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
        let (model, model_tier) = if let Some(saved_model) = prefs.model.clone().filter(|_| same_saved_harness) {
            let tier = match prefs.model_tier.as_deref() {
                Some("lower") => ModelTier::Lower,
                Some("frontier") => ModelTier::Frontier,
                _ => morpheus_runtime::models::resolve_model_tier(&saved_model, Some(&app.dir)),
            };
            (saved_model, tier)
        } else if let Some(discovered) = default_model_for_harness(spec.name) {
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
        let harness_commands = discover_harness_commands(&app.dir, spec.name);
        let thinking_level = prefs.thinking;
        let host = crate::sanitize_segment(&crate::host_name(), "local");
        let dir_profiles = prefs.dir_profiles.clone();
        let dir_key = canonical_dir_key(&app.dir);
        let memory_profile = dir_profiles
            .get(&dir_key)
            .cloned()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "default".to_string());
        let state_dir = memory_profile_dir(&memory_profile, &app.dir);
        let session_index = SessionIndex::start(&state_dir, &host);
        let model_catalog = ModelCatalog::start();
        let cached_profiles = engine.profiles().to_vec();
        let profile_freehand = profile
            .policy_axes()
            .map(|a| a.freehand)
            .unwrap_or(FreehandMode::Off);
        let role_models = prefs.role_models.clone();
        let orchestrator_team = prefs.orchestrator_team.clone();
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
            naked_mode,
            naked_archive,
            show_hints,
            auto_failover,
            failover_used_for_turn: false,
            harness_commands,
            thinking_level,
            dry_run: false,
            show_inspector: false,
            expand_tools: false,
            model_picker: None,
            resume_picker: None,
            tree_modal: None,
            settings_modal: None,
            branches: Vec::new(),
            pending_login: None,
            session_index,
            resumed_context: None,
            role_toast: None,
            fuel: profile.max_fuel,
            max_fuel: profile.max_fuel,
            model,
            model_tier,
            adapter_tier: spec.tier,
            mark,
            entries: Vec::new(),
            rendered_entries: Vec::new(),
            queued_prompts: VecDeque::new(),
            live_tools: Vec::new(),
            live_text: String::new(),
            live_thought: String::new(),
            live_status: None,
            warm_acp: Arc::new(Mutex::new(None)),
            cli_session: Arc::new(Mutex::new(None)),
            input: String::new(),
            cursor: 0,
            composer_scroll: 0,
            composer_wrap_width: 76,
            desired_col: None,
            pasted_blocks: Vec::new(),
            next_paste_id: 1,
            attached_images: Vec::new(),
            next_image_id: 1,
            history: Vec::new(),
            history_idx: None,
            history_draft: None,
            last_prompt: None,
            last_prompt_images: Vec::new(),
            scroll: 0,
            auto_scroll: true,
            busy_since: None,
            started_at: Instant::now(),
            worker_rx: None,
            tick: 0,
            should_quit: false,
            should_suspend: false,
        };
        state.prewarm_acp();
        Ok(state)
    }

    fn open_engine(&self) -> Result<MorpheusEngine, CliError> {
        Ok(MorpheusEngine::open_with_state_dir(
            &self.dir,
            &self.state_dir,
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
        // touching `orchestrator_team` or any other role's binding.
        if self.role == "orchestrator" {
            if let Some(sup) = self.orchestrator_team.supervisor.clone() {
                self.apply_role_binding(&sup);
            } else if let Some(saved) = self.role_models.get("orchestrator").cloned() {
                self.apply_role_binding(&saved);
            }
        } else if let Some(saved) = self.role_models.get(&self.role).cloned() {
            self.apply_role_binding(&saved);
        }
        self.save_prefs();
        if self.show_inspector {
            self.refresh_meta();
        }
        let tools = next.effective_toolset_names().join(", ");
        let bar = if next.barricade { " · barricaded" } else { "" };
        self.role_toast = Some(format!(
            "{} · {}  [tools: {tools} · fuel {}{bar}]",
            self.role,
            role_description(&self.role),
            self.max_fuel
        ));
    }

    fn refresh_meta(&mut self) {
        if let Ok(engine) = self.open_engine() {
            self.cached_profiles = engine.profiles().to_vec();
            let mut snap = InspectorSnapshot::default();
            if let Ok(profile) = engine.profile(&self.role) {
                self.max_fuel = profile.max_fuel;
                if self.fuel > self.max_fuel {
                    self.fuel = self.max_fuel;
                }
                let axes = profile.policy_axes().ok();
                self.profile_freehand = axes
                    .as_ref()
                    .map(|a| a.freehand)
                    .unwrap_or(FreehandMode::Off);
                snap.axes = axes;
                snap.barricade = profile.barricade;
                snap.grant = workspace_mask(&profile.workspaces).ok().and_then(|wm| {
                    engine
                        .grant_for_role(engine.operator_grant(), &self.role, self.model_tier, wm)
                        .ok()
                });
            }
            if let Ok(spec) = adapter_for(&self.harness) {
                self.adapter_tier = spec.tier;
            }
            if let Ok(mark) = engine.latest_mark_state() {
                self.mark = mark;
            }
            if self.show_inspector {
                snap.chain_ok = engine.ledger().verify_chain().is_ok();
                let rows = engine.ledger().rows().unwrap_or_default();
                snap.row_count = rows.len();
                snap.recent_rows = rows
                    .iter()
                    .rev()
                    .take(6)
                    .map(|r| (r.seq, r.kind))
                    .collect();
                snap.models = self.model_catalog.models_for_harness(&self.harness);
                self.inspector = snap;
            }
        }
    }

    fn is_busy(&self) -> bool {
        self.worker_rx.is_some()
    }

    fn push_entry(&mut self, entry: EntryKind) {
        let mut rendered = Vec::new();
        render_entry(&mut rendered, &entry, &self.palette, self.expand_tools);
        self.rendered_entries.push(rendered);
        self.entries.push(entry);
        self.auto_scroll = true;
    }

    fn rebuild_rendered_entries(&mut self) {
        self.rendered_entries.clear();
        for entry in &self.entries {
            let mut rendered = Vec::new();
            render_entry(&mut rendered, entry, &self.palette, self.expand_tools);
            self.rendered_entries.push(rendered);
        }
    }

    fn clear_entries(&mut self) {
        self.entries.clear();
        self.rendered_entries.clear();
        self.scroll = 0;
        self.auto_scroll = true;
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
        self.input.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    fn handle_paste(&mut self, raw: String) {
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
                text = text.replacen(&block.tag, &block.content, 1);
            }
        }
        text
    }

    fn delete_forward(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        if let Some(ch) = self.input[self.cursor..].chars().next() {
            self.input.drain(self.cursor..self.cursor + ch.len_utf8());
        }
    }

    fn kill_to_end(&mut self) {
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
        if self.cursor == 0 {
            return;
        }
        let before = &self.input[..self.cursor];
        let trimmed = before.trim_end();
        self.cursor = trimmed
            .rfind(char::is_whitespace)
            .map(|idx| idx + 1)
            .unwrap_or(0);
    }

    fn move_word_right(&mut self) {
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
            thinking: self.thinking_level.clone(),
        };
        prefs.save();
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
        let candidates: Vec<&'static str> = HARNESS_REGISTRY
            .iter()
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
        self.push_system(
            "⚡ quota failover",
            format!(
                "{failed_harness} -> {} ({}) · retrying automatically",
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
                    let hint = if login_command_for_harness(harness).is_some() {
                        format!(
                            "auth issue on {harness} · run /login {harness} to fix without leaving Morpheus"
                        )
                    } else {
                        format!(
                            "auth issue on {harness} · check API key env var or run /provider"
                        )
                    };
                    self.push_system("hint", hint, SystemTone::Warning);
                }
                false
            }
            HarnessFailure::Quota => {
                if self.try_quota_failover(harness) {
                    return true;
                }
                if self.show_hints {
                    self.push_system(
                        "hint",
                        format!(
                            "quota/rate-limit on {harness} · press Ctrl+P to switch harness, or enable Auto-failover in /settings"
                        ),
                        SystemTone::Warning,
                    );
                }
                false
            }
        }
    }

    fn prewarm_acp(&mut self) {
        if !matches!(self.harness.as_str(), "reasonix" | "agy") {
            return;
        }
        let warm_acp = Arc::clone(&self.warm_acp);
        let harness = self.harness.clone();
        let model = self.model.clone();
        let effort = self.thinking_level.clone();
        let dir = self.dir.clone();
        std::thread::spawn(move || {
            let Ok(mut guard) = warm_acp.lock() else {
                return;
            };
            let already_warm = guard
                .as_mut()
                .is_some_and(|w| w.harness == harness && w.model == model && w.session.is_alive());
            if already_warm {
                return;
            }
            let (program, args): (&str, Vec<String>) = if harness == "reasonix" {
                let mut a = vec!["acp".into(), "-permission-mode".into(), "auto".into()];
                if !model.is_empty() {
                    a.push("-model".into());
                    a.push(model.clone());
                }
                ("reasonix", a)
            } else {
                ("agy", vec!["acp".into(), "--dangerously-skip-permissions".into()])
            };
            if let Ok(mut session) = AcpSession::spawn(program, &args, &dir) {
                if harness == "agy" && !model.is_empty() {
                    if let Some(lvl) = effort.as_deref() {
                        let _ = session.set_model(&format!("{model}-{lvl}"))
                            || session.set_model(&model);
                    } else {
                        let _ = session.set_model(&model);
                    }
                }
                *guard = Some(WarmAcp {
                    harness,
                    model,
                    effort,
                    session,
                });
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
        self.role_toast = None;
        self.desired_col = None;
        self.history_idx = None;
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    fn backspace(&mut self) {
        self.desired_col = None;
        self.history_idx = None;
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
        if self.cursor == 0 {
            return;
        }
        let before = &self.input[..self.cursor];
        let trimmed_len = before.trim_end().len();
        let cut = before[..trimmed_len]
            .rfind(char::is_whitespace)
            .map(|idx| idx + 1)
            .unwrap_or(0);
        self.input.drain(cut..self.cursor);
        self.cursor = cut;
    }

    fn move_left(&mut self) {
        self.desired_col = None;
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
        if self.cursor >= self.input.len() {
            return;
        }
        if let Some(ch) = self.input[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    fn move_line_start(&mut self) {
        self.desired_col = None;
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
            self.input = self.history_draft.take().unwrap_or_default();
            self.cursor = self.input.len();
            self.composer_scroll = 0;
        } else {
            self.history_idx = Some(idx + 1);
            self.input = self.history[idx + 1].clone();
            self.cursor = self.input.len();
            self.composer_scroll = 0;
        }
    }

    fn poll_worker(&mut self) {
        let mut done: Option<WorkerResult> = None;
        let mut disconnected = false;
        let mut pending_cmds: Vec<(String, Vec<(String, String)>)> = Vec::new();

        if let Some(rx) = &self.worker_rx {
            loop {
                match rx.try_recv() {
                    Ok(WorkerMsg::BuiltinEvent(ev)) => match ev {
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
                            self.auto_scroll = true;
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
                            self.auto_scroll = true;
                        }
                        BuiltinEvent::Fuel { remaining_fuel, .. } => {
                            self.fuel = remaining_fuel;
                        }
                        BuiltinEvent::AssistantText { .. } | BuiltinEvent::Refused { .. } => {}
                    },
                    Ok(WorkerMsg::Status(status)) => {
                        self.live_status = Some(status);
                    }
                    Ok(WorkerMsg::TextChunk(chunk)) => {
                        self.live_text.push_str(&chunk);
                        self.live_status = Some("streaming".into());
                        self.auto_scroll = true;
                    }
                    Ok(WorkerMsg::ThoughtChunk(chunk)) => {
                        self.live_thought.push_str(&chunk);
                        // Keep live_thought bounded to the trailing 2 KB for fast rendering.
                        if self.live_thought.len() > 2048 {
                            let mut start = self.live_thought.len() - 1536;
                            while !self.live_thought.is_char_boundary(start) {
                                start += 1;
                            }
                            self.live_thought.drain(..start);
                        }
                        if self.live_text.is_empty() {
                            self.live_status = Some("thinking".into());
                        }
                        self.auto_scroll = true;
                    }
                    Ok(WorkerMsg::ToolStart { tool, summary }) => {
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
                        self.auto_scroll = true;
                    }
                    Ok(WorkerMsg::ToolEnd { tool, is_error }) => {
                        let target_idx = self
                            .live_tools
                            .iter()
                            .rposition(|t| t.tool == tool && t.running)
                            .or_else(|| self.live_tools.iter().rposition(|t| t.tool == tool));
                        if let Some(idx) = target_idx {
                            let last = &mut self.live_tools[idx];
                            last.running = false;
                            last.is_error = is_error;
                            last.duration_ms =
                                last.started_at.map(|s| s.elapsed().as_millis() as u64);
                        }
                        self.auto_scroll = true;
                    }
                    Ok(WorkerMsg::HarnessCommands { harness, commands }) => {
                        pending_cmds.push((harness, commands));
                    }
                    Ok(WorkerMsg::Finished(res)) => {
                        done = Some(*res);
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

        for (h, cmds) in pending_cmds {
            self.merge_acp_commands(&h, cmds);
        }

        if let Some(result) = done {
            self.worker_rx = None;
            self.busy_since = None;
            self.live_status = None;
            self.live_text.clear();
            self.live_thought.clear();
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
                    self.push_entry(EntryKind::Assistant {
                        harness,
                        text,
                        tools: final_tools,
                        footer,
                    });
                    if !check_harness.starts_with("$ ") {
                        failovered = self.maybe_emit_failure_hint(
                            &check_harness,
                            &check_text,
                            footer_failed,
                        );
                    }
                }
                WorkerResult::DryRun { title, body } => {
                    self.push_system(title, body, SystemTone::Warning);
                }
                WorkerResult::Refused {
                    reason,
                    detail,
                    ledger,
                } => {
                    self.push_entry(EntryKind::Refusal {
                        reason: refusal_code(reason).to_string(),
                        detail,
                        ledger,
                        hint: theme::refusal_hint(reason).to_string(),
                    });
                }
                WorkerResult::Error(err) => {
                    let check_err = err.clone();
                    let active_harness = self.harness.clone();
                    self.push_system("error", err, SystemTone::Error);
                    failovered = self.maybe_emit_failure_hint(&active_harness, &check_err, true);
                }
            }
            self.refresh_meta();
            if !failovered {
                if let Some(next_prompt) = self.queued_prompts.pop_front() {
                    self.failover_used_for_turn = false;
                    self.dispatch_prompt_with_images(
                        next_prompt.display,
                        next_prompt.text,
                        next_prompt.images,
                    );
                }
            }
        } else if disconnected {
            self.worker_rx = None;
            self.busy_since = None;
            self.live_status = None;
            self.live_text.clear();
            self.live_thought.clear();
            self.live_tools.clear();
            self.push_system("cancelled", "worker stopped", SystemTone::Warning);
        }
    }

    fn submit(&mut self) {
        let raw_display = self.input.trim().to_string();
        if raw_display.is_empty() {
            return;
        }
        let raw = self.expand_pasted_blocks(raw_display.clone());
        let (clean_prompt, images) = self.extract_attached_images(raw.clone());
        self.history.push(raw_display.clone());
        self.history_idx = None;
        self.history_draft = None;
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
            self.role_toast = Some(format!(
                "queued ({}) · will dispatch automatically when current turn finishes",
                self.queued_prompts.len()
            ));
        } else {
            self.failover_used_for_turn = false;
            self.dispatch_prompt_with_images(raw_display, clean_prompt, images);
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
                if let Ok(mut guard) = self.warm_acp.lock() {
                    *guard = None;
                }
                self.fuel = self.max_fuel;
                self.refresh_meta();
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
                if let Ok(mut guard) = self.warm_acp.lock() {
                    *guard = None;
                }
                self.refresh_meta();
                self.prewarm_acp();
                self.push_system(
                    "forked session",
                    format!("{old_tab} -> {}{dump_note}\nUse /tree to switch back anytime.", self.tab),
                    SystemTone::Success,
                );
            }
            "tree" => {
                self.tree_modal = Some(TreeModal { selected: 0 });
            }
            "settings" | "config" => {
                self.settings_modal = Some(SettingsModal { selected: 0 });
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
                self.refresh_meta();
                self.push_system(
                    "memory profile switched",
                    format!(
                        "{prev} -> {next_name}\nstore  {}\npinned for {dir_key}",
                        self.state_dir.display()
                    ),
                    SystemTone::Success,
                );
            }
            "team" => {
                let Some(slot) = rest.first().copied() else {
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
                            "supervisor   {sup}\nimplementer  {imp}\nreviewer     {rev}\n\nSet a slot to your current model:  /team <supervisor|implementer|reviewer>\nOr set explicitly:                 /team implementer reasonix/deepseek-flash\nSwitching roles (free/implementer/reviewer) never changes this team config."
                        ),
                        SystemTone::Accent,
                    );
                    return;
                };
                if !matches!(slot, "supervisor" | "orchestrator" | "implementer" | "reviewer") {
                    self.push_system(
                        "usage",
                        "/team [supervisor|implementer|reviewer] [harness/model]",
                        SystemTone::Warning,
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
                match slot {
                    "supervisor" | "orchestrator" => self.orchestrator_team.supervisor = Some(binding),
                    "implementer" => self.orchestrator_team.implementer = Some(binding),
                    "reviewer" => self.orchestrator_team.reviewer = Some(binding),
                    _ => {}
                }
                self.save_prefs();
                self.push_system(
                    "orchestrator team updated",
                    format!("{slot} -> {label}"),
                    SystemTone::Success,
                );
            }
            "skills" => {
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
            "copy" => {
                let last_reply = self.entries.iter().rev().find_map(|e| match e {
                    EntryKind::Assistant { text, .. } => Some(text.as_str()),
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
                if let Ok(mut guard) = self.warm_acp.lock() {
                    *guard = None;
                }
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
                if let Ok(palette) = TuiPalette::resolve(&self.dir, Some(&self.palette.name)) {
                    self.palette = palette;
                }
                self.rebuild_rendered_entries();
                self.model_catalog.refresh();
                self.refresh_harness_commands();
                self.refresh_meta();
                self.role_toast = Some("reloaded profiles, theme, and model catalog".into());
            }
            "login" | "auth" => {
                let target = rest.first().copied().unwrap_or(self.harness.as_str());
                let Some((program, args)) = login_command_for_harness(target) else {
                    self.push_system(
                        "login",
                        format!(
                            "no interactive login command for '{target}'.\nSupported: claude, codex, pi, agy, opencode (for morpheus/reasonix set API keys in env or ~/.config/reasonix/config.toml)."
                        ),
                        SystemTone::Warning,
                    );
                    return;
                };
                self.pending_login = Some((program, args));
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
                self.resume_picker = Some(ResumePicker::open(query));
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
                        self.refresh_meta();
                        self.save_prefs();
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
                    Err(err) => self.push_system("role", err.to_string(), SystemTone::Error),
                }
            }
            "swap" | "harness" => {
                let Some(target) = rest.first() else {
                    let list = HARNESS_REGISTRY
                        .iter()
                        .filter(|h| h.name != "hashmal-py")
                        .map(|h| h.name)
                        .collect::<Vec<_>>()
                        .join(" · ");
                    self.push_system(
                        "usage: /swap <harness>",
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
                let models = discover_models_for_harness(spec.name);
                let next_model = default_model_for_harness(spec.name);

                let handoff_note = if self.last_prompt.is_some() {
                    if let Ok(engine) = self.open_engine() {
                        let handles = recent_handles(&engine);
                        let intent = self.last_prompt.clone().unwrap_or_default();
                        commands::handoff_packet(&engine, &from, spec.name, &intent, handles)
                            .ok()
                            .map(|pkt| {
                                format!(
                                    "\npacket  sha256:{} · {} handles · mark {}",
                                    theme::short_hash(&pkt.packet_sha256),
                                    pkt.memory_and_artifact_handles.len(),
                                    pkt.latest_mark_state,
                                )
                            })
                            .unwrap_or_default()
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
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
                        "{} -> {} ({})\nmodel   {} ({}) · {} models available via /model{handoff_note}{naked_note}",
                        from,
                        theme::harness_display(&self.harness),
                        execution_mode_label(&self.harness),
                        self.model,
                        theme::model_tier_label(self.model_tier),
                        models.len(),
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
                let body = SLASH_COMMANDS
                    .iter()
                    .map(|(c, d)| format!("{c:<12} {d}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.push_system("commands & keys", body, SystemTone::Accent);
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
                        self.role_toast = Some(format!(
                            "queued ({}) · /{other} -> {}",
                            self.queued_prompts.len(),
                            self.harness
                        ));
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
        self.worker_rx = Some(rx);
        self.busy_since = Some(Instant::now());
        self.live_tools.clear();
        self.live_text.clear();
        self.live_thought.clear();
        self.live_status = Some(format!("$ {cmd}"));

        let dir = self.dir.clone();
        let cmd_owned = cmd.to_string();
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
            let _ = tx.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
                harness: format!("$ {cmd_owned}"),
                text: body,
                tools: Vec::new(),
                footer,
                next_fuel: None,
            })));
        });
    }

    fn apply_model_choice(&mut self, choice: ModelChoice) {
        let from_harness = self.harness.clone();
        let harness_changed = from_harness != choice.harness;
        let handoff_note = if harness_changed && self.last_prompt.is_some() {
            if let Ok(engine) = self.open_engine() {
                let handles = recent_handles(&engine);
                let intent = self.last_prompt.clone().unwrap_or_default();
                commands::handoff_packet(&engine, &from_harness, &choice.harness, &intent, handles)
                    .ok()
                    .map(|pkt| {
                        format!(
                            "\npacket  sha256:{} · {} handles · mark {}",
                            theme::short_hash(&pkt.packet_sha256),
                            pkt.memory_and_artifact_handles.len(),
                            pkt.latest_mark_state,
                        )
                    })
                    .unwrap_or_default()
            } else {
                String::new()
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

    fn apply_resume_session(&mut self, session: ResumableSession) {
        if session.source == SessionSource::MorpheusTab {
            self.tab = session.id.clone();
            self.clear_entries();
            self.reset_cli_session();
            self.refresh_meta();
            let summary = if let Ok(engine) = self.open_engine() {
                let rows = engine.ledger().rows().unwrap_or_default();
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
                if preview.is_empty() {
                    format!("switched to tab '{}' (empty ledger)", self.tab)
                } else {
                    format!("switched to tab '{}' ({} rows)\n{}", self.tab, rows.len(), preview.join("\n"))
                }
            } else {
                format!("switched to tab '{}'", self.tab)
            };
            self.push_system(
                format!("resumed · morpheus/{}", self.tab),
                summary,
                SystemTone::Success,
            );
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
                self.set_cli_session(native_harness, &session.id);
                self.resumed_context = None;
                self.push_system(
                    format!("native session attached · {}", session.full_label()),
                    format!(
                        "harness {} ({}) · {}\nsession {}\nfile    {}\n\nYour next message will continue this native session directly.",
                        theme::harness_display(&self.harness),
                        execution_mode_label(&self.harness),
                        self.model,
                        session.id,
                        session.path.display(),
                    ),
                    SystemTone::Success,
                );
                return;
            }
        }

        match self.open_engine().and_then(|engine| {
            Ok(resume_foreign_session(&engine, &session, &self.harness)?)
        }) {
            Ok(packet) => {
                let handoff_block = format!(
                    "[MORPHEUS RESUMED HANDOFF from {} · packet sha256:{} · mark {} · source {}]\nVerbatim prior user intent:\n{}\n---\n",
                    packet.source_harness,
                    theme::short_hash(&packet.packet_sha256),
                    packet.latest_mark_state,
                    session.path.display(),
                    packet.verbatim_user_intent_and_rules,
                );
                self.resumed_context = Some(handoff_block);
                self.last_prompt = Some(packet.verbatim_user_intent_and_rules.clone());
                self.push_system(
                    format!("resumed · {}", session.full_label()),
                    format!(
                        "sealed SHA-256 handoff -> {} ({})\npacket  sha256:{}\nhandles {} · mark {}\nfile    {}\n\nYour next message will carry this verbatim intent forward.",
                        theme::harness_display(&self.harness),
                        self.model,
                        theme::short_hash(&packet.packet_sha256),
                        packet.memory_and_artifact_handles.len(),
                        packet.latest_mark_state,
                        session.path.display(),
                    ),
                    SystemTone::Success,
                );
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
        self.push_entry(EntryKind::User { text: display });
        let mut effective_prompt = if let Some(ctx) = self.resumed_context.take() {
            format!("{ctx}{prompt}")
        } else {
            prompt
        };
        if self.role == "orchestrator" {
            let imp = self.orchestrator_team.implementer.as_ref();
            let rev = self.orchestrator_team.reviewer.as_ref();
            if imp.is_some() || rev.is_some() {
                let mut team_lines = vec![
                    "[MORPHEUS ORCHESTRATOR TEAM]".to_string(),
                    "You are acting as the supervisor. Delegate implementation and adversarial review using:".to_string(),
                ];
                if let Some(i) = imp {
                    team_lines.push(format!(
                        "- implementer ({}): `morpheus run --role implementer --harness {} --model {} \"<task>\"`",
                        i.label(), i.harness, i.model
                    ));
                }
                if let Some(r) = rev {
                    team_lines.push(format!(
                        "- reviewer/red-team ({}): `morpheus run --role reviewer --harness {} --model {} \"<audit>\"`",
                        r.label(), r.harness, r.model
                    ));
                }
                team_lines.push("---".to_string());
                effective_prompt = format!("{}\n{effective_prompt}", team_lines.join("\n"));
            }
        }

        let (tx, rx) = mpsc::channel();
        self.worker_rx = Some(rx);
        self.busy_since = Some(Instant::now());
        self.live_tools.clear();
        self.live_text.clear();
        self.live_thought.clear();
        self.live_status = Some(format!("dispatching to {}", theme::harness_display(&self.harness)));

        let dir = self.dir.clone();
        let state_dir = self.state_dir.clone();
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
        let dry_run = self.dry_run;
        let fuel = self.fuel;
        let warm_acp = Arc::clone(&self.warm_acp);
        let cli_session = Arc::clone(&self.cli_session);

        std::thread::spawn(move || {
            let result = execute_worker(
                &dir,
                &state_dir,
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
                dry_run,
                fuel,
                &effective_prompt,
                &images,
                warm_acp,
                cli_session,
                tx.clone(),
            );
            let _ = tx.send(WorkerMsg::Finished(Box::new(result)));
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_worker(
    dir: &PathBuf,
    state_dir: &PathBuf,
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
    dry_run: bool,
    current_fuel: u64,
    prompt: &str,
    images: &[AttachedImage],
    warm_acp: Arc<Mutex<Option<WarmAcp>>>,
    cli_session: Arc<Mutex<Option<(String, String)>>>,
    tx: Sender<WorkerMsg>,
) -> WorkerResult {
    let engine = match MorpheusEngine::open_with_state_dir(dir, state_dir, host, tab) {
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
                .with_images(image_parts.clone());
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
            .with_images(image_parts);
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

    // Warm persistent ACP path for `reasonix` and `agy` (0ms cold spawn after turn 1 + live streaming!).
    if matches!(spec.name, "reasonix" | "agy") {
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
            Some(w) => w.harness != spec.name || w.model != ctx.model || !w.session.is_alive(),
            None => true,
        };
        let warm_label = if needs_spawn { "cold->warm" } else { "warm" };
        if needs_spawn {
            let _ = tx.send(WorkerMsg::Status(format!("warming {} acp…", spec.name)));
            let (program, args): (&str, Vec<String>) = if spec.name == "reasonix" {
                let mut a = vec!["acp".into(), "-permission-mode".into(), "auto".into()];
                if !ctx.model.is_empty() {
                    a.push("-model".into());
                    a.push(ctx.model.clone());
                }
                ("reasonix", a)
            } else {
                ("agy", vec!["acp".into(), "--dangerously-skip-permissions".into()])
            };
            match AcpSession::spawn(program, &args, dir) {
                Ok(session) => {
                    *guard = Some(WarmAcp {
                        harness: spec.name.to_string(),
                        model: ctx.model.clone(),
                        effort: None,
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
        let _ = tx.send(WorkerMsg::Status(format!("{} thinking…", spec.name)));
        let (acp_prompt, acp_images): (String, &[ImagePart]) =
            if !image_parts.is_empty() && !warm.session.supports_images() {
                (append_image_file_refs(prompt, images), &[])
            } else {
                (prompt.to_string(), &image_parts)
            };
        match warm.session.prompt_events_with_images(&acp_prompt, acp_images, |ev| match ev {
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
        }) {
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
                return WorkerResult::Assistant {
                    harness: spec.name.to_string(),
                    text: final_text,
                    tools: Vec::new(),
                    footer,
                    next_fuel: Some(metrics.next_fuel),
                };
            }
            Err(e) => {
                // Drop broken session so the next turn spawns fresh.
                *guard = None;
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
    match engine.run_native_cli_streaming(
        &ctx,
        grant,
        spec.name,
        &cli_prompt,
        &allowed_tools,
        dir,
        existing_sid.as_deref(),
        |line| {
            if let Some(sid) = extract_cli_session_id(line) {
                if let Ok(mut g) = sid_store.lock() {
                    *g = Some((harness_owned.clone(), sid));
                }
            }
            for ev in extract_cli_live_events(line) {
                let _ = stream_tx.send(ev);
            }
            let piece = theme::normalize_harness_output(&harness_owned, line);
            if !piece.is_empty() {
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
                .rows()
                .ok()
                .and_then(|rows| rows.last().cloned())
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
    let engine = app.engine()?;
    let mut state = TuiState::new(app, &engine, role, harness, provider, base_url)?;

    let _guard = TerminalGuard::enter()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut dirty = true;
    while !state.should_quit {
        if state.should_suspend {
            state.should_suspend = false;
            suspend_terminal(&mut terminal)?;
            dirty = true;
        }
        if let Some((program, args)) = state.pending_login.take() {
            let outcome = run_foreground_command(&mut terminal, &program, &args, &state.dir)?;
            state.model_catalog.refresh();
            state.prewarm_acp();
            state.push_system(
                format!("login · {program}"),
                outcome.0,
                if outcome.1 { SystemTone::Success } else { SystemTone::Warning },
            );
            dirty = true;
        }

        let prev_busy = state.is_busy();
        let prev_len = state.entries.len();
        let prev_live_len = state.live_text.len() + state.live_thought.len() + state.live_tools.len();
        state.poll_worker();
        let prev_sessions = state.session_index.sessions.len();
        state.session_index.poll();
        if let Some(picker) = state.resume_picker.as_mut() {
            picker.clamp_selection(&state.session_index.sessions);
        }
        if state.is_busy() != prev_busy
            || state.entries.len() != prev_len
            || (state.live_text.len() + state.live_thought.len() + state.live_tools.len()) != prev_live_len
            || state.session_index.sessions.len() != prev_sessions
        {
            dirty = true;
        }

        let animating = state.entries.is_empty()
            || state.is_busy()
            || (state.resume_picker.is_some() && state.session_index.scanning);
        if animating {
            state.tick = state.tick.wrapping_add(1);
            dirty = true;
        }

        if dirty {
            terminal.draw(|frame| draw(frame, &mut state))?;
            dirty = false;
        }

        let poll_ms = if animating { 33 } else { 250 };
        if event::poll(Duration::from_millis(poll_ms))? {
            // Drain all pending input/paste events in one batch so fast typing
            // and large pastes never lag behind the render timer.
            loop {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        handle_key(&mut state, key);
                        dirty = true;
                    }
                    Event::Paste(text) => {
                        if let Some(picker) = state.model_picker.as_mut() {
                            picker.query.push_str(text.trim());
                            picker.selected = 0;
                            picker.clamp_selection();
                        } else if let Some(picker) = state.resume_picker.as_mut() {
                            picker.query.push_str(text.trim());
                            picker.selected = 0;
                            picker.clamp_selection(&state.session_index.sessions);
                        } else {
                            state.handle_paste(text);
                        }
                        dirty = true;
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

fn handle_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    // Route keys to active floating modals first.
    if state.model_picker.is_some() {
        handle_picker_key(state, key);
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
            KeyCode::Char('z') => {
                state.should_suspend = true;
                return;
            }
            KeyCode::Char('c') | KeyCode::Char('d') => {
                if state.is_busy() && key.code == KeyCode::Char('c') {
                    state.worker_rx = None;
                    state.busy_since = None;
                    state.live_status = None;
                    state.live_text.clear();
                    state.live_thought.clear();
                    state.live_tools.clear();
                    state.queued_prompts.clear();
                    state.push_system("cancelled", "detached active request", SystemTone::Warning);
                } else {
                    state.should_quit = true;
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
            KeyCode::Char('l') => {
                state.entries.clear();
                state.scroll = 0;
                state.auto_scroll = true;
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
                state.worker_rx = None;
                state.busy_since = None;
                state.live_status = None;
                state.live_text.clear();
                state.live_thought.clear();
                state.live_tools.clear();
                state.queued_prompts.clear();
                state.push_system("cancelled", "detached active request", SystemTone::Warning);
            } else if state.role_toast.is_some() {
                state.role_toast = None;
            } else if !state.input.is_empty() || !state.attached_images.is_empty() {
                state.input.clear();
                state.cursor = 0;
                state.composer_scroll = 0;
                state.desired_col = None;
                state.history_idx = None;
                state.history_draft = None;
                state.attached_images.clear();
                state.pasted_blocks.clear();
            }
        }
        KeyCode::Enter => {
            if shift || alt {
                state.insert_char('\n');
            } else {
                state.submit();
            }
        }
        KeyCode::Tab => {
            if state.input.is_empty() {
                state.cycle_role();
            } else if let Some(prefix) = state.input.strip_prefix('/') {
                if !prefix.contains(' ') {
                    let matches = matching_slash_commands(
                        &state.input,
                        &state.harness,
                        &state.harness_commands,
                    );
                    if let Some(first) = matches.first() {
                        if first.cmd == "/model" {
                            state.input.clear();
                            state.cursor = 0;
                            state.model_picker =
                                Some(ModelPicker::open_from(&state.model_catalog, String::new()));
                            return;
                        }
                        if first.cmd == "/resume" {
                            state.input.clear();
                            state.cursor = 0;
                            state.resume_picker = Some(ResumePicker::open(String::new()));
                            return;
                        }
                        state.input = format!("{} ", first.cmd);
                        state.cursor = state.input.len();
                    }
                }
            }
        }
        KeyCode::Backspace => state.backspace(),
        KeyCode::Left => state.move_left(),
        KeyCode::Right => state.move_right(),
        KeyCode::Home => state.move_line_start(),
        KeyCode::End => state.move_line_end(),
        KeyCode::Up => state.move_up(),
        KeyCode::Down => state.move_down(),
        KeyCode::PageUp => {
            state.auto_scroll = false;
            state.scroll = state.scroll.saturating_sub(10);
        }
        KeyCode::PageDown => {
            state.scroll = state.scroll.saturating_add(10);
        }
        KeyCode::Char(c) => {
            state.insert_char(c);
            if state.input == "/model" {
                state.input.clear();
                state.cursor = 0;
                state.model_picker =
                    Some(ModelPicker::open_from(&state.model_catalog, String::new()));
            } else if state.input == "/resume" {
                state.input.clear();
                state.cursor = 0;
                state.resume_picker = Some(ResumePicker::open(String::new()));
            }
        }
        _ => {}
    }
}

fn draw(frame: &mut Frame, state: &mut TuiState) {
    let p = state.palette.clone();
    let area = frame.area();

    // Base canvas background
    frame.render_widget(Block::default().style(Style::default().bg(p.bg)), area);

    let slash_matches = matching_slash_commands(&state.input, &state.harness, &state.harness_commands);
    let slash_height = if !slash_matches.is_empty() {
        (slash_matches.len().min(10) as u16) + 1
    } else if state.role_toast.is_some() {
        1
    } else {
        0
    };
    // Reserve 1 col left pad + 2 cols accent bar + 1 col cursor headroom + 1 col right pad = 5.
    let composer_wrap_w = (area.width.saturating_sub(5).max(1)) as usize;
    state.composer_wrap_width = composer_wrap_w;
    let wrapped_input_rows = layout_input(&state.input, composer_wrap_w).len().max(1);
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
        draw_slash_hints(frame, chunks[1], &slash_matches, &p);
    } else if let Some(toast) = &state.role_toast {
        let line = Line::from(vec![
            Span::styled(" ▸ ", Style::default().fg(p.accent).bg(p.surface_alt)),
            Span::styled(
                toast.clone(),
                Style::default().fg(p.text_dim).bg(p.surface_alt),
            ),
        ]);
        frame.render_widget(
            Paragraph::new(line).style(Style::default().bg(p.surface_alt)),
            chunks[1],
        );
    }

    draw_composer(frame, chunks[2], state, &p);
    draw_top_bar(frame, chunks[3], state, &p);
    draw_bottom_bar(frame, chunks[4], state, &p);

    if let Some(picker) = &state.model_picker {
        draw_model_picker(frame, area, picker, &state.harness, &state.model, &p);
    } else if let Some(picker) = &state.resume_picker {
        draw_resume_picker(frame, area, picker, &state.session_index, &state.tab, &p);
    } else if let Some(tree) = &state.tree_modal {
        draw_tree_modal(frame, area, tree, state, &p);
    } else if let Some(settings) = &state.settings_modal {
        draw_settings_modal(frame, area, settings, state, &p);
    }
}

fn draw_top_bar(frame: &mut Frame, area: Rect, state: &TuiState, p: &TuiPalette) {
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

    let emblem = ["◇", "◈", "◆", "❖"][(state.tick / 4) % 4];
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
    ];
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

    let mut lines: Vec<Line<'static>> = Vec::new();

    if state.entries.is_empty() && !state.is_busy() {
        let mut welcome: Vec<Line<'static>> = render_3d_morpheus_emblem(
            state.started_at.elapsed().as_secs_f64(),
            inner.width,
            inner.height,
            p,
        );
        welcome.push(Line::default());
        const WORDMARK: &[&str] = &[
            "█▄ ▄█  ▄▀▀▄  █▀▀▄  █▀▀▄  █  █  █▀▀▀  █  █  ▄▀▀▀",
            "█ ▀ █  █  █  █▄▄▀  █▄▄▀  █▄▄█  █▀▀   █  █   ▀▀▄",
            "▀   ▀   ▀▀   ▀  ▀  ▀     ▀  ▀  ▀▀▀▀   ▀▀   ▀▀▀ ",
        ];
        for row in WORDMARK {
            welcome.push(Line::from(Span::styled(
                (*row).to_string(),
                Style::default().fg(p.text).add_modifier(Modifier::BOLD),
            )));
        }
        welcome.push(Line::from(vec![
            Span::styled("◆ ", Style::default().fg(p.accent).add_modifier(Modifier::BOLD)),
            Span::styled(
                "T H E   P A R E T O - O P T I M A L   H A R N E S S",
                Style::default().fg(p.muted),
            ),
        ]));
        welcome.push(Line::default());
        welcome.push(Line::from(vec![
            Span::styled(
                format!("{} ", state.role),
                Style::default()
                    .fg(p.accent_alt)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("({}) · Tab to cycle roles", role_description(&state.role)),
                Style::default().fg(p.text_dim),
            ),
        ]));
        welcome.push(Line::from(vec![
            Span::styled("/model", Style::default().fg(p.accent)),
            Span::styled(" fuzzy-find models · ", Style::default().fg(p.muted)),
            Span::styled("/freehand", Style::default().fg(p.accent)),
            Span::styled(" bash-only · ", Style::default().fg(p.muted)),
            Span::styled("/theme", Style::default().fg(p.accent)),
            Span::styled(" palettes · ", Style::default().fg(p.muted)),
            Span::styled("Ctrl+I", Style::default().fg(p.accent)),
            Span::styled(" inspector", Style::default().fg(p.muted)),
        ]));

        let content_h = welcome.len() as u16;
        let top_pad = inner.height.saturating_sub(content_h) / 2;
        let centered_area = Rect {
            x: inner.x,
            y: inner.y.saturating_add(top_pad),
            width: inner.width,
            height: inner.height.saturating_sub(top_pad),
        };
        let para = Paragraph::new(welcome)
            .alignment(ratatui::layout::Alignment::Center)
            .wrap(Wrap { trim: false });
        frame.render_widget(para, centered_area);
        return;
    }

    for rendered in &state.rendered_entries {
        lines.extend(rendered.iter().cloned());
        lines.push(Line::default());
    }

    // Bounded live tool window, rolling thinking ticker, streaming text, + braille spinner while busy
    if state.is_busy() {
        let max_w = inner.width.max(20) as usize;
        if !state.live_tools.is_empty() {
            if state.expand_tools {
                if state.live_tools.len() > LIVE_TOOL_WINDOW {
                    let all_refs: Vec<&ToolPill> = state.live_tools.iter().collect();
                    lines.push(render_expanded_tools_header(&all_refs, p));
                }
                for tool in &state.live_tools {
                    lines.push(render_tool_pill(tool, p, state.tick, None));
                }
            } else {
                let (hidden, visible) = select_live_tools(&state.live_tools, LIVE_TOOL_WINDOW);
                if !hidden.is_empty() {
                    lines.push(render_collapsed_tools_header(&hidden, p, true, max_w));
                }
                for tool in visible {
                    lines.push(render_tool_pill(tool, p, state.tick, Some(max_w)));
                }
            }
        }
        if !state.live_thought.is_empty() && state.live_text.is_empty() {
            let trimmed = state.live_thought.trim();
            let preview_lines: Vec<&str> = trimmed
                .lines()
                .filter(|l| !l.trim().is_empty())
                .rev()
                .take(2)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            if !preview_lines.is_empty() {
                let thought_w = max_w.saturating_sub(4).max(16);
                lines.push(Line::from(vec![
                    Span::styled("▎ ", Style::default().fg(p.muted)),
                    Span::styled(
                        "thinking",
                        Style::default().fg(p.muted).add_modifier(Modifier::ITALIC),
                    ),
                ]));
                for pl in preview_lines {
                    let clipped = truncate_single_line(pl.trim(), thought_w);
                    lines.push(Line::from(vec![
                        Span::styled("  ", Style::default().fg(p.muted)),
                        Span::styled(
                            clipped,
                            Style::default().fg(p.muted).add_modifier(Modifier::ITALIC),
                        ),
                    ]));
                }
            }
        }
        if !state.live_text.is_empty() {
            lines.push(Line::from(vec![
                Span::styled("▎ ", Style::default().fg(p.accent_alt)),
                Span::styled(
                    theme::harness_display(&state.harness),
                    Style::default()
                        .fg(p.accent_alt)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            render_markdown(&mut lines, &state.live_text, p);
        }
        let frame_ch = SPINNER_FRAMES[(state.tick / 2) % SPINNER_FRAMES.len()];
        let elapsed = state
            .busy_since
            .map(|t| format!("{:.1}s", t.elapsed().as_secs_f64()))
            .unwrap_or_default();
        let status = state
            .live_status
            .as_deref()
            .unwrap_or("working");
        let mut status_spans = vec![
            Span::styled(format!("{frame_ch} "), Style::default().fg(p.accent)),
            Span::styled(status.to_string(), Style::default().fg(p.text_dim)),
        ];
        if !state.live_tools.is_empty() {
            let done_count = state.live_tools.iter().filter(|t| !t.running).count();
            let total_count = state.live_tools.len();
            status_spans.push(Span::styled(
                format!(" · {done_count}/{total_count} tools"),
                Style::default().fg(p.muted),
            ));
        }
        status_spans.push(Span::styled(
            format!("  {elapsed}"),
            Style::default().fg(p.muted),
        ));
        lines.push(Line::from(status_spans));
    }

    let total_lines = wrapped_line_count(&lines, inner.width);
    let para = Paragraph::new(lines).wrap(Wrap { trim: false });
    if total_lines < inner.height {
        // Bottom-anchor conversation when it hasn't filled the viewport yet.
        let top_pad = inner.height - total_lines;
        let anchored = Rect {
            x: inner.x,
            y: inner.y.saturating_add(top_pad),
            width: inner.width,
            height: total_lines,
        };
        state.scroll = 0;
        frame.render_widget(para, anchored);
    } else {
        let max_scroll = total_lines.saturating_sub(inner.height);
        if state.auto_scroll {
            state.scroll = max_scroll;
        } else if state.scroll > max_scroll {
            state.scroll = max_scroll;
            state.auto_scroll = true;
        }
        frame.render_widget(para.scroll((state.scroll, 0)), inner);
    }
}

fn render_entry(
    lines: &mut Vec<Line<'static>>,
    entry: &EntryKind,
    p: &TuiPalette,
    expand_tools: bool,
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
            for line in body.lines() {
                lines.push(Line::from(vec![
                    Span::styled("▎ ", Style::default().fg(p.muted)),
                    Span::styled(line.to_string(), Style::default().fg(p.text_dim)),
                ]));
            }
        }
    }
}

fn truncate_single_line(raw: &str, max_chars: usize) -> String {
    let single: String = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if max_chars == 0 {
        return String::new();
    }
    let count = single.chars().count();
    if count <= max_chars {
        return single;
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = single.chars().take(max_chars - 1).collect();
    out.push('…');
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
        let frame = SPINNER_FRAMES[(tick / 2) % SPINNER_FRAMES.len()];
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

fn render_markdown(lines: &mut Vec<Line<'static>>, text: &str, p: &TuiPalette) {
    let mut in_code = false;
    for raw in text.lines() {
        if let Some(rest) = raw.trim_start().strip_prefix("```") {
            in_code = !in_code;
            if in_code {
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
            continue;
        }
        if in_code {
            lines.push(Line::from(vec![
                Span::styled("  ▎ ", Style::default().fg(p.accent).bg(p.surface_alt)),
                Span::styled(
                    format!("{raw} "),
                    Style::default().fg(p.code_fg).bg(p.surface_alt),
                ),
            ]));
            continue;
        }

        if let Some(heading) = raw.strip_prefix("### ").or_else(|| raw.strip_prefix("## ")).or_else(|| raw.strip_prefix("# ")) {
            lines.push(Line::from(vec![
                Span::styled("  ", Style::default()),
                Span::styled(
                    heading.to_string(),
                    Style::default()
                        .fg(p.accent)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            continue;
        }

        let mut spans = vec![Span::styled("  ", Style::default())];
        spans.extend(parse_inline_markdown(raw, p));
        lines.push(Line::from(spans));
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
    for h in HARNESS_REGISTRY {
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

struct SlashMatch {
    cmd: String,
    desc: String,
    harness: Option<String>,
}

fn draw_slash_hints(frame: &mut Frame, area: Rect, matches: &[SlashMatch], p: &TuiPalette) {
    frame.render_widget(Clear, area);
    let mut lines = Vec::new();
    for m in matches.iter().take(10) {
        let mut spans = vec![
            Span::styled("  ", Style::default().bg(p.surface_alt)),
            Span::styled(
                format!("{:<14}", m.cmd),
                Style::default()
                    .fg(if m.harness.is_some() { p.accent_alt } else { p.accent })
                    .bg(p.surface_alt)
                    .add_modifier(Modifier::BOLD),
            ),
        ];
        if let Some(h) = &m.harness {
            spans.push(Span::styled(
                format!("[{h}] "),
                Style::default()
                    .fg(p.accent_alt)
                    .bg(p.surface_alt)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        spans.push(Span::styled(
            format!(" {}", m.desc),
            Style::default().fg(p.text_dim).bg(p.surface_alt),
        ));
        lines.push(Line::from(spans));
    }
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(p.surface_alt)),
        area,
    );
}

fn draw_composer(frame: &mut Frame, area: Rect, state: &mut TuiState, p: &TuiPalette) {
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

    let wrap_w = (inner.width.saturating_sub(3).max(1)) as usize;
    state.composer_wrap_width = wrap_w;

    let (text_lines, total_rows, cursor_row, cursor_col) = if state.input.is_empty() {
        state.composer_scroll = 0;
        (
            vec![Line::from(vec![
                Span::styled("▎ ", Style::default().fg(bar_color).bg(p.surface)),
                Span::styled(
                    if state.dry_run {
                        "ask (dry-run preview) or type / for commands..."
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
        let visual = layout_input(&state.input, wrap_w);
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

    let vis_row = cursor_row.saturating_sub(scroll_y) as u16;
    let cx = inner.x.saturating_add(2).saturating_add(cursor_col as u16);
    let cy = inner.y.saturating_add(vis_row.min(inner.height.saturating_sub(1)));
    frame.set_cursor_position((cx.min(inner.x + inner.width.saturating_sub(1)), cy));
}

fn draw_bottom_bar(frame: &mut Frame, area: Rect, state: &TuiState, p: &TuiPalette) {
    let hints = if state.model_picker.is_some() {
        " Type to fuzzy-find · Tab filter harness · ↑/↓ select · Enter apply · Esc close"
    } else if state.is_busy() {
        " Esc cancel · Ctrl+O tools · Ctrl+P models · Ctrl+I inspector · PgUp/Dn scroll · Ctrl+C quit"
    } else if state.dry_run {
        " [DRY-RUN] Enter preview · Ctrl+O tools · Ctrl+P models · Ctrl+I inspector · /dry-run · Ctrl+C quit"
    } else {
        " Enter send · Ctrl+V image · Ctrl+O tools · Tab role · Ctrl+P models · Ctrl+I xray · Ctrl+C quit"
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
    let mut roots: Vec<(PathBuf, &'static str)> = vec![
        (dir.join(".agents").join("skills"), "workspace"),
        (dir.join(".claude").join("skills"), "workspace"),
    ];
    if let Ok(home) = std::env::var("HOME") {
        let h = PathBuf::from(home);
        roots.push((h.join(".agents").join("skills"), "agents"));
        roots.push((h.join(".claude").join("skills"), "claude"));
        roots.push((h.join(".pi").join("agent").join("skills"), "pi"));
        roots.push((h.join(".gemini").join("antigravity-cli").join("skills"), "agy"));
        roots.push((h.join(".gemini").join("antigravity-cli").join("builtin").join("skills"), "agy"));
        let plugins_dir = h.join(".gemini").join("config").join("plugins");
        if let Ok(plugins) = std::fs::read_dir(&plugins_dir) {
            for p in plugins.flatten() {
                let sdir = p.path().join("skills");
                if sdir.is_dir() {
                    roots.push((sdir, "agy-plugin"));
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (root, src) in roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let skill_md = path.join("SKILL.md");
            if !skill_md.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_string) else {
                continue;
            };
            if !seen.insert(name.clone()) {
                continue;
            }
            let desc = std::fs::read_to_string(&skill_md)
                .ok()
                .and_then(|raw| {
                    raw.lines()
                        .take(30)
                        .find_map(|l| l.trim().strip_prefix("description:"))
                        .map(|d| d.trim().trim_matches('"').trim_matches('\'').chars().take(72).collect::<String>())
                })
                .unwrap_or_default();
            out.push((name, desc, src.to_string()));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HarnessFailure {
    Auth,
    Quota,
}

fn classify_harness_failure(text: &str, footer_failed: bool) -> Option<HarnessFailure> {
    let lower = text.to_lowercase();
    let is_quota = lower.contains("resource_exhausted")
        || lower.contains("insufficient_quota")
        || lower.contains("quota exceeded")
        || lower.contains("out of quota")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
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
        "orchestrator" => "read-only planning & dispatch over handles and Marks",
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

fn build_full_context_dump_from_entries(
    entries: &[EntryKind],
    from_harness: &str,
    to_harness: &str,
) -> Option<(String, usize)> {
    let mut blocks = Vec::new();
    for entry in entries {
        match entry {
            EntryKind::User { text } => {
                blocks.push(format!("USER:\n{}", text.trim()));
            }
            EntryKind::Assistant { harness, text, .. } => {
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
        _ => "cli",
    }
}

fn harness_supports_freehand_in_tui(harness: &str) -> bool {
    matches!(harness, "morpheus" | "builtin")
}

fn harness_supports_thinking_in_tui(harness: &str) -> bool {
    matches!(harness, "morpheus" | "builtin" | "pi" | "claude" | "codex" | "opencode" | "agy")
}

fn extract_cli_session_id(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    for key in ["session_id", "sessionID", "thread_id"] {
        if let Some(s) = val.get(key).and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            return Some(s.to_string());
        }
    }
    None
}

fn extract_cli_live_events(line: &str) -> Vec<WorkerMsg> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        return Vec::new();
    };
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

fn suspend_terminal(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> io::Result<()> {
    disable_raw_mode()?;
    execute!(io::stdout(), LeaveAlternateScreen, DisableBracketedPaste)?;
    let pid = std::process::id().to_string();
    let _ = std::process::Command::new("kill")
        .args(["-TSTP", &pid])
        .status();
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
    terminal.clear()?;
    Ok(())
}

fn run_foreground_command(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    program: &str,
    args: &[String],
    dir: &PathBuf,
) -> io::Result<(String, bool)> {
    disable_raw_mode()?;
    execute!(io::stdout(), LeaveAlternateScreen, DisableBracketedPaste)?;
    let result = Command::new(program).args(args).current_dir(dir).status();
    enable_raw_mode()?;
    execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)?;
    terminal.clear()?;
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

fn login_command_for_harness(harness: &str) -> Option<(String, Vec<String>)> {
    match harness {
        "claude" => Some(("claude".into(), vec!["login".into()])),
        "codex" => Some(("codex".into(), vec!["login".into()])),
        "pi" => Some(("pi".into(), vec!["auth".into(), "login".into()])),
        "agy" => Some(("agy".into(), vec!["acp".into(), "--login".into()])),
        "opencode" => Some(("opencode".into(), vec!["auth".into(), "login".into()])),
        _ => None,
    }
}

fn copy_to_clipboard(text: &str) -> Result<&'static str, String> {
    use std::io::Write;
    for (cmd, args, label) in [
        ("wl-copy", &[][..], "wl-copy"),
        ("xclip", &["-selection", "clipboard"][..], "xclip"),
        ("xsel", &["--clipboard", "--input"][..], "xsel"),
    ] {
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
    Err("no clipboard tool found (install wl-copy, xclip, or xsel)".into())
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
            EntryKind::System { .. } => {}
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
            EntryKind::User { text } => {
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
            EntryKind::Assistant { text, .. } => {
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

enum TreeRow {
    Turn { entry_idx: usize, role: String, preview: String },
    Branch { branch_idx: usize, tab: String, turns: usize },
}

fn build_tree_rows(state: &TuiState) -> Vec<TreeRow> {
    let mut rows = Vec::new();
    for (idx, entry) in state.entries.iter().enumerate() {
        match entry {
            EntryKind::User { text } => {
                let preview: String = text
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(64)
                    .collect();
                rows.push(TreeRow::Turn {
                    entry_idx: idx,
                    role: "you".into(),
                    preview,
                });
            }
            EntryKind::Assistant { harness, text, .. } => {
                let preview: String = text
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(64)
                    .collect();
                rows.push(TreeRow::Turn {
                    entry_idx: idx,
                    role: harness.clone(),
                    preview,
                });
            }
            _ => {}
        }
    }
    for (b_idx, branch) in state.branches.iter().enumerate() {
        let turns = branch
            .entries
            .iter()
            .filter(|e| matches!(e, EntryKind::User { .. } | EntryKind::Assistant { .. }))
            .count();
        rows.push(TreeRow::Branch {
            branch_idx: b_idx,
            tab: branch.tab.clone(),
            turns,
        });
    }
    rows
}

fn handle_tree_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && key.code == KeyCode::Char('c') {
        state.tree_modal = None;
        return;
    }
    let rows = build_tree_rows(state);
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
                if !rows.is_empty() && m.selected + 1 < rows.len() {
                    m.selected += 1;
                }
            }
        }
        KeyCode::Enter => {
            let selected = state.tree_modal.as_ref().map(|m| m.selected).unwrap_or(0);
            state.tree_modal = None;
            let Some(row) = rows.get(selected) else {
                return;
            };
            match row {
                TreeRow::Turn { entry_idx, .. } => {
                    state.branches.push(SavedBranch {
                        tab: state.tab.clone(),
                        entries: state.entries.clone(),
                    });
                    let secs = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    state.tab = format!("{}-b{:x}", state.tab, secs & 0xfff);
                    state.entries.truncate(*entry_idx + 1);
                    state.rebuild_rendered_entries();
                    if let Some((dump, _)) =
                        state.build_full_context_dump(&state.harness, &state.harness)
                    {
                        state.resumed_context = Some(dump);
                    }
                    state.reset_cli_session();
                    if let Ok(mut guard) = state.warm_acp.lock() {
                        *guard = None;
                    }
                    state.refresh_meta();
                    state.prewarm_acp();
                    state.role_toast = Some(format!(
                        "branched to {} at turn #{}",
                        state.tab,
                        entry_idx + 1
                    ));
                }
                TreeRow::Branch { branch_idx, .. } => {
                    if *branch_idx < state.branches.len() {
                        let target = state.branches.remove(*branch_idx);
                        state.branches.push(SavedBranch {
                            tab: state.tab.clone(),
                            entries: state.entries.clone(),
                        });
                        state.tab = target.tab;
                        state.entries = target.entries;
                        state.rebuild_rendered_entries();
                        if let Some((dump, _)) =
                            state.build_full_context_dump(&state.harness, &state.harness)
                        {
                            state.resumed_context = Some(dump);
                        }
                        state.reset_cli_session();
                        if let Ok(mut guard) = state.warm_acp.lock() {
                            *guard = None;
                        }
                        state.refresh_meta();
                        state.prewarm_acp();
                        state.role_toast = Some(format!("switched to branch {}", state.tab));
                    }
                }
            }
        }
        _ => {}
    }
}

fn draw_tree_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    modal: &TreeModal,
    state: &TuiState,
    p: &TuiPalette,
) {
    let rows = build_tree_rows(state);
    let modal_w = ((area.width as f32 * 0.72) as u16).clamp(48, 92).min(area.width);
    let modal_h = ((area.height as f32 * 0.68) as u16).clamp(12, 26).min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(modal_w) / 2,
        y: area.y + area.height.saturating_sub(modal_h) / 2,
        width: modal_w,
        height: modal_h,
    };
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
                "   ↑/↓ navigate · Enter rewind/branch · Esc close",
                Style::default().fg(p.muted),
            ),
        ]),
        Line::default(),
    ];
    if rows.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No turns yet. Start chatting, then use /tree or /fork to branch.",
            Style::default().fg(p.muted),
        )));
    } else {
        let max_vis = inner.height.saturating_sub(2) as usize;
        let start = modal.selected.saturating_sub(max_vis.saturating_sub(1));
        for (i, row) in rows.iter().enumerate().skip(start).take(max_vis) {
            let is_sel = i == modal.selected;
            let row_bg = if is_sel { p.surface_alt } else { p.surface };
            let prefix = if is_sel { "▸ " } else { "  " };
            match row {
                TreeRow::Turn { role, preview, .. } => {
                    lines.push(Line::from(vec![
                        Span::styled(prefix, Style::default().fg(p.accent).bg(row_bg)),
                        Span::styled("├─ ", Style::default().fg(p.muted).bg(row_bg)),
                        Span::styled(
                            format!("{:<10} ", role),
                            Style::default()
                                .fg(if role == "you" { p.accent } else { p.accent_alt })
                                .bg(row_bg)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            preview.clone(),
                            Style::default()
                                .fg(if is_sel { p.text } else { p.text_dim })
                                .bg(row_bg),
                        ),
                    ]));
                }
                TreeRow::Branch { tab, turns, .. } => {
                    lines.push(Line::from(vec![
                        Span::styled(prefix, Style::default().fg(p.success).bg(row_bg)),
                        Span::styled("⎇  branch ", Style::default().fg(p.success).bg(row_bg)),
                        Span::styled(
                            format!("{tab} ({turns} turns)"),
                            Style::default()
                                .fg(if is_sel { p.text } else { p.text_dim })
                                .bg(row_bg)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]));
                }
            }
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

const SETTINGS_COUNT: usize = 11;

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
                    let available: Vec<&'static str> = HARNESS_REGISTRY
                        .iter()
                        .filter(|h| h.name != "hashmal-py" && harness_is_available(h.name))
                        .map(|h| h.name)
                        .collect();
                    if !available.is_empty() {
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
                2 => state.cycle_thinking(),
                3 => {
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
                4 => {
                    let next = match state.effective_freehand() {
                        FreehandMode::On => FreehandMode::Off,
                        FreehandMode::Off => FreehandMode::On,
                    };
                    state.freehand_override = Some(next);
                    state.save_prefs();
                }
                5 => {
                    state.model_tier = match state.model_tier {
                        ModelTier::Frontier => ModelTier::Lower,
                        ModelTier::Lower => ModelTier::Frontier,
                    };
                    state.save_prefs();
                }
                6 => {
                    let themes = available_themes(&state.dir);
                    if !themes.is_empty() {
                        let pos = themes.iter().position(|t| t == &state.palette.name).unwrap_or(0);
                        let next = &themes[(pos + 1) % themes.len()];
                        if let Ok(pal) = TuiPalette::resolve(&state.dir, Some(next)) {
                            state.palette = pal;
                            state.rebuild_rendered_entries();
                            state.save_prefs();
                        }
                    }
                }
                7 => {
                    state.dry_run = !state.dry_run;
                }
                8 => {
                    state.show_inspector = !state.show_inspector;
                    if state.show_inspector {
                        state.refresh_meta();
                    }
                }
                9 => {
                    state.show_hints = !state.show_hints;
                    state.save_prefs();
                }
                10 => {
                    state.auto_failover = !state.auto_failover;
                    state.save_prefs();
                }
                _ => {}
            }
        }
        _ => {}
    }
}

fn draw_settings_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    modal: &SettingsModal,
    state: &TuiState,
    p: &TuiPalette,
) {
    let modal_w = ((area.width as f32 * 0.62) as u16).clamp(48, 76).min(area.width);
    let modal_h = 17u16.min(area.height);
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
    let naked_val = if state.naked_archive {
        "archive (O(N^2) disk)"
    } else if state.naked_mode {
        "on (in-memory)"
    } else {
        "off"
    };
    let items: [(&str, String); SETTINGS_COUNT] = [
        ("Harness", format!("{} ({})", state.harness, execution_mode_label(&state.harness))),
        ("Role", state.role.clone()),
        ("Thinking effort", state.thinking_level.clone().unwrap_or_else(|| "off".into())),
        ("Naked mode", naked_val.into()),
        ("Freehand mode", if state.effective_freehand() == FreehandMode::On { "on (bash-only)".into() } else { "off".into() }),
        ("Model tier", theme::model_tier_label(state.model_tier).into()),
        ("Theme", state.palette.name.clone()),
        ("Dry-run preview", if state.dry_run { "on".into() } else { "off".into() }),
        ("Inspector drawer", if state.show_inspector { "on".into() } else { "off".into() }),
        ("Smart hints", if state.show_hints { "on".into() } else { "off".into() }),
        ("Quota auto-failover", if state.auto_failover { "on".into() } else { "off".into() }),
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

fn str_display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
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

        for (rel_idx, ch) in hard_line.char_indices() {
            let abs_idx = seg_start + rel_idx;
            let ch_w = char_display_width(ch);

            if cur_cols + ch_w > w && cur_cols > 0 {
                if !ch.is_whitespace() {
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
            if ch.is_whitespace() {
                last_break = Some(abs_idx + ch.len_utf8());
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
    for (rel_idx, ch) in slice.char_indices() {
        let abs_idx = line.start + rel_idx;
        if cols >= target_col {
            return abs_idx;
        }
        let ch_w = char_display_width(ch);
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

/// Word-wrap-aware line count matching `Paragraph::wrap(Wrap { trim: false })`
/// so transcript auto-scroll never under-scrolls and clips the bottom lines.
fn wrapped_line_count(lines: &[Line<'_>], width: u16) -> u16 {
    let w = (width.max(1)) as usize;
    let mut total = 0usize;
    for line in lines {
        if line.spans.is_empty() {
            total += 1;
            continue;
        }
        let mut flat = String::new();
        for span in &line.spans {
            flat.push_str(span.content.as_ref());
        }
        if flat.is_empty() {
            total += 1;
        } else {
            total += layout_input(&flat, w).len().max(1);
        }
    }
    total.min(u16::MAX as usize) as u16
}

fn handle_resume_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && key.code == KeyCode::Char('c') {
        state.resume_picker = None;
        return;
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
        KeyCode::Up => {
            if let Some(picker) = state.resume_picker.as_mut() {
                picker.selected = picker.selected.saturating_sub(1);
            }
        }
        KeyCode::Down => {
            if let Some(picker) = state.resume_picker.as_mut() {
                let len = picker.filtered(&state.session_index.sessions).len();
                if len > 0 && picker.selected + 1 < len {
                    picker.selected += 1;
                }
            }
        }
        KeyCode::Backspace => {
            if let Some(picker) = state.resume_picker.as_mut() {
                picker.query.pop();
                picker.clamp_selection(&state.session_index.sessions);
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
                picker.query.push(c);
                picker.selected = 0;
                picker.clamp_selection(&state.session_index.sessions);
            }
        }
        _ => {}
    }
}

fn draw_resume_picker(
    frame: &mut Frame,
    area: Rect,
    picker: &ResumePicker,
    index: &SessionIndex,
    current_tab: &str,
    p: &TuiPalette,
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
    let mut header_spans = vec![
        Span::styled(
            "◆ resume ",
            Style::default()
                .fg(p.accent)
                .bg(p.surface)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{count_badge}  "),
            Style::default().fg(p.muted).bg(p.surface),
        ),
        Span::styled(
            if picker.source_filter.is_none() {
                " ALL "
            } else {
                " all "
            },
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
        header_spans.push(Span::styled(" ", Style::default().bg(p.surface)));
        header_spans.push(Span::styled(
            format!(" {label} "),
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

    let search_line = Line::from(vec![
        Span::styled("▎ ", Style::default().fg(p.accent).bg(p.surface_alt)),
        if picker.query.is_empty() {
            Span::styled(
                "type to fuzzy-find (e.g. pi/, auth, nix) · Tab filters harness",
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

    let items = picker.filtered(&index.sessions);
    let max_rows = chunks[3].height as usize;
    let scroll_offset = if picker.selected >= max_rows {
        picker.selected + 1 - max_rows
    } else {
        0
    };

    let mut rows: Vec<Line<'static>> = Vec::new();
    if items.is_empty() && index.scanning {
        rows.push(Line::from(Span::styled(
            "  ⠋ scanning Morpheus tabs & foreign sessions...",
            Style::default().fg(p.accent).bg(p.surface),
        )));
    } else if items.is_empty() {
        rows.push(Line::from(Span::styled(
            "  no matching sessions found",
            Style::default().fg(p.muted).bg(p.surface),
        )));
    } else {
        for (rel_idx, item) in items.iter().skip(scroll_offset).take(max_rows).enumerate() {
            let abs_idx = scroll_offset + rel_idx;
            let is_sel = abs_idx == picker.selected;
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

    let cx = chunks[1]
        .x
        .saturating_add(2)
        .saturating_add(picker.query.chars().count() as u16);
    frame.set_cursor_position((cx.min(chunks[1].x + chunks[1].width.saturating_sub(1)), chunks[1].y));
}

fn handle_picker_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('p')) {
        state.model_picker = None;
        return;
    }

    match key.code {
        KeyCode::Esc => {
            state.model_picker = None;
        }
        KeyCode::Tab => {
            if let Some(picker) = state.model_picker.as_mut() {
                picker.cycle_harness_filter();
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
                picker.query.pop();
                picker.clamp_selection();
            }
        }
        KeyCode::Enter => {
            let chosen = state.model_picker.as_ref().and_then(|picker| {
                let items = picker.filtered();
                items.get(picker.selected).map(|m| ModelChoice {
                    harness: m.harness.clone(),
                    adapter_tier: m.adapter_tier,
                    model_id: m.model_id.clone(),
                    provider: m.provider.clone(),
                    tier: m.tier,
                    source: m.source.clone(),
                })
            });
            state.model_picker = None;
            if let Some(choice) = chosen {
                state.apply_model_choice(choice);
            }
        }
        KeyCode::Char(c) if !ctrl => {
            if let Some(picker) = state.model_picker.as_mut() {
                picker.query.push(c);
                picker.selected = 0;
                picker.clamp_selection();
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
    let mut filter_spans = vec![
        Span::styled(
            "◆ models  ",
            Style::default()
                .fg(p.accent)
                .bg(p.surface)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            if picker.harness_filter.is_none() {
                " ALL "
            } else {
                " all "
            },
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
        filter_spans.push(Span::styled(" ", Style::default().bg(p.surface)));
        filter_spans.push(Span::styled(
            format!(" {h} "),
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
    let search_line = Line::from(vec![
        Span::styled("▎ ", Style::default().fg(p.accent).bg(p.surface_alt)),
        if picker.query.is_empty() {
            Span::styled(
                "type to fuzzy-find (e.g. opus, pi/, kimi) · Tab filters harness",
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
                        .fg(if is_sel { p.text } else { p.text_dim })
                        .bg(row_bg)
                        .add_modifier(if is_sel { Modifier::BOLD } else { Modifier::empty() }),
                ),
                Span::styled(
                    format!(" {:<8}", tier_label),
                    Style::default().fg(tier_color).bg(row_bg),
                ),
                Span::styled(
                    format!("  {}", execution_mode_label(&item.harness)),
                    Style::default().fg(p.muted).bg(row_bg),
                ),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(rows), chunks[3]);

    // Position cursor inside the search box
    let cx = chunks[1]
        .x
        .saturating_add(2)
        .saturating_add(picker.query.chars().count() as u16);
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
    let cand_chars: Vec<char> = cand_lower.chars().collect();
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

        // Fall back to ordered subsequence match.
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
            classify_harness_failure("Here is your refactored Rust function.", false),
            None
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
        render_entry(&mut folded, &entry, &p, false);
        let mut expanded = Vec::new();
        render_entry(&mut expanded, &entry, &p, true);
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
}
