//! Morpheus Ratatui control pane.
//!
//! Inspired by OpenCode and Oh-My-Pi: calm surface tinting, crisp 1-cell left
//! accent bars (`▎`), compact single-line tool pills, markdown rendering, a
//! toggleable X-ray inspector drawer (`Ctrl+I`), live slash-command hints, and
//! seamless TOML theming (`/theme <name>`).

mod clipboard;
mod emblem;
mod layout;
mod markdown;
mod selection;
#[cfg(test)]
mod tests;
mod wrap;

use self::clipboard::*;
use self::emblem::*;
use self::layout::*;
use self::markdown::Markdown;
use self::selection::*;

use crate::commands::{self, CliError};
use crate::plan_turn::{
    classify_orchestrator_reply, decision, final_answer_is_usable, is_builtin_harness,
    operator_reason, orchestrator_preamble, plan_blocked_message, plan_direct_answer_prompt,
    plan_outcome_tone, plan_repair_decision, plan_reply_gate, OrchestratorAction, PlanMode,
    PlanRepairDecision, PlanReplyGate, PlanTone, SubprocessPlanRunner, MAX_PLAN_REPAIRS,
    PLAN_DEGRADED_FAILED_NOTE, PLAN_DEGRADED_NOTE,
};
use crate::theme::{self, RunStats};
use crate::tui_theme::{available_themes, TuiPalette};
use crate::App;
use crossterm::cursor;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseButton,
    MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement, EnterAlternateScreen,
    LeaveAlternateScreen,
};
use morpheus_core::{
    AdapterTier, BudgetMeterMode, EdgMode, FreehandMode, Grant, MarkState, ModelTier, PolicyAxes,
    ReceiptsMode, RefusalReason,
};
use morpheus_runtime::acp::AcpResume;
use morpheus_runtime::builtin_loop::{
    preview_builtin_turn, run_builtin_loop, BuiltinEvent, BuiltinLoopRequest, EventSink,
    SteerMailbox,
};
use morpheus_runtime::diagnostics::{
    self as diagnostics, DiagnosticContext, DiagnosticEventKind, IssueKind, MAX_ISSUE_BODY_BYTES,
};
use morpheus_runtime::issues::{
    self as issues, AuthStatus, CreatedComment, CreatedIssue, IssueError, IssueTarget, RemoteIssue,
};
use morpheus_runtime::keybindings::{
    self as keys, Context as KeyContext, KeyEvent as BindingKey, Keymap,
};
use morpheus_runtime::models::{
    default_model_for_harness, default_model_with, discover_models_with,
};
use morpheus_runtime::plan::{
    execute_plan, render_results_block, strip_plan_blocks, validate_plan, PlanOutcome, PlanParse,
    PlanStep, TeamPlan, DEFAULT_PLAN_STEP_TIMEOUT_MS, MAX_PLAN_STEPS, MAX_PLAN_STEP_TIMEOUT_MS,
};
use morpheus_runtime::profiles::{workspace_mask, RoleProfile};
use morpheus_runtime::providers::{provider_for, ProviderConfig};
use morpheus_runtime::sessions::{
    append_morpheus_transcript_message, discover_resumable_sessions_streaming_with_cache,
    extract_conversation_replay, resume_foreign_session, search_session_content,
    session_search_text, PreviewMessage, PreviewRole, ReplayToolCall, ResumableSession,
    SessionSource, HANDOFF_MAX_USER_MESSAGES,
};
use morpheus_runtime::team as team_config;
use morpheus_runtime::{
    acp_command_for, acp_permission_args_for, adapter_for, all_harness_specs,
    detect_image_media_type, encode_base64, image_extension_for_mime, is_acp_harness,
    read_only_native_tools, reload_custom_harnesses, run_acp_logout, save_user_harness_manifest,
    AcpCancelHandle, AcpEvent, AcpPermissionAnswer, AcpPermissionRequest, AcpSession,
    AgentSteerMap, CodexCancelHandle, CodexSession, ContextUsage, DispatchConfig, DispatchEvent,
    DispatchTarget, HandoffMessage, HarnessManifest, HarnessPermissionsManifest, ImagePart,
    McpConfigFile, McpManager, McpRegistry, McpServer, McpTransport, MorpheusEngine,
    PermissionPosture, PlanJournal, PlanRun, PlanRunStatus, RowKind, RuntimeError, ShapeAccounting,
    MAX_IMAGE_ATTACHMENT_BYTES,
};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use ratatui::{Frame, Terminal};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const LIVE_TOOL_WINDOW: usize = 4;
const FOLD_TOOL_THRESHOLD: usize = 2;
/// How much of a turn's reasoning stream is kept for the saved entry. The live
/// view shows a much smaller rolling tail; this is what survives the turn.
const TURN_THOUGHT_MAX_BYTES: usize = 32 * 1024;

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
    ("/steer", "[msg]  redirect the running turn (built-in: next step; external: interrupts the current step)"),
    ("/force", "[msg]  interrupt the active turn and send now (Ctrl+S / Alt+Enter)"),
    ("/fork", "[name]  branch current conversation into a new tab"),
    ("/tree", "browse full history & branches; type to fuzzy-find a jump point, Enter to rewind or switch"),
    ("/compact", "[focus]  compact context & reset warm session to free tokens"),
    ("/copy", "copy last assistant reply to clipboard"),
    ("/image", "[path|clear]  attach an image file (or press Ctrl+V to paste from clipboard)"),
    ("/export", "[path]  export conversation transcript to Markdown"),
    ("/bug", "<description>  review & submit a privacy-preserving diagnostic issue"),
    ("/git_issue", "<description>  same review pane; title uses the [issue] prefix"),
    ("/name", "<name>  rename the current session tab"),
    ("/settings", "interactive TUI settings editor"),
    ("/mouse", "[on|off]  toggle terminal mouse capture (on by default; off = native text select/copy)"),
    ("/permission", "[reject|ask|allow]  tool authority posture (allow = YOLO auto-approve)"),
    ("/profile", "[name]  switch or create an isolated memory profile (remembered per dir)"),
    ("/team", "[slot] [harness/model|clear]  configure orchestrator team in modal (Ctrl+G / Alt+T)"),
    ("/skills", "[query] · show <name> · use <name> · clear  list/borrow harness skills"),
    ("/rules", "show absorbed project instruction files (AGENTS.md, CLAUDE.md, GEMINI.md, ...)"),
    ("/mcp", "[list|tools|show|add|remove|import|enable|disable|reload]  MCP servers from every harness"),
    ("/diff", "[staged|stat|turn [n]|checkpoint [id]|<ref>]  colorized git diff in-pane"),
    ("/undo", "[list|<id|n>]  restore working tree to a per-turn git checkpoint (pairs the transcript when it can)"),
    ("/rewind", "[list|<id|n>]  atomic: restore files AND drop that turn onward (refuses if unpaired)"),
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
    ("/keybindings", "[reload]  show or reload global keybindings"),
    ("/swap", "<harness>  switch harness (seals HandoffPacket mid-thread)"),
    ("/inspect", "toggle right-side Grant/Ledger/Models inspector"),
    ("/agents", "open the live sub-agent monitor (Alt+A)"),
    ("/plan", "[runs|list|resume [id]] review a pending plan, list durable runs, or resume one"),
    ("/dry-run", "toggle pre-flight gate & preview mode"),
    ("/provider", "<name>  BYOK provider for built-in loop"),
    ("/base-url", "<url>  provider base URL override"),
    ("/verify", "<crate> <lock>  run in-process Edelweiss check"),
    ("/status", "workspace, harnesses, ledger & marks summary"),
    ("/profiles", "show roles and what each role can do"),
    ("/ledger", "[n]  recent hash-chained Sight ledger rows"),
    ("/cards", "[query]  list or search Mark-promoted cards"),
    ("/learn", "<text>  remember a note · mark=REF [model=auto|ID]  card a Mark"),
    ("/unlearn", "[slug|last]  forget a card; the ledger Mark stays"),
    ("/marks", "recent Mark and verification rows"),
    ("/clear", "clear viewport transcript"),
    ("/help", "show keybindings and commands"),
    ("/quit", "exit Morpheus"),
];

#[derive(Debug, Clone)]
enum EntryKind {
    User {
        text: String,
        /// Full expanded user text (with any large pasted blocks expanded) when
        /// different from the compact display `text`. Used by handoff, full
        /// context dump, export, and compaction so pasted payloads are never
        /// lost behind `[pasted text #N · M lines]` placeholders.
        expanded: Option<String>,
    },
    Assistant {
        harness: String,
        text: String,
        tools: Vec<ToolPill>,
        footer: String,
        /// The model's reasoning stream for this turn, kept so it stays
        /// readable after the turn ends. Rendered collapsed by default.
        thought: Option<String>,
    },
    Refusal {
        reason: String,
        detail: String,
        ledger: Option<String>,
        hint: String,
    },
    /// A parsed team plan, rendered as a card instead of echoing the raw
    /// `morpheus-plan` JSON. `state` tracks the operator's decision.
    Plan {
        plan: TeamPlan,
        state: PlanCardState,
    },
    System {
        title: String,
        body: String,
        tone: SystemTone,
    },
    /// Historical user turn replayed natively from a `.jsonl` session.
    /// Display-only for ordinary prompts, but explicitly carried by handoffs,
    /// `/compact`, naked switches, and branch context dumps.
    ReplayedUser { text: String, in_handoff: bool },
    /// Historical assistant turn replayed natively from a `.jsonl` session
    /// (with full markdown, collapsible tool pills, and metadata footer).
    /// Display-only for ordinary prompts, but explicitly carried by handoffs,
    /// `/compact`, naked switches, and branch context dumps.
    ReplayedAssistant {
        harness: String,
        text: String,
        tools: Vec<ToolPill>,
        footer: String,
        thought: Option<String>,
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

/// Operator decision on a proposed plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlanCardState {
    /// Waiting for the operator: accept, edit, or refuse.
    Proposed,
    /// Accepted and handed to the plan runner.
    Accepted,
    /// Refused (or cancelled) without dispatching anything.
    Refused,
}

/// One editable field in the plan review pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlanFocus {
    Goal,
    MaxRounds,
    MaxParallel,
    StepId,
    StepRole,
    StepTask,
    StepTimeout,
    StepDepends,
    StepReadOnly,
    StepRepair,
    StepRepairs,
}

impl PlanFocus {
    /// Focus order used by Tab/BackTab. Step fields repeat for each step; the
    /// plan-level fields are visited once.
    const ORDER: [Self; 11] = [
        Self::Goal,
        Self::MaxRounds,
        Self::MaxParallel,
        Self::StepId,
        Self::StepRole,
        Self::StepTask,
        Self::StepTimeout,
        Self::StepDepends,
        Self::StepReadOnly,
        Self::StepRepair,
        Self::StepRepairs,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Goal => "goal",
            Self::MaxRounds => "max rounds",
            Self::MaxParallel => "max parallel",
            Self::StepId => "step id",
            Self::StepRole => "role",
            Self::StepTask => "task",
            Self::StepTimeout => "max (s)",
            Self::StepDepends => "depends on",
            Self::StepReadOnly => "read-only",
            Self::StepRepair => "repair",
            Self::StepRepairs => "repairs",
        }
    }

    fn is_plan_level(self) -> bool {
        matches!(self, Self::Goal | Self::MaxRounds | Self::MaxParallel)
    }

    fn is_toggle(self) -> bool {
        matches!(self, Self::StepReadOnly | Self::StepRepair)
    }
}

/// A small grapheme-safe-enough inline editor used by both the plan pane and
/// the agent steer box. Text is stored as chars so cursor moves cannot split a
/// UTF-8 code point.
#[derive(Debug, Clone, Default)]
struct InlineEditor {
    chars: Vec<char>,
    cursor: usize,
}

impl InlineEditor {
    fn new(value: &str) -> Self {
        let chars: Vec<char> = value.chars().collect();
        Self {
            cursor: chars.len(),
            chars,
        }
    }

    fn text(&self) -> String {
        self.chars.iter().collect()
    }

    fn insert_char(&mut self, ch: char) {
        self.chars.insert(self.cursor, ch);
        self.cursor += 1;
    }

    fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.chars.remove(self.cursor);
        }
    }

    fn delete_forward(&mut self) {
        if self.cursor < self.chars.len() {
            self.chars.remove(self.cursor);
        }
    }

    fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    fn move_right(&mut self) {
        if self.cursor < self.chars.len() {
            self.cursor += 1;
        }
    }

    fn move_home(&mut self) {
        self.cursor = 0;
    }

    fn move_end(&mut self) {
        self.cursor = self.chars.len();
    }

    fn delete_word_back(&mut self) {
        while self.cursor > 0 && self.chars[self.cursor - 1].is_whitespace() {
            self.backspace();
        }
        while self.cursor > 0 && !self.chars[self.cursor - 1].is_whitespace() {
            self.backspace();
        }
    }

    fn kill_to_start(&mut self) {
        self.chars.drain(..self.cursor);
        self.cursor = 0;
    }

    /// Byte offset of the cursor in [`Self::text`], for cursor-to-visual maps.
    fn cursor_byte(&self) -> usize {
        self.chars
            .iter()
            .take(self.cursor)
            .map(|c| c.len_utf8())
            .sum()
    }
}

/// The plan review pane: a focused, editable view of the pending plan. It is
/// deliberately a pane, not a one-shot prompt, because operators usually want
/// to fix one step after reading the whole shape.
#[derive(Debug, Clone)]
struct PlanPane {
    selected: usize,
    focus: PlanFocus,
    editor: Option<(PlanFocus, InlineEditor)>,
    status: Option<(String, bool)>,
}

impl PlanPane {
    fn new() -> Self {
        Self {
            selected: 0,
            focus: PlanFocus::StepId,
            editor: None,
            status: None,
        }
    }

    fn set_status(&mut self, message: impl Into<String>, ok: bool) {
        self.status = Some((message.into(), ok));
    }
}

/// One sub-agent visible in the monitor.
#[derive(Debug, Clone)]
enum AgentRunState {
    Pending,
    /// A dispatch was requested. The child has not connected or produced any
    /// text/tool event yet, so this is not evidence that it is executing.
    Starting {
        started: Instant,
    },
    Running {
        started: Instant,
    },
    Done {
        status: String,
        is_error: bool,
        duration_ms: u64,
    },
    Skipped {
        reason: String,
    },
}

impl AgentRunState {
    fn glyph(&self) -> &'static str {
        match self {
            Self::Pending => "○",
            Self::Starting { .. } => "◌",
            Self::Running { .. } => "●",
            Self::Done {
                is_error: false, ..
            } => "✓",
            Self::Done { is_error: true, .. } => "✗",
            Self::Skipped { .. } => "–",
        }
    }

    fn label(&self) -> String {
        match self {
            Self::Pending => "pending".into(),
            Self::Starting { started } => {
                format!("starting · {:.1}s", started.elapsed().as_secs_f64())
            }
            Self::Running { started, .. } => {
                format!("running · {:.1}s", started.elapsed().as_secs_f64())
            }
            Self::Done {
                status,
                duration_ms,
                ..
            } => {
                if *duration_ms >= 1_000 {
                    format!("{status} · {:.1}s", *duration_ms as f64 / 1000.0)
                } else {
                    format!("{status} · {duration_ms}ms")
                }
            }
            Self::Skipped { reason } => format!("skipped · {reason}"),
        }
    }

    fn is_running(&self) -> bool {
        matches!(self, Self::Starting { .. } | Self::Running { .. })
    }
}

#[derive(Debug, Clone)]
struct AgentTool {
    tool: String,
    summary: String,
    is_error: bool,
    running: bool,
    started_at: Option<Instant>,
    duration_ms: Option<u64>,
}

#[derive(Debug, Clone)]
struct AgentView {
    connected: bool,
    last_output: Option<Instant>,
    id: String,
    role: String,
    harness: String,
    model: String,
    task: String,
    state: AgentRunState,
    output: String,
    tools: Vec<AgentTool>,
    steers: Vec<String>,
    runs: u32,
    /// This agent's own output scroll offset. Kept per agent so switching
    /// tabs preserves where each stream was being read (MASTER_PLAN §5.3).
    scroll: usize,
    /// This agent's own follow-tail mode. New agents follow by default.
    follow: bool,
    /// Monotonic counter bumped whenever `output` changes. The render cache
    /// key includes it so an idle frame never re-parses Markdown.
    output_version: u64,
    /// Markdown rendering for the last (output_version, width) pair.
    render_cache: Option<RenderedAgentOutput>,
    #[cfg(test)]
    render_builds: u64,
}

/// A rendered sub-agent output stream. `lines` are logical Markdown lines;
/// `Paragraph::wrap` still soft-wraps them at the inspector width, while
/// `total_rows` is the exact wrapped row count used by the scroll indicator.
#[derive(Debug, Clone, Default)]
struct RenderedAgentOutput {
    output_version: u64,
    width: u16,
    total_rows: usize,
    lines: Vec<Line<'static>>,
}

impl AgentView {
    /// Promote a not-yet-observed worker to `Running`. Only a text or tool
    /// event calls this: it is the evidence that the child is executing.
    fn observe_activity(&mut self) {
        match self.state {
            AgentRunState::Starting { started } => {
                self.state = AgentRunState::Running { started };
            }
            AgentRunState::Pending => {
                self.state = AgentRunState::Running {
                    started: Instant::now(),
                };
            }
            _ => {}
        }
    }

    fn activity(&self) -> String {
        match self.state {
            AgentRunState::Starting { started } => format!(
                "dispatch requested · worker startup unconfirmed · {}s elapsed",
                started.elapsed().as_secs()
            ),
            AgentRunState::Running { started } => match self.last_output {
                Some(when) => format!("last text or tool event {}s ago", when.elapsed().as_secs()),
                None if self.connected => format!(
                    "worker connected · no text or tools yet · {}s elapsed",
                    started.elapsed().as_secs()
                ),
                None => format!(
                    "waiting for worker signal · {}s elapsed",
                    started.elapsed().as_secs()
                ),
            },
            _ => self.state.label(),
        }
    }

    fn new(id: impl Into<String>, role: impl Into<String>, task: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            role: role.into(),
            harness: String::new(),
            model: String::new(),
            task: task.into(),
            state: AgentRunState::Pending,
            connected: false,
            last_output: None,
            output: String::new(),
            tools: Vec::new(),
            steers: Vec::new(),
            runs: 0,
            scroll: 0,
            follow: true,
            output_version: 0,
            render_cache: None,
            #[cfg(test)]
            render_builds: 0,
        }
    }
}

/// Live sub-agent monitor. Plan steps are preloaded as tabs; built-in
/// `dispatch` children appear on their first `Started` event.
#[derive(Debug, Clone, Default)]
struct AgentsPane {
    open: bool,
    agents: Vec<AgentView>,
    selected: usize,
    steering: Option<InlineEditor>,
}

/// Keep one tab's streamed output bounded; finished output is capped too.
const AGENT_OUTPUT_MAX_BYTES: usize = 256 * 1024;

impl AgentsPane {
    fn clear(&mut self) {
        self.agents.clear();
        self.selected = 0;
        self.steering = None;
    }

    /// Palette-derived spans are baked into the rendered cache; drop every
    /// cache when the active theme changes so a stale color never persists.
    fn invalidate_render_caches(&mut self) {
        for agent in &mut self.agents {
            agent.render_cache = None;
        }
    }

    /// Replace the tabs with one per plan step, preserving the pane's open
    /// state. Called when a validated plan is accepted.
    fn load_plan(&mut self, plan: &TeamPlan) {
        let open = self.open;
        self.clear();
        self.open = open;
        self.agents = plan
            .steps
            .iter()
            .map(|step| AgentView::new(step.id.clone(), step.role.clone(), step.task.clone()))
            .collect();
    }

    /// Seed the tabs from a durable run, marking steps the journal already
    /// completed so a resumed run does not look like it re-ran them.
    fn load_run(&mut self, run: &PlanRun) {
        self.load_plan(&run.plan);
        for completed in &run.completed_steps {
            if let Some(agent) = self
                .agents
                .iter_mut()
                .find(|agent| agent.id == completed.id)
            {
                agent.output = completed.output.clone();
                agent.output_version = agent.output_version.saturating_add(1);
                agent.state = AgentRunState::Done {
                    status: completed.status.clone(),
                    is_error: completed.is_error,
                    duration_ms: 0,
                };
                agent.runs = run
                    .step(&completed.id)
                    .map(|step| step.attempts.len() as u32)
                    .unwrap_or(0);
            }
        }
    }

    fn current(&self) -> Option<&AgentView> {
        self.agents.get(self.selected)
    }

    fn current_id(&self) -> Option<String> {
        self.current().map(|agent| agent.id.clone())
    }

    fn select(&mut self, index: usize) {
        if self.agents.is_empty() {
            self.selected = 0;
        } else {
            self.selected = index.min(self.agents.len() - 1);
        }
    }

    fn select_next(&mut self, forward: bool) {
        if self.agents.is_empty() {
            return;
        }
        let len = self.agents.len();
        self.selected = if forward {
            (self.selected + 1) % len
        } else {
            (self.selected + len - 1) % len
        };
    }

    /// Scroll the selected agent's own output view and leave follow mode.
    /// Because the offset lives on the `AgentView`, switching tabs keeps the
    /// other tabs' reading positions intact.
    fn scroll_selected(&mut self, delta: isize) {
        if let Some(agent) = self.agents.get_mut(self.selected) {
            if delta < 0 {
                agent.scroll = agent.scroll.saturating_sub(delta.unsigned_abs());
            } else {
                agent.scroll = agent.scroll.saturating_add(delta as usize);
            }
            agent.follow = false;
        }
    }

    fn follow_selected(&mut self, follow: bool) {
        if let Some(agent) = self.agents.get_mut(self.selected) {
            agent.follow = follow;
        }
    }

    fn toggle_selected_follow(&mut self) {
        if let Some(agent) = self.agents.get_mut(self.selected) {
            agent.follow = !agent.follow;
        }
    }

    fn jump_selected_top(&mut self) {
        if let Some(agent) = self.agents.get_mut(self.selected) {
            agent.scroll = 0;
            agent.follow = false;
        }
    }

    fn ensure_agent(&mut self, id: &str, role: &str) -> usize {
        if let Some(index) = self.agents.iter().position(|agent| agent.id == id) {
            return index;
        }
        self.agents.push(AgentView::new(
            id.to_string(),
            role.to_string(),
            String::new(),
        ));
        self.agents.len() - 1
    }

    /// Resolve every tab that still claims to be running. Used when a turn is
    /// cancelled and its event channel is dropped: the operator must never see
    /// a spinner for an agent that will never report again.
    fn mark_cancelled(&mut self, reason: &str) {
        for agent in &mut self.agents {
            match &agent.state {
                AgentRunState::Starting { started } | AgentRunState::Running { started } => {
                    let duration_ms = started.elapsed().as_millis() as u64;
                    agent.state = AgentRunState::Done {
                        status: reason.to_string(),
                        is_error: true,
                        duration_ms,
                    };
                }
                _ => {}
            }
            for pill in &mut agent.tools {
                if pill.running {
                    pill.running = false;
                    pill.duration_ms = pill
                        .started_at
                        .map(|started| started.elapsed().as_millis() as u64);
                }
            }
        }
    }

    fn push_steer(&mut self, id: &str, text: String) {
        if let Some(agent) = self.agents.iter_mut().find(|agent| agent.id == id) {
            agent.steers.push(text);
            if agent.steers.len() > 12 {
                agent.steers.remove(0);
            }
            // The queued steer is about to change this agent's stream; follow
            // that agent's tail so its delivery is visible.
            agent.follow = true;
        }
    }

    fn apply(&mut self, event: DispatchEvent) {
        match event {
            DispatchEvent::Connected { id } => {
                if let Some(agent) = self.agents.iter_mut().find(|a| a.id == id) {
                    agent.connected = true;
                    if let AgentRunState::Starting { started } = agent.state {
                        agent.state = AgentRunState::Running { started };
                    }
                }
            }
            DispatchEvent::Started {
                id,
                role,
                harness,
                model,
                task,
            } => {
                let first_tab = self.agents.is_empty();
                let index = self.ensure_agent(&id, &role);
                let agent = &mut self.agents[index];
                agent.role = role;
                agent.harness = harness;
                agent.model = model;
                agent.task = task;
                agent.runs = agent.runs.saturating_add(1);
                agent.output.clear();
                agent.output_version = agent.output_version.saturating_add(1);
                agent.connected = false;
                agent.last_output = None;
                agent.tools.clear();
                agent.state = AgentRunState::Starting {
                    started: Instant::now(),
                };
                // A restart resets only this agent's own view; other tabs keep
                // their scroll and follow state.
                agent.scroll = 0;
                agent.follow = true;
                if first_tab {
                    self.selected = index;
                }
            }
            DispatchEvent::Tool {
                id,
                tool,
                summary,
                is_error,
            } => {
                let index = self.ensure_agent(&id, "");
                let agent = &mut self.agents[index];
                if matches!(
                    agent.state,
                    AgentRunState::Done { .. } | AgentRunState::Skipped { .. }
                ) {
                    return;
                }
                agent.observe_activity();
                agent.last_output = Some(Instant::now());
                match is_error {
                    None => agent.tools.push(AgentTool {
                        tool,
                        summary,
                        is_error: false,
                        running: true,
                        started_at: Some(Instant::now()),
                        duration_ms: None,
                    }),
                    Some(is_error) => {
                        if let Some(pill) = agent
                            .tools
                            .iter_mut()
                            .rev()
                            .find(|pill| pill.tool == tool && pill.running)
                        {
                            pill.running = false;
                            pill.is_error = is_error;
                            if !summary.is_empty() && pill.summary != summary {
                                pill.summary.push_str(" → ");
                                pill.summary.push_str(&summary);
                            }
                            pill.duration_ms = pill
                                .started_at
                                .map(|started| started.elapsed().as_millis() as u64);
                        } else {
                            agent.tools.push(AgentTool {
                                tool,
                                summary,
                                is_error,
                                running: false,
                                started_at: None,
                                duration_ms: None,
                            });
                        }
                    }
                }
                if agent.tools.len() > 24 {
                    agent.tools.remove(0);
                }
            }
            DispatchEvent::Text { id, text } => {
                let index = self.ensure_agent(&id, "");
                let agent = &mut self.agents[index];
                if matches!(
                    agent.state,
                    AgentRunState::Done { .. } | AgentRunState::Skipped { .. }
                ) {
                    return;
                }
                agent.observe_activity();
                agent.last_output = Some(Instant::now());
                agent.output.push_str(&text);
                agent.output_version = agent.output_version.saturating_add(1);
                if clamp_agent_output(&mut agent.output) {
                    agent.output_version = agent.output_version.saturating_add(1);
                }
            }
            DispatchEvent::Finished {
                id,
                status,
                output,
                is_error,
                duration_ms,
            } => {
                let index = self.ensure_agent(&id, "");
                let agent = &mut self.agents[index];
                if !output.trim().is_empty() {
                    agent.output = output;
                    agent.output_version = agent.output_version.saturating_add(1);
                    if clamp_agent_output(&mut agent.output) {
                        agent.output_version = agent.output_version.saturating_add(1);
                    }
                }
                for pill in &mut agent.tools {
                    if pill.running {
                        pill.running = false;
                        pill.duration_ms = pill
                            .started_at
                            .map(|started| started.elapsed().as_millis() as u64);
                    }
                }
                agent.state = AgentRunState::Done {
                    status,
                    is_error,
                    duration_ms,
                };
            }
        }
    }

    /// A cancelled or blocked plan never emits a `Finished` for the child that
    /// was killed or the steps that never started. Resolve those tabs honestly.
    fn finish_plan(&mut self, outcome: &PlanOutcome, cancelled: bool) {
        let reason = outcome
            .stopped
            .as_deref()
            .unwrap_or(if cancelled { "cancelled" } else { "not run" })
            .to_string();
        for agent in &mut self.agents {
            match &agent.state {
                AgentRunState::Starting { started } | AgentRunState::Running { started } => {
                    let duration = started.elapsed().as_millis() as u64;
                    agent.state = AgentRunState::Done {
                        status: if cancelled {
                            "cancelled".to_string()
                        } else {
                            reason.clone()
                        },
                        is_error: true,
                        duration_ms: duration,
                    };
                }
                AgentRunState::Pending => {
                    agent.state = AgentRunState::Skipped {
                        reason: reason.clone(),
                    };
                }
                _ => {}
            }
            for pill in &mut agent.tools {
                if pill.running {
                    pill.running = false;
                }
            }
        }
    }

    fn finish_blocked(&mut self, reason: &str) {
        for agent in &mut self.agents {
            agent.state = AgentRunState::Skipped {
                reason: reason.to_string(),
            };
            for pill in &mut agent.tools {
                pill.running = false;
            }
        }
    }
}

fn clamp_agent_output(output: &mut String) -> bool {
    if output.len() <= AGENT_OUTPUT_MAX_BYTES {
        return false;
    }
    let mut start = output.len() - AGENT_OUTPUT_MAX_BYTES / 2;
    while start < output.len() && !output.is_char_boundary(start) {
        start += 1;
    }
    output.drain(..start);
    true
}

fn next_plan_focus(current: PlanFocus, forward: bool) -> PlanFocus {
    let index = PlanFocus::ORDER
        .iter()
        .position(|focus| *focus == current)
        .unwrap_or(0);
    let len = PlanFocus::ORDER.len();
    if forward {
        PlanFocus::ORDER[(index + 1) % len]
    } else {
        PlanFocus::ORDER[(index + len - 1) % len]
    }
}

fn plan_focus_value(plan: &TeamPlan, step_index: usize, focus: PlanFocus) -> String {
    let step = plan.steps.get(step_index);
    match focus {
        PlanFocus::Goal => plan.goal.clone(),
        PlanFocus::MaxRounds => plan.max_rounds.to_string(),
        PlanFocus::MaxParallel => plan.max_parallel.to_string(),
        PlanFocus::StepId => step.map(|step| step.id.clone()).unwrap_or_default(),
        PlanFocus::StepRole => step.map(|step| step.role.clone()).unwrap_or_default(),
        PlanFocus::StepTask => step.map(|step| step.task.clone()).unwrap_or_default(),
        PlanFocus::StepTimeout => step
            .and_then(|step| step.timeout_ms)
            .map(|ms| (ms / 1_000).to_string())
            .unwrap_or_default(),
        PlanFocus::StepDepends => step
            .map(|step| step.depends_on.join(", "))
            .unwrap_or_default(),
        PlanFocus::StepReadOnly => step
            .map(|step| step.read_only.to_string())
            .unwrap_or_default(),
        PlanFocus::StepRepair => step.map(|step| step.repair.to_string()).unwrap_or_default(),
        PlanFocus::StepRepairs => step
            .and_then(|step| step.repairs.clone())
            .unwrap_or_default(),
    }
}

fn parse_plan_bool(raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "on" | "yes" | "1" => Ok(true),
        "false" | "off" | "no" | "0" | "" => Ok(false),
        other => Err(format!("expected true/false, got {other:?}")),
    }
}

/// Apply one field edit to a plan. The caller validates the result; this
/// function only guarantees the edited field itself is well-formed.
fn apply_plan_field(
    plan: &mut TeamPlan,
    step_index: usize,
    focus: PlanFocus,
    raw: &str,
) -> Result<(), String> {
    match focus {
        PlanFocus::Goal => {
            if raw.trim().is_empty() {
                return Err("plan goal must not be empty".into());
            }
            plan.goal = raw.to_string();
        }
        PlanFocus::MaxRounds => {
            plan.max_rounds = raw
                .trim()
                .parse::<u8>()
                .map_err(|_| "max rounds must be an integer".to_string())?;
        }
        PlanFocus::MaxParallel => {
            let value = raw
                .trim()
                .parse::<usize>()
                .map_err(|_| "max parallel must be an integer".to_string())?;
            plan.max_parallel = value.max(1);
        }
        PlanFocus::StepId => {
            let new_id = raw.trim();
            if new_id.is_empty() {
                return Err("step id must not be empty".into());
            }
            let old_id = plan
                .steps
                .get(step_index)
                .ok_or_else(|| "no plan step selected".to_string())?
                .id
                .clone();
            plan.steps[step_index].id = new_id.to_string();
            for other in &mut plan.steps {
                for dependency in &mut other.depends_on {
                    if dependency == &old_id {
                        *dependency = new_id.to_string();
                    }
                }
                if other.repairs.as_deref() == Some(old_id.as_str()) {
                    other.repairs = Some(new_id.to_string());
                }
            }
        }
        _ => {
            let step = plan
                .steps
                .get_mut(step_index)
                .ok_or_else(|| "no plan step selected".to_string())?;
            match focus {
                PlanFocus::StepRole => {
                    let role = raw.trim();
                    if role != "implementer" && role != "reviewer" {
                        return Err("role must be implementer or reviewer".into());
                    }
                    step.role = role.to_string();
                    if role != "reviewer" {
                        step.read_only = false;
                        step.repairs = None;
                    }
                }
                PlanFocus::StepTask => {
                    if raw.trim().is_empty() {
                        return Err("step task must not be empty".into());
                    }
                    step.task = raw.to_string();
                }
                PlanFocus::StepTimeout => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        step.timeout_ms = None;
                    } else {
                        let seconds = trimmed
                            .parse::<u64>()
                            .map_err(|_| "timeout must be whole seconds".to_string())?;
                        let ms = seconds
                            .checked_mul(1_000)
                            .ok_or_else(|| "timeout is too large".to_string())?;
                        if ms > MAX_PLAN_STEP_TIMEOUT_MS {
                            return Err(format!(
                                "timeout must be 0 (unbounded) or at most {} seconds",
                                MAX_PLAN_STEP_TIMEOUT_MS / 1_000
                            ));
                        }
                        step.timeout_ms = (ms > 0).then_some(ms);
                    }
                }
                PlanFocus::StepDepends => {
                    let mut seen: Vec<String> = Vec::new();
                    for id in raw
                        .split(|ch: char| ch == ',' || ch.is_whitespace())
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                    {
                        if id == step.id {
                            return Err("a step cannot depend on itself".into());
                        }
                        if !seen.iter().any(|existing| existing == id) {
                            seen.push(id.to_string());
                        }
                    }
                    step.depends_on = seen;
                }
                PlanFocus::StepReadOnly => {
                    let read_only = parse_plan_bool(raw)?;
                    if read_only && step.role != "reviewer" {
                        return Err("only a reviewer can be read-only".into());
                    }
                    step.read_only = read_only;
                    if read_only {
                        step.repair = false;
                    }
                }
                PlanFocus::StepRepair => {
                    let repair = parse_plan_bool(raw)?;
                    if repair && step.read_only {
                        return Err("a read-only reviewer cannot repair".into());
                    }
                    step.repair = repair;
                }
                PlanFocus::StepRepairs => {
                    let target = raw.trim();
                    step.repairs = (!target.is_empty()).then(|| target.to_string());
                }
                PlanFocus::Goal
                | PlanFocus::MaxRounds
                | PlanFocus::MaxParallel
                | PlanFocus::StepId => unreachable!("handled above"),
            }
        }
    }
    Ok(())
}

fn toggle_plan_field(
    plan: &mut TeamPlan,
    step_index: usize,
    focus: PlanFocus,
) -> Result<(), String> {
    let step = plan
        .steps
        .get_mut(step_index)
        .ok_or_else(|| "no plan step selected".to_string())?;
    match focus {
        PlanFocus::StepReadOnly => {
            if step.role != "reviewer" {
                return Err("only a reviewer can be read-only".into());
            }
            step.read_only = !step.read_only;
            if step.read_only {
                step.repair = false;
            }
        }
        PlanFocus::StepRepair => {
            if step.read_only {
                return Err("a read-only reviewer cannot repair".into());
            }
            step.repair = !step.repair;
        }
        other => return Err(format!("{} is not a toggle", other.label())),
    }
    Ok(())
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

impl From<PlanTone> for SystemTone {
    fn from(tone: PlanTone) -> Self {
        match tone {
            PlanTone::Success => SystemTone::Success,
            PlanTone::Warning => SystemTone::Warning,
            PlanTone::Error => SystemTone::Error,
        }
    }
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

/// A validated plan waiting for the operator's decision.
struct PendingPlan {
    plan: TeamPlan,
    /// Index of the [`EntryKind::Plan`] card in `entries`.
    entry_index: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReportFocus {
    Title,
    Body,
}

impl ReportFocus {
    fn label(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::Body => "body",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Title => Self::Body,
            Self::Body => Self::Title,
        }
    }
}

/// The issue review pane. It owns the exact title/body the operator approved;
/// edits reset the confirmation digest so a changed payload can never ride on
/// an earlier "yes".
struct ReportPane {
    kind: IssueKind,
    title: String,
    body: String,
    fingerprint: String,
    target: IssueTarget,
    auth: AuthStatus,
    focus: ReportFocus,
    editor: Option<(ReportFocus, InlineEditor)>,
    scroll: usize,
    status: Option<(String, bool)>,
    /// Digest captured when the operator asked to submit. `Some` means the
    /// confirmation prompt is up; a mismatch at `y` invalidates it.
    confirm_digest: Option<String>,
    /// Issue number awaiting explicit comment confirmation.
    comment_confirm: Option<u64>,
    duplicates: Vec<RemoteIssue>,
    duplicate_selection: usize,
    duplicate_checked: bool,
    task: Option<Receiver<ReportTaskMsg>>,
}

impl ReportPane {
    fn digest(&self) -> String {
        diagnostics::payload_digest(&self.title, &self.body)
    }

    fn set_status(&mut self, message: impl Into<String>, ok: bool) {
        self.status = Some((message.into(), ok));
    }

    fn selected_duplicate(&self) -> Option<&RemoteIssue> {
        if self.duplicates.is_empty() {
            return None;
        }
        self.duplicates
            .get(self.duplicate_selection.min(self.duplicates.len() - 1))
    }

    /// Write the reviewed payload to a Markdown file. This is the offline path:
    /// it makes no network request and never needs authentication.
    fn export(&self) -> std::io::Result<PathBuf> {
        let dir = export_dir();
        std::fs::create_dir_all(&dir)?;
        let slug: String = self
            .title
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() {
                    ch.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let slug = slug.trim_matches('-');
        let slug = if slug.is_empty() { "diagnostic" } else { slug };
        let slug: String = slug.chars().take(48).collect();
        let suffix = self.fingerprint.get(..8).unwrap_or("draft");
        let path = dir.join(format!("{slug}-{suffix}.md"));
        let title = serde_json::to_string(&self.title).unwrap_or_else(|_| "\"\"".into());
        let contents = format!(
            "---\ntitle: {title}\nrepository: {}\nvisibility: {}\nfingerprint: {}\n---\n\n{}",
            self.target.repo,
            self.target.visibility.label(),
            self.fingerprint,
            self.body
        );
        std::fs::write(&path, contents)?;
        Ok(path)
    }
}

fn clamp_text_bytes(input: &str, max: usize) -> String {
    if input.len() <= max {
        return input.to_string();
    }
    let marker = "\n[truncated]";
    let budget = max.saturating_sub(marker.len());
    let mut end = budget.min(input.len());
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{marker}", &input[..end])
}

fn export_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("MORPHEUS_ISSUE_EXPORT_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(state) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(state).join("morpheus").join("issues");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("morpheus")
            .join("issues");
    }
    std::env::temp_dir().join("morpheus-issues")
}

enum ReportTaskMsg {
    Submitted(Result<CreatedIssue, IssueError>),
    Duplicates(Result<Vec<RemoteIssue>, IssueError>),
    Commented(u64, Result<CreatedComment, IssueError>),
}

/// A finished plan run handed back from the background execution thread.
struct PlanCompletion {
    plan: TeamPlan,
    outcome: PlanOutcome,
    result_block: String,
}

enum WorkerMsg {
    BuiltinEvent(BuiltinEvent),
    Status(String),
    TextChunk(String),
    ThoughtChunk(String),
    ToolStart {
        tool: String,
        summary: String,
    },
    ToolEnd {
        tool: String,
        is_error: bool,
    },
    HarnessCommands {
        harness: String,
        commands: Vec<(String, String)>,
    },
    /// Context-window accounting from the harness (Codex app-server today).
    Usage(ContextUsage),
    /// The agent is blocked on a `session/request_permission`. The UI answers
    /// through `reply`; dropping it is read as a cancelled request.
    Permission {
        request: AcpPermissionRequest,
        reply: Sender<AcpPermissionAnswer>,
    },
    /// A validated plan finished executing through real child dispatches.
    PlanDone(Box<PlanCompletion>),
    /// One live sub-agent event (plan step or built-in `dispatch` child).
    DispatchEvent(DispatchEvent),
    /// A plan could not be parsed, validated, or executed.
    PlanBlocked(String),
    Finished(Box<WorkerResult>),
}

#[derive(Default)]
struct ResumeReplay {
    turns: usize,
    tools: usize,
    source_bytes: u64,
    acp_session_id: Option<String>,
}

struct PendingAcpResume {
    session: ResumableSession,
    replay: ResumeReplay,
    generation: u64,
    harness: String,
    tab: String,
}

struct WarmAcp {
    harness: String,
    model: String,
    /// A fresh fallback session still needs the same model selection as a
    /// cold first turn. A loaded conversation already has its own model.
    needs_model: bool,
    effort: Option<String>,
    permission: PermissionPosture,
    auth_epoch: u64,
    session: AcpSession,
}

impl WarmAcp {
    fn resume(
        previous: Option<Self>,
        harness: String,
        model: String,
        permission: PermissionPosture,
        auth_epoch_path: Option<&Path>,
        dir: &Path,
        id: &str,
    ) -> Result<(Self, AcpResume), RuntimeError> {
        let current_epoch = read_harness_auth_epoch(auth_epoch_path, &harness);
        if let Some(mut warm) = previous {
            if warm.harness == harness
                && warm.model == model
                && warm.permission == permission
                && warm.auth_epoch == current_epoch
                && warm.session.is_alive()
            {
                let outcome = warm.session.resume_or_new(id, dir)?;
                warm.needs_model = outcome != AcpResume::Loaded;
                warm.effort = None;
                return Ok((warm, outcome));
            }
        }
        let spawn_epoch = read_harness_auth_epoch(auth_epoch_path, &harness);
        let (program, args) = acp_launch(&harness, permission, &model);
        let (session, outcome) = AcpSession::spawn_resuming(program, &args, dir, id)?;
        Ok((
            Self {
                harness,
                model,
                needs_model: outcome != AcpResume::Loaded,
                effort: None,
                permission,
                auth_epoch: spawn_epoch,
                session,
            },
            outcome,
        ))
    }
}

struct WarmCodex {
    harness: String,
    model: String,
    effort: Option<String>,
    permission: PermissionPosture,
    auth_epoch: u64,
    session: CodexSession,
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
    Codex {
        handle: CodexCancelHandle,
        token: TurnToken,
    },
    Pid {
        pid: u32,
        token: TurnToken,
    },
    Builtin {
        flag: Arc<AtomicBool>,
        token: TurnToken,
    },
    /// A plan execution thread. The flag kills the running child and stops the
    /// plan before the next dispatch.
    Plan {
        flag: Arc<AtomicBool>,
        token: TurnToken,
    },
}

impl ActiveCancel {
    fn turn_id(&self) -> u64 {
        match self {
            ActiveCancel::Acp { token, .. }
            | ActiveCancel::Codex { token, .. }
            | ActiveCancel::Pid { token, .. }
            | ActiveCancel::Builtin { token, .. }
            | ActiveCancel::Plan { token, .. } => token.id,
        }
    }
}

enum WorkerResult {
    AcpResume(Result<Box<(WarmAcp, AcpResume)>, String>),
    Assistant {
        acp_session_id: Option<String>,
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
/// In-flight visual-transcript appends. Normal exit and `/resume` wait for
/// these, so a conversation cannot be lost between drawing a reply and writing
/// it to disk.
static TRANSCRIPT_WRITES: Mutex<Vec<std::thread::JoinHandle<()>>> = Mutex::new(Vec::new());

fn flush_transcript_writes() {
    if let Ok(mut writes) = TRANSCRIPT_WRITES.lock() {
        for write in writes.drain(..) {
            let _ = write.join();
        }
    }
}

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
    base_url: Option<String>,
    api_key_env: Option<String>,
    /// True for the harness-resolved default (from a config alias or a live
    /// catalog command), so live reconciliation can adopt it.
    is_default: bool,
}

impl ModelChoice {
    fn full_label(&self) -> String {
        format!("{}/{}", self.harness, self.model_id)
    }
}

/// Pick the harness-resolved replacement for an automatically selected model
/// that the live catalog no longer offers. `None` means the current model is
/// valid (or there is nothing safer to switch to).
fn compatible_model_choice<'a>(
    choices: &'a [ModelChoice],
    current: &str,
) -> Option<&'a ModelChoice> {
    if choices.is_empty() || choices.iter().any(|choice| choice.model_id == current) {
        return None;
    }
    choices
        .iter()
        .find(|choice| choice.is_default && choice.available)
        .or_else(|| choices.iter().find(|choice| choice.available))
        .or_else(|| choices.first())
}

/// Replace one harness's rows in a published catalog, keeping the others.
fn replace_harness_models(
    current: &mut ModelCatalogData,
    replacement: ModelCatalogData,
    harness: &str,
) {
    current.0.retain(|choice| choice.harness != harness);
    current.0.extend(replacement.0);
    for name in replacement.1 {
        if !current.1.iter().any(|existing| existing == &name) {
            current.1.push(name);
        }
    }
}

type ModelCatalogData = (Vec<ModelChoice>, Vec<String>);

#[derive(Clone)]
struct ModelCatalog {
    cache: Arc<Mutex<Option<ModelCatalogData>>>,
    workspace: PathBuf,
    /// Increments on every published catalog. `0` means nothing is published;
    /// `1` is the cheap config-only catalog, `2+` a live harness catalog.
    version: Arc<AtomicU64>,
}

impl ModelCatalog {
    fn start(workspace: &Path, priority_harness: &str) -> Self {
        let cache = Arc::new(Mutex::new(None));
        let version = Arc::new(AtomicU64::new(0));
        let bg = Arc::clone(&cache);
        let bg_version = Arc::clone(&version);
        let workspace = workspace.to_path_buf();
        let live_workspace = workspace.clone();
        let priority = priority_harness.to_string();
        std::thread::spawn(move || {
            // Publish the cheap config/cache catalog first so the picker is
            // usable immediately.
            let built = Self::discover_sync(&live_workspace, false, None);
            if let Ok(mut g) = bg.lock() {
                *g = Some(built);
            }
            bg_version.fetch_add(1, Ordering::Release);

            // Resolve the harness the user is actually on before the rest.
            // Its live command is the one that can prove an auto-selected
            // model is invalid; waiting for a slow unrelated harness would
            // leave the first turn exposed to a stale id.
            if harness_is_available(&priority) {
                let resolved = Self::discover_sync(&live_workspace, true, Some(priority.as_str()));
                if !resolved.0.is_empty() {
                    if let Ok(mut g) = bg.lock() {
                        if let Some(data) = g.as_mut() {
                            replace_harness_models(data, resolved, &priority);
                        }
                    }
                    bg_version.fetch_add(1, Ordering::Release);
                }
            }

            // Then replace everything with the full live catalog.
            let built = Self::discover_sync(&live_workspace, true, None);
            if let Ok(mut g) = bg.lock() {
                *g = Some(built);
            }
            bg_version.fetch_add(1, Ordering::Release);
        });
        Self {
            cache,
            workspace,
            version,
        }
    }

    fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    /// True once a live harness catalog has been published (version >= 2).
    fn live_ready(&self) -> bool {
        self.version() >= 2
    }

    fn choices_for_harness(&self, harness: &str) -> Vec<ModelChoice> {
        if let Ok(g) = self.cache.lock() {
            if let Some((all, _)) = g.as_ref() {
                return all
                    .iter()
                    .filter(|choice| choice.harness == harness)
                    .cloned()
                    .collect();
            }
        }
        Vec::new()
    }

    fn discover_sync(
        workspace: &Path,
        live: bool,
        only: Option<&str>,
    ) -> (Vec<ModelChoice>, Vec<String>) {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let specs: Vec<_> = all_harness_specs()
            .into_iter()
            .filter(|spec| harness_is_available(spec.name))
            .filter(|spec| only.is_none_or(|name| spec.name == name))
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
                    base_url: m.base_url,
                    api_key_env: m.api_key_env,
                    is_default: m.is_default,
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
        let version = Arc::clone(&self.version);
        let workspace = self.workspace.clone();
        std::thread::spawn(move || {
            let built = Self::discover_sync(&workspace, true, None);
            if let Ok(mut g) = bg.lock() {
                *g = Some(built);
            }
            version.fetch_add(1, Ordering::Release);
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
            scored.sort_by_key(|(_, index)| std::cmp::Reverse(self.all[*index].available));
        } else {
            scored.sort_by_key(|(score, index)| {
                (
                    std::cmp::Reverse(*score),
                    std::cmp::Reverse(self.all[*index].available),
                )
            });
        }
        let indices: Vec<usize> = scored.into_iter().map(|(_, index)| index).collect();
        *self.filter_cache.borrow_mut() = Some((query, harness_key, indices.clone()));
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
    /// Optional explicit home directory (used in tests for hermetic stores).
    home_override: Option<PathBuf>,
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
            home_override: None,
        };
        idx.spawn_scan(workspace_dir, host, true);
        idx
    }

    #[cfg(test)]
    fn start_with_home(workspace_dir: &std::path::Path, host: &str, home: PathBuf) -> Self {
        let mut idx = Self {
            sessions: Vec::new(),
            by_path: HashMap::new(),
            scanning: false,
            pending_refresh: false,
            dirty_sort: false,
            version: 0,
            rx: None,
            home_override: Some(home),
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
        let cache_path = workspace_dir
            .join(".morpheus")
            .join("sessions_cache_v4.json");
        let (tx, rx) = mpsc::channel();
        let dir = workspace_dir.to_path_buf();
        let host = host.to_string();
        let home_override = self.home_override.clone();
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
            let cached_map: HashMap<PathBuf, ResumableSession> =
                cached.iter().map(|s| (s.path.clone(), s.clone())).collect();
            if seed_from_disk
                && !cached.is_empty()
                && tx.send(SessionIndexMsg::Seed(cached)).is_err()
            {
                return;
            }
            let mut collected = Vec::with_capacity(cached_map.len());
            let on_session = |session: ResumableSession| {
                let unchanged = cached_map
                    .get(&session.path)
                    .is_some_and(|prev| prev == &session);
                collected.push(session.clone());
                if unchanged {
                    true
                } else {
                    tx.send(SessionIndexMsg::Item(session)).is_ok()
                }
            };
            if let Some(ref home) = home_override {
                morpheus_runtime::discover_resumable_sessions_streaming_with_home_and_cache(
                    &dir,
                    &host,
                    Some(home.as_path()),
                    &cached_map,
                    on_session,
                );
            } else {
                discover_resumable_sessions_streaming_with_cache(
                    &dir,
                    &host,
                    &cached_map,
                    on_session,
                );
            }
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
            // Drain ready rows within a small slice of a frame. A fixed
            // row count made a fast scanner wait many frames for the UI.
            let started = Instant::now();
            for count in 0..4096 {
                if count != 0 && count % 64 == 0 && started.elapsed() >= Duration::from_millis(2) {
                    break;
                }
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
                            self.dirty_sort |=
                                self.sessions[idx].updated_unix_ms != item.updated_unix_ms;
                            self.sessions[idx] = item;
                        } else {
                            // Cold scans already stream newest first. Rebuild the
                            // path map only if a refresh disturbed that order.
                            self.dirty_sort |= self
                                .sessions
                                .last()
                                .is_some_and(|last| last.updated_unix_ms < item.updated_unix_ms);
                            let idx = self.sessions.len();
                            self.by_path.insert(item.path.clone(), idx);
                            self.sessions.push(item);
                        }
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

/// Result of the background full-content search.
enum DeepSearchMsg {
    Hit(PathBuf),
    /// A file could not be read, so the result set may be incomplete.
    Incomplete,
}

struct ResumePicker {
    source_filter: Option<usize>,
    query: String,
    /// Sub-sessions are hidden by default, matching
    /// `SessionSearchQuery.include_children = false`. Ctrl+T reveals them and
    /// badges every row so a delegated worker can never masquerade as a main
    /// conversation.
    show_children: bool,
    cursor: usize,
    selected: usize,
    cached_key: Option<(u64, Option<usize>, String, u64, bool)>,
    cached_indices: Vec<usize>,
    /// Query the background raw-text search is running for.
    deep_query: String,
    /// Input that produced the current hits. A paste and Enter can arrive
    /// in one event batch, before the next background search starts.
    deep_input: Option<(String, bool)>,
    /// Filters change which bodies were read, even when the text is unchanged.
    deep_filters: morpheus_runtime::ParsedSessionQuery,
    children_visible: bool,
    /// Sessions whose *contents* matched `deep_query` (not their title).
    deep_hits: std::collections::HashSet<PathBuf>,
    deep_rx: Option<Receiver<DeepSearchMsg>>,
    deep_stop: Option<Arc<AtomicBool>>,
    /// Bumped on every hit so the filtered-index cache invalidates.
    deep_version: u64,
    /// True once a query ran to completion (so a longer query can reuse it).
    deep_complete: bool,
    /// True when a body scan hit an unreadable file or was otherwise partial.
    deep_incomplete: bool,
}

/// Shortest query worth a raw-text scan of the whole session store.
const MIN_DEEP_QUERY_CHARS: usize = 3;

impl Drop for ResumePicker {
    fn drop(&mut self) {
        self.stop_deep_search();
    }
}

impl ResumePicker {
    fn open(initial_query: String) -> Self {
        let cursor = initial_query.len();
        Self {
            source_filter: None,
            query: initial_query,
            show_children: false,
            cursor,
            selected: 0,
            cached_key: None,
            cached_indices: Vec::new(),
            deep_query: String::new(),
            deep_input: None,
            deep_filters: Default::default(),
            children_visible: false,
            deep_hits: std::collections::HashSet::new(),
            deep_rx: None,
            deep_stop: None,
            deep_version: 0,
            deep_complete: false,
            deep_incomplete: false,
        }
    }

    /// Score a row against the query: `None` means filtered out, higher sorts
    /// first. Exact title/metadata substring matches outrank fuzzy matches,
    /// which outrank raw-content hits.
    fn match_score(&self, query: &str, session: &ResumableSession) -> Option<i32> {
        if query.is_empty() {
            return Some(0);
        }
        if session.title.to_ascii_lowercase().contains(query)
            || session.full_label().to_ascii_lowercase().contains(query)
        {
            return Some(20_000);
        }
        let mut hay = session_search_text(session);
        hay.make_ascii_lowercase();
        if hay.contains(query) {
            return Some(10_000);
        }
        if let Some(score) = fuzzy_score_lowercase(query, &hay) {
            return Some(score.saturating_add(2));
        }
        (self.deep_input_current() && self.deep_hits.contains(&session.path)).then_some(0)
    }

    fn deep_input_current(&self) -> bool {
        self.deep_input.as_ref().is_some_and(|(input, children)| {
            input == &self.query && *children == self.show_children
        })
    }

    /// Start (or replace) the background raw-text search for the current query.
    ///
    /// Titles only describe a session's opening turns; a conversation is
    /// findable "even though I know what was in it" only if the picker also
    /// searches the bodies of the files.
    fn ensure_deep_search(&mut self, all: &[ResumableSession]) {
        if self.deep_input_current() {
            return;
        }
        let mut parsed = morpheus_runtime::ParsedSessionQuery::parse(&self.query);
        let include_children = *parsed.include_children.get_or_insert(self.show_children);
        let query = parsed.text.take().unwrap_or_default().to_lowercase();
        if query.chars().count() < MIN_DEEP_QUERY_CHARS {
            if !self.deep_query.is_empty() {
                self.stop_deep_search();
                self.deep_hits.clear();
                self.deep_incomplete = false;
                self.deep_version = self.deep_version.wrapping_add(1);
            }
            self.deep_input = Some((self.query.clone(), self.show_children));
            return;
        }
        if query == self.deep_query && self.deep_filters == parsed {
            self.deep_input = Some((self.query.clone(), self.show_children));
            return;
        }
        // Extending a finished query can only narrow the result set, so rescan
        // just the previous hits. Typing past the third character then costs
        // nothing instead of re-reading the whole store per keystroke.
        let narrow = self.deep_complete
            && !self.deep_query.is_empty()
            && self.deep_filters == parsed
            && query.starts_with(&self.deep_query);
        let paths: Vec<_> = all
            .iter()
            .filter(|s| include_children || !s.is_child)
            .filter(|s| parsed.matches_filters(s))
            .filter(|s| !narrow || self.deep_hits.contains(&s.path))
            .map(|s| (s.path.clone(), s.source.clone()))
            .collect();
        self.stop_deep_search();
        self.deep_input = Some((self.query.clone(), self.show_children));
        self.deep_query = query.clone();
        self.deep_filters = parsed;
        self.deep_hits.clear();
        self.deep_complete = false;
        self.deep_incomplete = false;
        self.deep_version = self.deep_version.wrapping_add(1);
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        self.deep_stop = Some(Arc::clone(&stop));
        self.deep_rx = Some(rx);
        std::thread::spawn(move || {
            for (path, source) in paths {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let found = search_session_content(&source.search_path(&path), &query, &stop);
                if found.matched {
                    if tx.send(DeepSearchMsg::Hit(path)).is_err() {
                        return;
                    }
                } else if !found.complete && !found.cancelled {
                    // The file could not be read: the visible result set is
                    // partial and the picker must say so instead of implying
                    // that no match exists.
                    if tx.send(DeepSearchMsg::Incomplete).is_err() {
                        return;
                    }
                }
            }
        });
    }

    fn stop_deep_search(&mut self) {
        if let Some(stop) = self.deep_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.deep_rx = None;
        self.deep_input = None;
        self.deep_query.clear();
    }

    /// Drain finished raw-text hits. Returns `true` when the visible set
    /// changed and the frame should be redrawn.
    fn poll_deep_search(&mut self) -> bool {
        let Some(rx) = &self.deep_rx else {
            return false;
        };
        let mut changed = false;
        loop {
            match rx.try_recv() {
                Ok(DeepSearchMsg::Hit(path)) => {
                    self.deep_hits.insert(path);
                    changed = true;
                }
                Ok(DeepSearchMsg::Incomplete) => {
                    self.deep_incomplete = true;
                    changed = true;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.deep_rx = None;
                    self.deep_stop = None;
                    // A partial scan cannot safely narrow a longer query: the
                    // unread files may contain the extension.
                    self.deep_complete = !self.deep_incomplete;
                    changed = true;
                    break;
                }
            }
        }
        if changed {
            self.deep_version = self.deep_version.wrapping_add(1);
            self.cached_key = None;
        }
        changed
    }

    fn deep_search_running(&self) -> bool {
        self.deep_rx.is_some()
    }

    /// Return cached filtered session indexes, recomputing only when the
    /// session index version, source filter, or query string changes.
    fn filtered_indices_cached<'a>(
        &'a mut self,
        all: &[ResumableSession],
        index_version: u64,
    ) -> &'a [usize] {
        let cache_hit = self.cached_key.as_ref().is_some_and(|(v, f, q, d, c)| {
            *v == index_version
                && *f == self.source_filter
                && q == &self.query
                && *d == self.deep_version
                && *c == self.show_children
        });
        if !cache_hit {
            let src_filter = self.active_source_filter();
            let parsed = morpheus_runtime::ParsedSessionQuery::parse(&self.query);
            let include_children = parsed.include_children.unwrap_or(self.show_children);
            self.children_visible = include_children;
            let q = parsed
                .text
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if q.is_empty() {
                let mut indices: Vec<usize> = all
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| include_children || !s.is_child)
                    .filter(|(_, s)| src_filter.is_none_or(|f| &s.source == f))
                    .filter(|(_, s)| parsed.matches_filters(s))
                    .map(|(i, _)| i)
                    .collect();
                if include_children {
                    // Revealing children must not let the newest delegated
                    // sidechain displace a primary conversation: keep every
                    // primary first, newest-first inside each group.
                    indices.sort_by_key(|&index| all[index].is_child);
                }
                self.cached_indices = indices;
            } else {
                let mut scored: Vec<(i32, usize)> = all
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| include_children || !s.is_child)
                    .filter(|(_, s)| src_filter.is_none_or(|f| &s.source == f))
                    .filter(|(_, s)| parsed.matches_filters(s))
                    .filter_map(|(i, s)| self.match_score(&q, s).map(|score| (score, i)))
                    .collect();
                // Stable sort keeps newest-first order inside each score band.
                scored.sort_by_key(|a| (all[a.1].is_child, std::cmp::Reverse(a.0)));
                self.cached_indices = scored.into_iter().map(|(_, i)| i).collect();
            }
            self.cached_key = Some((
                index_version,
                self.source_filter,
                self.query.clone(),
                self.deep_version,
                self.show_children,
            ));
            if self.selected >= self.cached_indices.len() {
                self.selected = self.cached_indices.len().saturating_sub(1);
            }
        }
        &self.cached_indices
    }

    fn insert_char(&mut self, c: char) {
        self.cursor = self.cursor.min(self.query.len());
        self.query.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.selected = 0;
    }

    fn insert_str(&mut self, s: &str) {
        self.cursor = self.cursor.min(self.query.len());
        self.query.insert_str(self.cursor, s);
        self.cursor += s.len();
        self.selected = 0;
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
    }

    fn delete_forward(&mut self) {
        self.cursor = self.cursor.min(self.query.len());
        if self.cursor >= self.query.len() {
            return;
        }
        if let Some(ch) = self.query[self.cursor..].chars().next() {
            self.query.drain(self.cursor..self.cursor + ch.len_utf8());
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
    }

    fn kill_to_start(&mut self) {
        self.cursor = self.cursor.min(self.query.len());
        if self.cursor == 0 {
            return;
        }
        self.query.drain(..self.cursor);
        self.cursor = 0;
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

    /// Reveal or hide delegated sub-sessions. The default listing is primary
    /// user conversations only; when revealed, children are explicitly badged
    /// and sorted after every primary.
    fn toggle_children(&mut self) {
        self.show_children = !self.show_children;
        self.selected = 0;
    }

    /// Keyboard and mouse selection must resolve the same rows as the renderer.
    fn row_at<'a>(&mut self, index: &'a SessionIndex, row: usize) -> Option<&'a ResumableSession> {
        let rows = self.filtered_indices_cached(&index.sessions, index.version);
        index.sessions.get(*rows.get(row)?)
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

impl From<&RoleBinding> for team_config::TeamMember {
    fn from(binding: &RoleBinding) -> Self {
        Self {
            harness: binding.harness.clone(),
            model: binding.model.clone(),
            model_tier: (!binding.model_tier.trim().is_empty()).then(|| binding.model_tier.clone()),
            provider: binding.provider.clone(),
        }
    }
}

impl From<&team_config::TeamMember> for RoleBinding {
    fn from(member: &team_config::TeamMember) -> Self {
        let model_tier = member.model_tier.clone().unwrap_or_else(|| {
            theme::model_tier_label(morpheus_runtime::models::resolve_model_tier(
                &member.model,
                None,
            ))
            .to_string()
        });
        Self {
            harness: member.harness.clone(),
            model: member.model.clone(),
            model_tier,
            provider: member.provider.clone(),
        }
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
            TeamSlot::Supervisor => {
                "read-only; plans, dispatches & synthesizes (active model in orchestrator role)"
            }
            TeamSlot::Implementer => "writes code & runs tests when dispatched by the supervisor",
            TeamSlot::Reviewer => {
                "adversarial audit & repro when dispatched (read-only, barricaded verdict)"
            }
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

fn load_keymap(dir: &Path) -> (Keymap, Option<PathBuf>, Vec<String>) {
    if cfg!(test) {
        return (Keymap::defaults(), None, Vec::new());
    }
    match keys::load(dir) {
        Ok(load) => {
            let mut warnings = load.keymap.warnings.clone();
            if load.workspace_ignored_untrusted {
                warnings
                    .push("workspace keybindings ignored until this workspace is trusted".into());
            }
            (load.keymap, load.source, warnings)
        }
        Err(error) => (
            Keymap::defaults(),
            None,
            vec![format!("keybindings ignored: {error}")],
        ),
    }
}

fn binding_event(key: &KeyEvent) -> Option<BindingKey> {
    let key_name = match key.code {
        KeyCode::Char(c) => c.to_ascii_lowercase().to_string(),
        KeyCode::Enter => "enter".into(),
        KeyCode::Esc => "escape".into(),
        KeyCode::Tab => "tab".into(),
        KeyCode::BackTab => "backtab".into(),
        KeyCode::Up => "up".into(),
        KeyCode::Down => "down".into(),
        KeyCode::Left => "left".into(),
        KeyCode::Right => "right".into(),
        KeyCode::Home => "home".into(),
        KeyCode::End => "end".into(),
        KeyCode::PageUp => "pageup".into(),
        KeyCode::PageDown => "pagedown".into(),
        KeyCode::Backspace => "backspace".into(),
        KeyCode::Delete => "delete".into(),
        KeyCode::Insert => "insert".into(),
        KeyCode::F(number) => format!("f{number}"),
        _ => return None,
    };
    Some(BindingKey {
        key: key_name,
        ctrl: key.modifiers.contains(KeyModifiers::CONTROL),
        alt: key.modifiers.contains(KeyModifiers::ALT),
        shift: key.modifiers.contains(KeyModifiers::SHIFT),
        meta: key.modifiers.contains(KeyModifiers::SUPER),
    })
}

fn team_config_from_state(team: &OrchestratorTeam) -> team_config::TeamConfig {
    team_config::TeamConfig {
        supervisor: team.supervisor.as_ref().map(Into::into),
        implementer: team.implementer.as_ref().map(Into::into),
        reviewer: team.reviewer.as_ref().map(Into::into),
    }
}

fn state_team_from_config(config: &team_config::TeamConfig) -> OrchestratorTeam {
    OrchestratorTeam {
        supervisor: config.supervisor.as_ref().map(Into::into),
        implementer: config.implementer.as_ref().map(Into::into),
        reviewer: config.reviewer.as_ref().map(Into::into),
    }
}

/// Cheap change detector for the two roster files, so the TUI can hot-reload an
/// external edit without a notify dependency and without re-reading every tick.
fn team_file_fingerprint(dir: &Path) -> String {
    fn stamp(path: Option<PathBuf>) -> String {
        let Some(path) = path else {
            return "none".into();
        };
        match std::fs::metadata(&path) {
            Ok(meta) => {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|age| age.as_nanos())
                    .unwrap_or(0);
                format!("{}:{mtime}:{}", path.display(), meta.len())
            }
            Err(_) => format!("{}:missing", path.display()),
        }
    }
    format!(
        "{}|{}",
        stamp(team_config::user_team_path()),
        stamp(Some(team_config::workspace_team_path(dir)))
    )
}

/// `$VISUAL`, then `$EDITOR`, then `vi`. No shell expansion: the value is split
/// on whitespace so `EDITOR="code --wait"` works and nothing is interpreted.
fn resolve_editor() -> Option<(String, Vec<String>)> {
    let configured = std::env::var("VISUAL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|value| !value.trim().is_empty())
        });
    match configured {
        Some(value) => split_editor_command(&value),
        None => Some(("vi".to_string(), Vec::new())),
    }
}

fn split_editor_command(value: &str) -> Option<(String, Vec<String>)> {
    let mut parts = value.split_whitespace().map(str::to_string);
    let program = parts.next()?;
    Some((program, parts.collect()))
}

#[cfg(test)]
mod editor_command_tests {
    use super::split_editor_command;

    #[test]
    fn splits_program_and_flags_without_a_shell() {
        let (program, args) = split_editor_command("code --wait").unwrap();
        assert_eq!(program, "code");
        assert_eq!(args, vec!["--wait".to_string()]);
        let (program, args) = split_editor_command("nvim").unwrap();
        assert_eq!(program, "nvim");
        assert!(args.is_empty());
    }

    #[test]
    fn blank_editor_is_not_a_command() {
        assert!(split_editor_command("   ").is_none());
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

/// Compact operator-facing summary of a finished plan, without the per-step
/// bodies (those go back to the orchestrator in the synthesis prompt).
fn plan_completion_summary(plan: &TeamPlan, outcome: &PlanOutcome) -> String {
    let rendered = render_results_block(plan, outcome);
    let header = rendered.lines().next().unwrap_or("plan result");
    let mut summary = format!("{header}\nsteps={}", outcome.steps.len());
    if let Some(verdict) = outcome.verdict.as_ref() {
        summary.push_str(&format!(
            " verdict={} findings={}",
            verdict.verdict,
            verdict.findings.len()
        ));
    }
    if let Some(reason) = outcome.stopped.as_ref() {
        summary.push_str(&format!(" stopped={reason}"));
    }
    summary.push('\n');
    for step in outcome.steps.iter().take(8) {
        summary.push_str(&format!("- {} {} {}\n", step.id, step.role, step.status));
    }
    truncate_chars(&summary, 2_000)
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct TuiPrefs {
    harness: Option<String>,
    model: Option<String>,
    model_tier: Option<String>,
    /// Whether `model` was auto-resolved (safe to reconcile against a live
    /// harness catalog) or explicitly chosen by the operator.
    #[serde(default)]
    model_auto: Option<bool>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    drafts: HashMap<String, DraftState>,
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
    /// Wait until every earlier task has been applied (used on exit).
    Flush(Sender<()>),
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
                    PersistTask::Flush(ack) => {
                        let _ = ack.send(());
                    }
                }
            }
        });
        tx
    })
}

/// Wait for queued preferences/history writes. The queue is ordered, so a
/// flush reply proves every earlier `save_prefs`/history append reached disk.
fn flush_persist_queue() {
    let (ack_tx, ack_rx) = mpsc::channel();
    if persist_sender().send(PersistTask::Flush(ack_tx)).is_ok() {
        let _ = ack_rx.recv_timeout(std::time::Duration::from_secs(2));
    }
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
            .map(|h| {
                PathBuf::from(h)
                    .join(".config")
                    .join("morpheus")
                    .join("prefs.json")
            })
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

/// Upper bound on in-memory pasted blocks kept per TUI session so repeated
/// recall and editing never orphans placeholders while memory stays bounded.
const MAX_PASTED_BLOCKS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PastedBlock {
    tag: String,
    content: String,
}

fn parse_paste_id(tag: &str) -> Option<usize> {
    let rest = tag.strip_prefix("[pasted text #")?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<usize>().ok()
}

#[derive(Debug, Clone)]
struct HistoryEntry {
    text: String,
    pasted_blocks: Vec<PastedBlock>,
}

impl From<&str> for HistoryEntry {
    fn from(text: &str) -> Self {
        Self {
            text: text.to_string(),
            pasted_blocks: Vec::new(),
        }
    }
}

impl From<String> for HistoryEntry {
    fn from(text: String) -> Self {
        Self {
            text,
            pasted_blocks: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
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

/// Per-tab composer draft. Persisted so a restart (or `/fork`, `/name`,
/// `/worktree switch`) never silently eats an unsent prompt.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct DraftState {
    #[serde(default)]
    text: String,
    #[serde(default)]
    images: Vec<AttachedImage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pasted_blocks: Vec<PastedBlock>,
}

impl DraftState {
    fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.images.is_empty()
    }
}

/// Keep prefs.json bounded: text and referenced pasted blocks always survive,
/// images stop at 8 MiB total per tab (they are clipboard payloads, not a media
/// library).
const MAX_DRAFT_IMAGE_BYTES: usize = 8 * 1024 * 1024;

fn capped_draft(
    text: String,
    images: Vec<AttachedImage>,
    pasted_blocks: Vec<PastedBlock>,
) -> DraftState {
    let mut total = 0usize;
    let mut kept = Vec::new();
    for image in images {
        if total.saturating_add(image.bytes) > MAX_DRAFT_IMAGE_BYTES {
            continue;
        }
        total += image.bytes;
        kept.push(image);
    }
    let kept_pastes: Vec<PastedBlock> = pasted_blocks
        .into_iter()
        .filter(|block| text.contains(&block.tag))
        .collect();
    DraftState {
        text,
        images: kept,
        pasted_blocks: kept_pastes,
    }
}

fn draft_key(dir: &Path, tab: &str) -> String {
    format!("{}::{tab}", dir.display())
}

#[cfg(test)]
mod draft_tests {
    use super::{capped_draft, draft_key, AttachedImage, DraftState, MAX_DRAFT_IMAGE_BYTES};
    use std::path::{Path, PathBuf};

    fn image(tag: &str, bytes: usize) -> AttachedImage {
        AttachedImage {
            tag: tag.into(),
            path: PathBuf::from("/tmp/x.png"),
            media_type: "image/png".into(),
            base64_data: "AAAA".into(),
            bytes,
        }
    }

    #[test]
    fn drafts_round_trip_through_json() {
        let draft = DraftState {
            text: "hello".into(),
            images: vec![image("#1", 10)],
            pasted_blocks: Vec::new(),
        };
        let json = serde_json::to_string(&draft).unwrap();
        let decoded: DraftState = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.text, "hello");
        assert_eq!(decoded.images.len(), 1);
        assert_eq!(decoded.images[0].tag, "#1");
    }

    #[test]
    fn image_payloads_are_capped_but_text_survives() {
        let draft = capped_draft(
            "keep me".into(),
            vec![image("#1", MAX_DRAFT_IMAGE_BYTES), image("#2", 1)],
            Vec::new(),
        );
        assert_eq!(draft.text, "keep me");
        assert_eq!(draft.images.len(), 1, "the second image exceeds the cap");
    }

    #[test]
    fn huge_draft_text_is_preserved_verbatim() {
        // Only images are capped; a long prompt must never be silently cut.
        let text = "x".repeat(2 * 1024 * 1024);
        let draft = capped_draft(text.clone(), Vec::new(), Vec::new());
        assert_eq!(draft.text.len(), text.len());
        let json = serde_json::to_string(&draft).unwrap();
        let decoded: DraftState = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.text, text);
    }

    #[test]
    fn draft_keys_are_workspace_scoped() {
        assert_eq!(draft_key(Path::new("/a/repo"), "main"), "/a/repo::main");
        assert_ne!(
            draft_key(Path::new("/a/repo"), "main"),
            draft_key(Path::new("/b/repo"), "main")
        );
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

static AUTH_EPOCH_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
struct AuthEpochStore {
    #[serde(default)]
    epochs: BTreeMap<String, u64>,
}

fn default_auth_epoch_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Some(
                PathBuf::from(trimmed)
                    .join("morpheus")
                    .join("auth_epochs.json"),
            );
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return Some(
                PathBuf::from(trimmed)
                    .join(".config")
                    .join("morpheus")
                    .join("auth_epochs.json"),
            );
        }
    }
    None
}

fn canonical_auth_harness(harness: &str) -> String {
    morpheus_runtime::harness_spec(harness)
        .map(|s| s.name.to_string())
        .unwrap_or_else(|| harness.trim().to_ascii_lowercase())
}

fn read_auth_epoch_store(path: &Path) -> AuthEpochStore {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return AuthEpochStore::default();
    };
    serde_json::from_str::<AuthEpochStore>(&raw).unwrap_or_default()
}

fn read_harness_auth_epoch(path: Option<&Path>, harness: &str) -> u64 {
    let Some(path) = path else {
        return 0;
    };
    let key = canonical_auth_harness(harness);
    read_auth_epoch_store(path)
        .epochs
        .get(&key)
        .copied()
        .unwrap_or(0)
}

fn bump_harness_auth_epoch(path: Option<&Path>, harness: &str) -> u64 {
    let Some(path) = path else {
        return 0;
    };
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        match std::fs::symlink_metadata(parent) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                if builder.create(parent).is_err() {
                    return 0;
                }
            }
            Err(_) => return 0,
            Ok(_) => match std::fs::metadata(parent) {
                Ok(meta) if meta.is_dir() => {}
                _ => return 0,
            },
        }
    }
    let lock_path = path.with_file_name("auth_epochs.lock");
    let lock_file = {
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let Ok(file) = opts.open(&lock_path) else {
            return 0;
        };
        file
    };
    if lock_file.lock().is_err() {
        return 0;
    }

    let key = canonical_auth_harness(harness);
    let mut store = read_auth_epoch_store(path);
    let next = store.epochs.get(&key).copied().unwrap_or(0).saturating_add(1);
    store.epochs.insert(key, next);
    let Ok(bytes) = serde_json::to_vec_pretty(&store) else {
        return 0;
    };

    let seq = AUTH_EPOCH_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_file_name(format!(".auth_epochs.{}.{}.tmp", std::process::id(), seq));
    let mut tmp_opts = std::fs::OpenOptions::new();
    tmp_opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        tmp_opts.mode(0o600);
    }
    let Ok(mut tmp_file) = tmp_opts.open(&tmp_path) else {
        return 0;
    };
    if tmp_file.write_all(&bytes).is_err() || tmp_file.sync_all().is_err() {
        drop(tmp_file);
        let _ = std::fs::remove_file(&tmp_path);
        return 0;
    }
    drop(tmp_file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600)).is_err() {
            let _ = std::fs::remove_file(&tmp_path);
            return 0;
        }
    }
    if std::fs::rename(&tmp_path, path).is_err() {
        let _ = std::fs::remove_file(&tmp_path);
        return 0;
    }
    next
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
    last_settled: BTreeMap<String, (AuthStatusKind, String, String)>,
    bumped_for_probe: BTreeSet<String>,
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
            last_settled: BTreeMap::new(),
            bumped_for_probe: BTreeSet::new(),
            probing: false,
            startup_notified: false,
            tx,
            rx,
        }
    }

    fn mark_bumped_for_probe(&mut self, harness: &str) {
        self.bumped_for_probe.insert(canonical_auth_harness(harness));
    }

    fn consume_bumped_probe(&mut self, canonical_harness: &str) -> bool {
        self.bumped_for_probe.remove(canonical_harness)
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
        let parsed = serde_json::from_str::<String>(trimmed)
            .ok()
            .unwrap_or_else(|| trimmed.to_string());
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

/// The prompt currently in flight, so quota failover re-dispatches the same
/// turn. Internal turns must retry their repair/final-answer instructions, not
/// the user's original request.
#[derive(Debug, Clone)]
struct PlanInflight {
    prompt: String,
    internal: bool,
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
    /// Fingerprint of the roster files last read/written, for hot reload.
    team_fingerprint: String,
    /// A workspace `team.toml` exists but the workspace is untrusted.
    team_ignored_untrusted: bool,
    harness: String,
    provider: Option<String>,
    base_url: Option<String>,
    /// Per-model key variable (models.toml `api_key_env`), overriding the preset.
    api_key_env: Option<String>,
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
    /// OpenCode-style project commands (`/name`) discovered from the user
    /// config and, when trusted, the workspace. Refreshed on startup and
    /// `/reload`; never scanned per keystroke.
    custom_commands: Vec<morpheus_runtime::CustomCommand>,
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
    /// Diagnostic issue review pane (`/bug`, `/git_issue`).
    report_pane: Option<ReportPane>,
    auth_hub: AuthHub,
    auth_epoch_path: Option<PathBuf>,
    branches: Vec<SavedBranch>,
    pending_foreground: Option<PendingForegroundAction>,
    /// `/team edit` target: suspend, run $EDITOR, reload on return.
    pending_team_edit: Option<PathBuf>,
    /// A validated plan waiting for the operator's decision.
    pending_plan: Option<PendingPlan>,
    /// Durable plan run currently executing, when persistence is available.
    plan_run_id: Option<String>,
    /// The plan review pane (auto-opened for a proposed plan).
    plan_pane: Option<PlanPane>,
    /// Plan review edit target: suspend, run $EDITOR, re-validate on return.
    pending_plan_edit: Option<PathBuf>,
    /// Live sub-agent monitor, one tab per plan step or built-in dispatch.
    agents_pane: AgentsPane,
    /// Shared steering mailboxes keyed by sub-agent id.
    agent_steers: AgentSteerMap,
    hit_map: UiHitMap,
    session_index: SessionIndex,
    task_rx: Option<Receiver<McpProbeMsg>>,
    resumed_context: Option<String>,
    acp_resume: Option<Box<PendingAcpResume>>,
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
    /// True while the model came from automatic resolution (harness/profile
    /// default) rather than an explicit user choices or saved preference.
    model_auto: bool,
    /// Catalog version whose live result was already reconciled.
    model_catalog_reconciled: (u64, String),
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
    transcript_width: u16,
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
    cached_live_tail_lines: Vec<Line<'static>>,
    live_thought: String,
    live_thought_version: u64,
    cached_thought_key: (u64, usize),
    cached_thought_tail: Vec<String>,
    live_thought_chars: usize,
    /// Accumulated reasoning for the current turn, kept for the transcript
    /// entry after the live tail is reset. Bounded so a runaway reasoner
    /// cannot grow the process without limit.
    turn_thought: String,
    live_stream_chars: usize,
    live_steps: usize,
    live_last_event_at: Option<Instant>,
    live_phase_thought: bool,
    live_status: Option<String>,
    /// Last reported context-window usage for the active harness.
    context_usage: Option<ContextUsage>,
    /// User keybindings; defaults mirror the historical ctrl chords.
    keymap: Keymap,
    keymap_source: Option<PathBuf>,
    keymap_warnings: Vec<String>,
    /// Unsent composer drafts keyed by tab name.
    drafts: HashMap<String, DraftState>,
    warm_acp: Arc<Mutex<Option<WarmAcp>>>,
    warm_acp_gen: Arc<AtomicU64>,
    warm_codex: Arc<Mutex<Option<WarmCodex>>>,
    active_cancel: Arc<Mutex<Option<ActiveCancel>>>,
    /// Operator steering mailbox for the built-in loop. `/steer` pushes here and
    /// the running turn drains it at its next tool boundary; anything left when
    /// the turn ends is sent as the next prompt, so a steer is never dropped.
    steer_mailbox: Arc<Mutex<Vec<String>>>,
    cli_session: Arc<Mutex<Option<(String, String, u64)>>>,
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
    history: Vec<HistoryEntry>,
    history_idx: Option<usize>,
    history_draft: Option<HistoryEntry>,
    history_nav_pure: bool,
    last_prompt: Option<String>,
    last_prompt_images: Vec<AttachedImage>,
    scroll: usize,
    auto_scroll: bool,
    last_max_scroll: usize,
    transcript_rect: Option<Rect>,
    text_selection: Option<TextSelection>,
    busy_since: Option<Instant>,
    started_at: Instant,
    worker_rx: Option<Receiver<WorkerMsg>>,
    /// Plan execution thread. Kept until its completion message arrives so a
    /// cancelled plan cannot be replaced by a concurrent new plan.
    plan_thread: Option<std::thread::JoinHandle<()>>,
    /// A cancel was requested for the running plan; its completion must not
    /// start a synthesis turn.
    plan_cancel_requested: bool,
    /// The operator request that started the current plan protocol turn. A
    /// repair prompt repeats it verbatim so the model can fix its own reply.
    plan_original_prompt: String,
    decisions: decision::Decisions,
    /// Automatic plan-repair turns already dispatched for this request.
    plan_repair_attempts: u8,
    /// The in-flight prompt and whether it is an internal (repair/final-answer)
    /// turn. Quota failover uses this instead of `last_prompt` for internal
    /// turns.
    plan_inflight: Option<PlanInflight>,
    /// Plan protocol state for an external-harness orchestrator turn.
    plan_mode: PlanMode,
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

fn acp_launch(
    harness: &str,
    permission: PermissionPosture,
    model: &str,
) -> (&'static str, Vec<String>) {
    if harness == "reasonix" {
        let mut args = acp_command_args(harness, permission);
        if !model.is_empty() {
            args.push("-model".into());
            args.push(model.into());
        }
        ("reasonix", args)
    } else {
        acp_command_for(harness, permission)
            .unwrap_or_else(|| ("agy", acp_command_args("agy", permission)))
    }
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

        let requested_theme = app.tui_theme_name.as_deref().or(prefs.theme.as_deref());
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
            .or_else(|| prefs.role.clone().filter(|r| engine.profile(r).is_ok()))
            .unwrap_or(default_role);
        let profile = engine.profile(&role)?.clone();

        let resolved_harness = harness
            .or_else(|| prefs.harness.clone().filter(|h| adapter_for(h).is_ok()))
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
        let base_url = base_url.or_else(|| prefs.base_url.clone());
        let api_key_env = prefs.api_key_env.clone();
        let discovery_home = std::env::var_os("HOME").map(PathBuf::from);
        let (model, model_tier, model_auto) =
            if let Some(saved_model) = prefs.model.clone().filter(|_| same_saved_harness) {
                let tier = match prefs.model_tier.as_deref() {
                    Some("lower") => ModelTier::Lower,
                    Some("frontier") => ModelTier::Frontier,
                    _ => morpheus_runtime::models::resolve_model_tier(&saved_model, Some(&app.dir)),
                };
                // A saved auto-selection stays eligible for live reconciliation;
                // an operator pick (or an older prefs file with no marker) does
                // not.
                (saved_model, tier, prefs.model_auto.unwrap_or(false))
            } else if let Some(discovered) =
                default_model_with(spec.name, Some(&app.dir), discovery_home.as_deref(), false)
            {
                (discovered.id, discovered.tier, true)
            } else {
                let tier = profile.model_tier();
                (profile.model.clone(), tier, true)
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
        let custom_commands = discover_custom_commands(&app.dir);
        let thinking_level = prefs.thinking.clone();
        let host = crate::sanitize_segment(&crate::host_name(), "local");
        let dir_profiles = prefs.dir_profiles.clone();
        let tab = crate::sanitize_segment(&app.tab, "main");
        let drafts = prefs.drafts.clone();
        let restored_draft = drafts
            .get(&draft_key(&app.dir, &tab))
            .cloned()
            .unwrap_or_default();
        let restored_next_image_id = restored_draft
            .images
            .iter()
            .filter_map(|image| image.tag.trim_start_matches('#').parse::<usize>().ok())
            .max()
            .unwrap_or(0)
            + 1;
        let restored_next_paste_id = restored_draft
            .pasted_blocks
            .iter()
            .filter_map(|block| parse_paste_id(&block.tag))
            .max()
            .unwrap_or(0)
            + 1;
        let (memory_profile, state_dir) = resolve_tui_profile_state_dir(&app.dir, &prefs);
        let session_index = SessionIndex::start(&state_dir, &host);
        let model_catalog = ModelCatalog::start(&app.dir, spec.name);
        let cached_profiles = engine.profiles().to_vec();
        let profile_freehand = profile
            .policy_axes()
            .map(|a| a.freehand)
            .unwrap_or(FreehandMode::Off);
        let role_models = prefs.role_models.clone();
        // The roster lives in diffable TOML (`<workspace>/.morpheus/team.toml`,
        // then `~/.config/morpheus/team.toml`). Migrate the old prefs copy once,
        // then treat the file as the only source of truth.
        let prefs_team = prefs.orchestrator_team.clone();
        let mut team_load_error = None;
        let team_load = if cfg!(test) {
            team_config::TeamLoad {
                config: team_config_from_state(&prefs_team),
                workspace_ignored_untrusted: false,
            }
        } else {
            if prefs_team.configured_count() > 0 {
                let user_file_exists =
                    team_config::user_team_path().is_some_and(|path| path.is_file());
                if !user_file_exists {
                    let _ = team_config::save_user(&team_config_from_state(&prefs_team));
                }
            }
            team_config::load(&app.dir).unwrap_or_else(|error| {
                team_load_error = Some(error.to_string());
                team_config::TeamLoad::default()
            })
        };
        let orchestrator_team = state_team_from_config(&team_load.config);
        let team_ignored_untrusted = team_load.workspace_ignored_untrusted;
        let team_fingerprint = team_file_fingerprint(&app.dir);
        let (keymap, keymap_source, keymap_warnings) = load_keymap(&app.dir);
        let (meta_tx, meta_rx) = mpsc::channel();
        let mut state = Self {
            dir: app.dir.clone(),
            state_dir,
            memory_profile,
            dir_profiles,
            host,
            tab,
            palette,
            role,
            role_models,
            orchestrator_team,
            team_fingerprint,
            team_ignored_untrusted,
            harness: spec.name.to_string(),
            provider,
            base_url,
            api_key_env,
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
            custom_commands,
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
            report_pane: None,
            auth_hub: AuthHub::new(),
            auth_epoch_path: default_auth_epoch_path(),
            branches: Vec::new(),
            pending_foreground: None,
            pending_team_edit: None,
            pending_plan: None,
            plan_run_id: None,
            plan_pane: None,
            pending_plan_edit: None,
            agents_pane: AgentsPane::default(),
            agent_steers: Arc::new(Mutex::new(HashMap::new())),
            hit_map: UiHitMap::default(),
            session_index,
            task_rx: None,
            resumed_context: None,
            acp_resume: None,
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
            model_auto,
            model_catalog_reconciled: (0, String::new()),
            adapter_tier: spec.tier,
            mark,
            entries: Vec::new(),
            transcript_bytes: 0,
            archived_turns: 0,
            rendered_entries: Vec::new(),
            rendered_entry_heights: Vec::new(),
            transcript_width: 0,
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
            cached_live_tail_lines: Vec::new(),
            live_thought: String::new(),
            live_thought_version: 0,
            cached_thought_key: (0, 0),
            cached_thought_tail: Vec::new(),
            live_thought_chars: 0,
            turn_thought: String::new(),
            live_stream_chars: 0,
            live_steps: 0,
            live_last_event_at: None,
            live_phase_thought: false,
            live_status: None,
            context_usage: None,
            keymap,
            keymap_source,
            keymap_warnings,
            drafts,
            warm_acp: Arc::new(Mutex::new(None)),
            warm_acp_gen: Arc::new(AtomicU64::new(0)),
            warm_codex: Arc::new(Mutex::new(None)),
            active_cancel: Arc::new(Mutex::new(None)),
            steer_mailbox: Arc::new(Mutex::new(Vec::new())),
            cli_session: Arc::new(Mutex::new(None)),
            next_turn_id: 0,
            input: restored_draft.text.clone(),
            slash_selection: 0,
            cursor: restored_draft.text.chars().count(),
            composer_scroll: 0,
            composer_wrap_width: 76,
            desired_col: None,
            pasted_blocks: restored_draft.pasted_blocks.clone(),
            next_paste_id: restored_next_paste_id,
            attached_images: restored_draft.images.clone(),
            next_image_id: restored_next_image_id,
            history: load_prompt_history()
                .into_iter()
                .map(|text| HistoryEntry {
                    text,
                    pasted_blocks: Vec::new(),
                })
                .collect(),
            history_idx: None,
            history_draft: None,
            history_nav_pure: false,
            last_prompt: None,
            last_prompt_images: Vec::new(),
            scroll: 0,
            auto_scroll: true,
            last_max_scroll: 0,
            transcript_rect: None,
            text_selection: None,
            busy_since: None,
            started_at: Instant::now(),
            worker_rx: None,
            plan_thread: None,
            plan_cancel_requested: false,
            decisions: Default::default(),
            plan_original_prompt: String::new(),
            plan_repair_attempts: 0,
            plan_inflight: None,
            plan_mode: PlanMode::Off,
            tick: 0,
            should_quit: false,
            should_suspend: false,
        };
        state.auth_hub.probe_one(
            &state.harness.clone(),
            state.provider.clone(),
            state.dir.clone(),
        );
        if let Some(error) = team_load_error {
            state.push_system(
                "orchestrator team",
                format!("roster file ignored: {error}"),
                SystemTone::Warning,
            );
        }
        if state.team_ignored_untrusted {
            state.push_system(
                "orchestrator team",
                format!(
                    "{} is not read until this workspace is trusted · run `morpheus trust`",
                    team_config::workspace_team_path(&state.dir).display()
                ),
                SystemTone::Warning,
            );
        }
        if let Some(run) = PlanJournal::latest_resumable(&state.state_dir, &state.dir) {
            state.role_toast = Some(format!("unfinished plan run {} · /plan resume", run.id));
        }
        Ok(state)
    }

    fn open_engine(&self) -> Result<MorpheusEngine, CliError> {
        Ok(MorpheusEngine::open_with_profile(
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
            let harness_changed = self.harness != spec.name;
            let model_changed = self.model != binding.model;
            // A role switch that lands on a different harness — or on an ACP
            // model respawn — would silently start a blank agent. Carry the
            // thread across exactly as an explicit `/swap` does.
            if harness_changed || (model_changed && harness_restarts_on_model_change(&self.harness))
            {
                let from = self.harness.clone();
                if let Ok(engine) = self.open_engine() {
                    self.queue_switch_handoff(&engine, &from, spec.name);
                }
            }
            let changed = harness_changed || model_changed;
            self.harness = spec.name.to_string();
            self.adapter_tier = spec.tier;
            self.model = binding.model.clone();
            self.model_auto = false;
            self.model_tier = match binding.model_tier.as_str() {
                "lower" => ModelTier::Lower,
                "frontier" => ModelTier::Frontier,
                _ => morpheus_runtime::models::resolve_model_tier(&binding.model, Some(&self.dir)),
            };
            if binding.provider.is_some() {
                self.provider = binding.provider.clone();
            }
            if changed {
                // Only a harness change invalidates the native session; a
                // model-only change resumes it with the new model.
                if harness_changed {
                    self.reset_cli_session();
                }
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
        let picked = default_model_with(&profile.harness, Some(&self.dir), home.as_deref(), false);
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
        // This binding was resolved from the profile, not chosen by the
        // operator, so a later live catalog may correct it.
        self.model_auto = true;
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
                        snap.recent_rows =
                            rows.iter().rev().take(6).map(|r| (r.seq, r.kind)).collect();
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
        if let Ok(mut codex) = self.warm_codex.try_lock() {
            if let Some(old) = codex.take() {
                std::thread::spawn(move || drop(old));
            }
        } else {
            let warm_codex = Arc::clone(&self.warm_codex);
            std::thread::spawn(move || {
                if let Ok(mut guard) = warm_codex.lock() {
                    guard.take();
                }
            });
        }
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
        // A cancelled plan keeps its worker channel until the thread's
        // completion message arrives; that window must stay busy.
        self.worker_rx.is_some()
            || self
                .plan_thread
                .as_ref()
                .is_some_and(|handle| !handle.is_finished())
    }

    /// Reap a finished plan thread. Only called after its completion message
    /// (or a channel disconnect), so the join is bounded and cannot strand the
    /// UI while a child is still being killed.
    fn finish_plan_thread(&mut self) {
        if let Some(handle) = self.plan_thread.take() {
            let _ = handle.join();
        }
    }

    fn push_entry(&mut self, entry: EntryKind) {
        let mut rendered = Vec::new();
        render_entry(
            &mut rendered,
            &entry,
            &self.palette,
            self.expand_tools,
            self.history_view,
            self.transcript_width,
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
                    self.transcript_width,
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
        self.cached_live_tail_lines.clear();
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
            if self.resumed_context.is_none() {
                self.resumed_context = Some(context);
            }
        }
        if let Some(skill) = self.skill_for_turn.take() {
            if self.pending_skill.is_none() {
                self.pending_skill = Some(skill);
            }
        }
    }

    /// Take the turn's accumulated reasoning for persistence, trimmed. The
    /// buffer is emptied so the next turn starts clean.
    fn take_turn_thought(&mut self) -> Option<String> {
        let thought = std::mem::take(&mut self.turn_thought);
        let trimmed = thought.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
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
        diagnostics::record(
            DiagnosticEventKind::WorkerFinish,
            Some("tui"),
            format!("worker cancelled · {reason}"),
        );
        // Drop the card first: the worker's reply channel closes and its
        // resolver answers `cancelled` instead of blocking forever.
        self.approval_modal = None;
        let elapsed = self
            .busy_since
            .map(|t| t.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        let partial_text = std::mem::take(&mut self.live_text);
        let mut partial_tools = std::mem::take(&mut self.live_tools);
        let partial_thought = self.take_turn_thought();
        for t in &mut partial_tools {
            if t.running {
                t.running = false;
                t.duration_ms = t.started_at.map(|s| s.elapsed().as_millis() as u64);
            }
        }
        if preserve_partial
            && (!partial_text.trim().is_empty()
                || !partial_tools.is_empty()
                || partial_thought.is_some())
        {
            self.push_entry(EntryKind::Assistant {
                harness: self.harness.clone(),
                text: partial_text,
                tools: partial_tools,
                footer: format!("{reason} · {elapsed:.1}s"),
                thought: partial_thought,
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
                ActiveCancel::Codex { handle, token } => {
                    token.mark_cancelled();
                    handle.cancel();
                    // Escalate to SIGTERM only if the protocol interrupt did
                    // not end *this* turn in time.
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
                ActiveCancel::Builtin { flag, token } => {
                    token.mark_cancelled();
                    flag.store(true, Ordering::SeqCst);
                }
                ActiveCancel::Plan { flag, token } => {
                    token.mark_cancelled();
                    flag.store(true, Ordering::SeqCst);
                    self.plan_cancel_requested = true;
                }
            }
        }

        // A plan can still be reaping a killed child (or finishing its last
        // step). Never clear busy/worker_rx underneath it: that would let a
        // force-send start a second plan concurrently. The completion message
        // ends the turn and reaps the thread.
        if self
            .plan_thread
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
        {
            self.plan_cancel_requested = true;
            self.live_status = Some("cancelling plan…".into());
            return;
        }
        // The worker channel is about to be dropped, so a late `Finished`
        // event will never arrive. Resolve any tab still claiming to run;
        // otherwise the monitor shows a perpetual spinner after Ctrl+C.
        self.agents_pane.mark_cancelled(reason);
        self.finish_plan_thread();
        if self.acp_resume.is_some() {
            self.finish_acp_resume(Err("session/load cancelled".into()));
        }
        // The worker channel is being dropped before a completed reply was
        // observed: restore any in-flight handoff so the replacement or next
        // turn still delivers the resumed context.
        self.restore_pending_handoff();

        self.worker_rx = None;
        self.busy_since = None;
        self.live_status = None;
        self.plan_mode = PlanMode::Off;
        self.plan_cancel_requested = false;
        self.reset_live_stream();
        // The loop is being torn down: steers it never reached go back on the
        // queue instead of vanishing with the turn.
        self.requeue_steers();
    }

    /// Interrupt any active turn and immediately dispatch either the current
    /// composer text or the front queued prompt. On the built-in loop, the
    /// first force-send pivots in-place via the steering mailbox (preempting
    /// any active SSE stream or remaining tool batch while preserving KV-cache
    /// prefix continuity); a second force-send while a steer is already
    /// pending hard-interrupts the turn.
    fn force_send(&mut self) {
        let Some(msg) = self.take_outbound() else {
            self.role_toast =
                Some("nothing to force-send · type a message and press Ctrl+S or Alt+Enter".into());
            return;
        };
        if self.is_busy() {
            let builtin_running = matches!(
                self.active_cancel
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .as_ref(),
                Some(ActiveCancel::Builtin { .. })
            ) && self
                .plan_thread
                .as_ref()
                .is_none_or(|handle| handle.is_finished());
            if builtin_running && msg.images.is_empty() && self.steers().is_empty() {
                self.steer_prompt(msg.display, msg.text, msg.images);
                return;
            }
            self.cancel_active_turn(true, "steered");
            if !morpheus_runtime::turn_machine::can_dispatch_immediately_after_cancel(
                self.is_busy(),
            ) {
                // A cancelled plan is still reaping its child. Starting this
                // prompt now would run two plans at once; queue it instead.
                self.queued_prompts.push_back(msg);
                self.role_toast = Some("plan still stopping · message queued".into());
                return;
            }
            self.role_toast = Some("interrupted active turn · force-sent message".into());
        }
        self.failover_used_for_turn = false;
        self.dispatch_prompt_with_images(msg.display, msg.text, msg.images);
    }

    fn composer_message(&self) -> String {
        // Indentation and the final newline can be significant in a pasted block.
        if self.input.contains('\n') {
            self.input.clone()
        } else {
            self.input.trim().to_owned()
        }
    }

    /// Take the next message the operator meant to send: the composer draft when
    /// it has content, otherwise the front queued prompt.
    fn take_outbound(&mut self) -> Option<QueuedPrompt> {
        let raw_display = self.composer_message();
        if raw_display.trim().is_empty() && self.attached_images.is_empty() {
            return self.queued_prompts.pop_front();
        }
        let raw = self.expand_pasted_blocks(&raw_display);
        let (clean_prompt, images) = self.extract_attached_images(raw.clone());
        self.record_history(&raw_display, &raw, true);
        self.input.clear();
        self.cursor = 0;
        self.composer_scroll = 0;
        self.desired_col = None;
        Some(QueuedPrompt {
            display: raw_display,
            text: clean_prompt,
            images,
        })
    }

    fn steers(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.steer_mailbox
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn take_steers(&self) -> Vec<String> {
        std::mem::take(&mut *self.steers())
    }

    /// Put undelivered steers back at the front of the queue, in order. Used
    /// when the turn ends before a step boundary they could land on.
    fn requeue_steers(&mut self) {
        for (idx, text) in self.take_steers().into_iter().enumerate() {
            self.queued_prompts.insert(
                idx,
                QueuedPrompt {
                    display: text.clone(),
                    text,
                    images: Vec::new(),
                },
            );
        }
    }

    /// `/steer`: put a message in front of the running turn's next step instead
    /// of waiting for the turn to end (which is what a plain Enter / queued
    /// prompt does).
    ///
    /// Only the built-in loop owns a step boundary it can be steered at; the
    /// external CLI and ACP harnesses run the whole turn themselves, so there a
    /// steer degrades to a queued prompt and says so.
    fn steer_prompt(&mut self, display: String, text: String, images: Vec<AttachedImage>) {
        if !self.is_busy() {
            self.role_toast = None;
            self.toast_seen = None;
            self.failover_used_for_turn = false;
            self.dispatch_prompt_with_images(display, text, images);
            return;
        }
        match morpheus_runtime::turn_machine::classify_busy_steer(
            harness_supports_freehand_in_tui(&self.harness),
            !images.is_empty(),
        ) {
            morpheus_runtime::turn_machine::BusySteerAction::MailboxSteer => {
                // The built-in loop owns a step boundary it can be steered at
                // without interrupting: the mailbox lands before its next model
                // call.
                let transcript_text = if text.trim().is_empty() {
                    display.clone()
                } else {
                    text.clone()
                };
                let expanded = (!text.trim().is_empty() && text != display).then(|| text.clone());
                self.steers().push(text);
                self.record_visual_transcript(
                    PreviewRole::User,
                    None,
                    None,
                    transcript_text,
                    Vec::new(),
                    None,
                    None,
                );
                self.push_entry(EntryKind::User {
                    text: display,
                    expanded,
                });
                self.role_toast = Some("steered · pivoting mid-turn".into());
                self.toast_seen = None;
                return;
            }
            morpheus_runtime::turn_machine::BusySteerAction::InterruptAndContinue => {}
        }
        // An external harness owns the whole turn, and ACP has no steering
        // message. The closest real steer is to interrupt at the current step
        // and continue on the same warm session with the instruction attached.
        let steer = format!(
            "[MORPHEUS STEER] Continue the interrupted turn, incorporating this instruction:\n{text}"
        );
        self.cancel_active_turn(true, "steered");
        if !morpheus_runtime::turn_machine::can_dispatch_immediately_after_cancel(self.is_busy()) {
            // A cancelled plan is still reaping its child. Queue the steer
            // instead of launching a second turn concurrently.
            self.queued_prompts.push_back(QueuedPrompt {
                display,
                text: steer,
                images,
            });
            self.role_toast = Some("plan still stopping · steer queued".into());
            self.toast_seen = None;
            return;
        }
        self.failover_used_for_turn = false;
        self.role_toast = Some("steered · interrupted the current step".into());
        self.toast_seen = None;
        self.dispatch_prompt_with_images(display, steer, images);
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
            self.remember_pasted_block(PastedBlock {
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
        self.role_toast =
            Some("clipboard is empty (copy an image or text, or drag an image file)".into());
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
        if text.contains('\n') {
            (text, active)
        } else {
            (text.trim().to_owned(), active)
        }
    }

    fn remember_pasted_block(&mut self, block: PastedBlock) {
        if let Some(id) = parse_paste_id(&block.tag) {
            self.next_paste_id = self.next_paste_id.max(id + 1);
        }
        if let Some(existing) = self.pasted_blocks.iter_mut().find(|b| b.tag == block.tag) {
            existing.content = block.content;
            return;
        }
        self.pasted_blocks.push(block);
        if self.pasted_blocks.len() > MAX_PASTED_BLOCKS {
            let excess = self.pasted_blocks.len() - MAX_PASTED_BLOCKS;
            self.pasted_blocks.drain(..excess);
        }
    }

    fn pasted_blocks_in(&self, text: &str) -> Vec<PastedBlock> {
        self.pasted_blocks
            .iter()
            .filter(|block| text.contains(&block.tag))
            .cloned()
            .collect()
    }

    fn expand_pasted_blocks(&self, text: &str) -> String {
        // Non-destructively substitute placeholders still present in the draft
        // so rejected slash commands, history recall, and draft restore never
        // orphan pasted payloads. Never scan inserted content for another tag.
        if self.pasted_blocks.is_empty() {
            return text.to_string();
        }
        let mut result = String::new();
        let mut rest = text;
        while let Some(i) = rest.find("[pasted text #") {
            result.push_str(&rest[..i]);
            rest = &rest[i..];
            if let Some(block) = self
                .pasted_blocks
                .iter()
                .find(|block| rest.starts_with(&block.tag))
            {
                result.push_str(&block.content);
                rest = &rest[block.tag.len()..];
            } else {
                result.push('[');
                rest = &rest[1..];
            }
        }
        result.push_str(rest);
        result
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
        let mut drafts = self.drafts.clone();
        let key = draft_key(&self.dir, &self.tab);
        let current = capped_draft(
            self.input.clone(),
            self.attached_images.clone(),
            self.pasted_blocks_in(&self.input),
        );
        if current.is_empty() {
            drafts.remove(&key);
        } else {
            drafts.insert(key, current);
        }
        let prefs = TuiPrefs {
            harness: Some(self.harness.clone()),
            model: Some(self.model.clone()),
            model_tier: Some(theme::model_tier_label(self.model_tier).to_string()),
            model_auto: Some(self.model_auto),
            provider: self.provider.clone(),
            base_url: self.base_url.clone(),
            api_key_env: self.api_key_env.clone(),
            drafts,
            role: Some(self.role.clone()),
            role_models: self.role_models.clone(),
            // The roster is file-backed (team.toml); never duplicate it here.
            orchestrator_team: OrchestratorTeam::default(),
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

    /// Snapshot the composer into the per-tab map before the tab changes.
    fn stash_current_draft(&mut self) {
        let key = draft_key(&self.dir, &self.tab);
        let current = capped_draft(
            self.input.clone(),
            self.attached_images.clone(),
            self.pasted_blocks_in(&self.input),
        );
        if current.is_empty() {
            self.drafts.remove(&key);
        } else {
            self.drafts.insert(key, current);
        }
    }

    /// Restore the target tab's draft (empty when it has none).
    fn load_draft_for_current_tab(&mut self) {
        let draft = self
            .drafts
            .get(&draft_key(&self.dir, &self.tab))
            .cloned()
            .unwrap_or_default();
        self.input = draft.text;
        self.cursor = self.input.chars().count();
        self.attached_images = draft.images;
        self.next_image_id = self
            .attached_images
            .iter()
            .filter_map(|image| image.tag.trim_start_matches('#').parse::<usize>().ok())
            .max()
            .unwrap_or(0)
            + 1;
        for block in draft.pasted_blocks {
            self.remember_pasted_block(block);
        }
        self.slash_selection = 0;
    }

    fn any_modal_open(&self) -> bool {
        self.approval_modal.is_some()
            || self.auth_modal.is_some()
            || self.model_picker.is_some()
            || self.team_modal.is_some()
            || self.resume_picker.is_some()
            || self.tree_modal.is_some()
            || self.settings_modal.is_some()
            || self.plan_pane.is_some()
            || self.report_pane.is_some()
            || self.agents_pane.open
    }

    fn binding_context(&self) -> KeyContext {
        KeyContext {
            modal_open: self.any_modal_open(),
            busy: self.is_busy(),
            dry_run: self.dry_run,
            orchestrator: self.role == "orchestrator",
            composer_empty: self.input.trim().is_empty(),
        }
    }

    fn resolve_keybinding(&self, event: &BindingKey) -> Option<String> {
        self.keymap
            .resolve(event, &self.binding_context())
            .map(str::to_string)
    }

    /// Execute a configured global command. Unknown commands fall through so
    /// the built-in editing behavior still runs.
    fn run_keybinding(&mut self, command: &str) -> bool {
        match command {
            "app.models" => {
                self.model_picker =
                    Some(ModelPicker::open_from(&self.model_catalog, String::new()));
                true
            }
            "app.team" => {
                self.open_team_modal();
                true
            }
            "app.tools" => {
                self.expand_tools = !self.expand_tools;
                self.rebuild_rendered_entries();
                self.role_toast = Some(if self.expand_tools {
                    "details: expanded".into()
                } else {
                    "details: compact".into()
                });
                true
            }
            "app.inspector" => {
                self.show_inspector = !self.show_inspector;
                if self.show_inspector {
                    self.refresh_meta();
                }
                true
            }
            "app.agents" => {
                self.toggle_agents_pane();
                true
            }
            "app.plan" => {
                self.open_plan_pane();
                true
            }
            "app.suspend" => {
                self.should_suspend = true;
                true
            }
            "app.keybindings" => {
                self.show_keybindings();
                true
            }
            other => {
                self.push_system(
                    "keybinding",
                    format!("unknown command {other:?}"),
                    SystemTone::Warning,
                );
                false
            }
        }
    }

    fn toggle_agents_pane(&mut self) {
        if self.agents_pane.agents.is_empty() {
            self.role_toast =
                Some("no sub-agents yet · run an orchestrator plan or dispatch".into());
            return;
        }
        self.agents_pane.open = !self.agents_pane.open;
    }

    /// Queue an operator steer for the selected sub-agent. The shared mailbox
    /// is read by an in-process child at its next tool boundary, or folded into
    /// a plan step's next dispatch.
    fn push_agent_steer(&mut self, text: String) -> Option<String> {
        let Some(id) = self.agents_pane.current_id() else {
            self.role_toast = Some("no sub-agent selected".into());
            return None;
        };
        {
            let mut map = self
                .agent_steers
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let mailbox = map
                .entry(id.clone())
                .or_insert_with(|| Arc::new(Mutex::new(Vec::new())));
            let mut pending = mailbox.lock().unwrap_or_else(|poison| poison.into_inner());
            pending.push(text.clone());
        }
        self.agents_pane.push_steer(&id, text);
        self.role_toast = Some(format!(
            "steer queued for {id} · delivered at its next boundary or dispatch"
        ));
        Some(id)
    }

    fn show_keybindings(&mut self) {
        let source = self
            .keymap_source
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "built-in defaults".into());
        let mut lines: Vec<String> = self
            .keymap
            .bindings
            .iter()
            .map(|binding| {
                let mut chord = String::new();
                if binding.chord.uses_mod {
                    chord.push_str("mod+");
                }
                if binding.chord.ctrl {
                    chord.push_str("ctrl+");
                }
                if binding.chord.alt {
                    chord.push_str("alt+");
                }
                if binding.chord.shift {
                    chord.push_str("shift+");
                }
                if binding.chord.meta {
                    chord.push_str("meta+");
                }
                chord.push_str(&binding.chord.key);
                match binding.when_source.as_deref() {
                    Some(when) => {
                        format!("{chord:<16} {:<16} when {when}", binding.command)
                    }
                    None => format!("{chord:<16} {}", binding.command),
                }
            })
            .collect();
        if !self.keymap_warnings.is_empty() {
            lines.push(String::new());
            lines.push("warnings".into());
            lines.extend(
                self.keymap_warnings
                    .iter()
                    .map(|warning| format!("- {warning}")),
            );
        }
        lines.push(String::new());
        lines.push(format!(
            "file  {source}\nOnly modifier chords (or F1–F12) are accepted; typing keys are reserved.\nReload with /keybindings reload."
        ));
        self.push_system("keybindings", lines.join("\n"), SystemTone::Accent);
    }

    fn reload_keybindings(&mut self) {
        let (keymap, source, warnings) = load_keymap(&self.dir);
        self.keymap = keymap;
        self.keymap_source = source;
        self.keymap_warnings = warnings;
        self.show_keybindings();
    }

    /// Write roster edits to the file that owns them (a trusted workspace file
    /// if one exists, otherwise the user file) and refresh the change detector
    /// so the hot-reload poll does not bounce our own write back as external.
    fn persist_team(&mut self) {
        if cfg!(test) {
            return;
        }
        let config = team_config_from_state(&self.orchestrator_team);
        match team_config::save(&self.dir, &config) {
            Ok(_) => {
                self.team_fingerprint = team_file_fingerprint(&self.dir);
            }
            Err(error) => {
                self.push_system(
                    "orchestrator team",
                    format!("could not save roster: {error}"),
                    SystemTone::Warning,
                );
            }
        }
    }

    /// Reload `team.toml` when it changed on disk (external editor, `git
    /// checkout`, or the CLI). Returns true when the UI should redraw.
    fn poll_team_file(&mut self) -> bool {
        if cfg!(test) {
            return false;
        }
        let fingerprint = team_file_fingerprint(&self.dir);
        if fingerprint == self.team_fingerprint {
            return false;
        }
        self.team_fingerprint = fingerprint;
        match team_config::load(&self.dir) {
            Ok(load) => {
                self.orchestrator_team = state_team_from_config(&load.config);
                self.team_ignored_untrusted = load.workspace_ignored_untrusted;
                self.push_system(
                    "orchestrator team",
                    "team.toml reloaded",
                    SystemTone::Accent,
                );
            }
            Err(error) => {
                self.push_system(
                    "orchestrator team",
                    format!("roster file ignored: {error}"),
                    SystemTone::Warning,
                );
            }
        }
        true
    }

    /// Apply a posture change, persist it, and respawn the warm ACP session so
    /// its permission flags match the new posture on the next turn.
    fn set_permission(&mut self, next: PermissionPosture) {
        if self.permission == next {
            return;
        }
        self.permission = next;
        self.save_prefs();
        let harness = self.harness.clone();
        self.ensure_handoff_before_respawn(&harness, &harness);
        self.reset_warm_acp();
        self.prewarm_acp();
        self.role_toast = Some(match next {
            PermissionPosture::Reject => {
                "permission: reject (read-only · approvals refused)".into()
            }
            PermissionPosture::Ask => "permission: ask (approval cards; CLIs fail closed)".into(),
            PermissionPosture::Allow => {
                "permission: allow (YOLO · auto-approves tools · still asks questions)".into()
            }
        });
    }

    fn current_auth_epoch(&self, harness: &str) -> u64 {
        read_harness_auth_epoch(self.auth_epoch_path.as_deref(), harness)
    }

    fn bump_auth_epoch(&self, harness: &str) -> u64 {
        bump_harness_auth_epoch(self.auth_epoch_path.as_deref(), harness)
    }

    fn has_session_for(&self, canonical_harness: &str) -> bool {
        if is_acp_harness(canonical_harness) {
            return self.warm_acp.try_lock().ok().is_some_and(|g| {
                g.as_ref()
                    .is_some_and(|w| canonical_auth_harness(&w.harness) == canonical_harness)
            });
        }
        if canonical_harness == "codex" {
            return self.warm_codex.try_lock().ok().is_some_and(|g| {
                g.as_ref()
                    .is_some_and(|w| canonical_auth_harness(&w.harness) == canonical_harness)
            });
        }
        self.cli_session.try_lock().ok().is_some_and(|g| {
            g.as_ref()
                .is_some_and(|(h, _, _)| canonical_auth_harness(h) == canonical_harness)
        })
    }

    fn reset_cli_session(&self) {
        if let Ok(mut guard) = self.cli_session.lock() {
            *guard = None;
        }
    }

    fn set_cli_session(&self, harness: &str, session_id: &str) {
        let key = canonical_auth_harness(harness);
        let epoch = self.current_auth_epoch(&key);
        if let Ok(mut guard) = self.cli_session.lock() {
            *guard = Some((key, session_id.to_string(), epoch));
        }
    }

    fn refresh_harness_commands(&mut self) {
        self.harness_commands = discover_harness_commands(&self.dir, &self.harness);
        self.custom_commands = discover_custom_commands(&self.dir);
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

    /// The prompt a quota failover should retry. An internal repair/final-turn
    /// keeps its own instructions; an ordinary turn uses the user request.
    fn failover_dispatch(&self) -> Option<(String, bool, Vec<AttachedImage>)> {
        if let Some(inflight) = self.plan_inflight.as_ref() {
            return Some((
                inflight.prompt.clone(),
                inflight.internal,
                if inflight.internal {
                    Vec::new()
                } else {
                    self.last_prompt_images.clone()
                },
            ));
        }
        self.last_prompt
            .clone()
            .map(|prompt| (prompt, false, self.last_prompt_images.clone()))
    }

    fn try_quota_failover(&mut self, failed_harness: &str) -> bool {
        if !self.auto_failover || self.failover_used_for_turn {
            return false;
        }
        let Some((prompt, internal, images)) = self.failover_dispatch() else {
            return false;
        };
        let candidates: Vec<&'static str> = all_harness_specs()
            .into_iter()
            .filter(|h| {
                h.name != "hashmal-py" && h.name != failed_harness && harness_is_available(h.name)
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
        } else {
            self.ensure_handoff_before_respawn(failed_harness, spec.name);
        }
        self.harness = spec.name.to_string();
        self.adapter_tier = spec.tier;
        if let Some(m) = default_model_for_harness(spec.name) {
            self.model = m.id;
            self.model_tier = m.tier;
            self.model_auto = true;
            if let Some(prov) = m.provider {
                self.provider = Some(prov);
            }
        }
        self.reset_cli_session();
        self.reset_warm_acp();
        self.refresh_harness_commands();
        self.record_current_role_binding();
        self.save_prefs();
        self.prewarm_acp();
        let switch_note = if login_command_for_harness(failed_harness, self.provider.as_deref())
            .is_some()
        {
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
        if internal {
            self.dispatch_internal_prompt(prompt);
        } else {
            self.dispatch_prompt_with_images(prompt.clone(), prompt, images);
        }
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
            HarnessFailure::Model => {
                if self.show_hints {
                    let hint = format_harness_failure_hint(harness, self.provider.as_deref(), kind);
                    self.push_system("hint", hint, SystemTone::Warning);
                }
                false
            }
            HarnessFailure::Quota => {
                self.auth_hub
                    .probe_one(harness, self.provider.clone(), self.dir.clone());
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

    fn prewarm_provider_origin(&self) {
        if let Some(prov) = self.provider.as_deref() {
            if let Ok(cfg) = ProviderConfig::resolve(prov, self.base_url.as_deref()) {
                morpheus_runtime::prewarm_provider_origin(&cfg.base_url);
            }
        }
    }

    fn prewarm_acp(&mut self) {
        self.prewarm_provider_origin();
        if self.acp_resume.is_some() || !is_acp_harness(self.harness.as_str()) {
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
        let auth_epoch_path = self.auth_epoch_path.clone();
        std::thread::spawn(move || {
            let spawn_epoch = read_harness_auth_epoch(auth_epoch_path.as_deref(), &harness);
            // Brief check without holding the mutex across `AcpSession::spawn()`,
            // so the UI thread and replacement turns never stall on cold spawn.
            if let Ok(mut guard) = warm_acp.try_lock() {
                let already_warm = guard.as_mut().is_some_and(|w| {
                    w.harness == harness
                        && w.model == model
                        && w.permission == permission
                        && w.auth_epoch == spawn_epoch
                        && w.session.is_alive()
                });
                if already_warm {
                    return;
                }
            }
            let (program, args) = acp_launch(&harness, permission, &model);
            let Ok(mut session) = AcpSession::spawn(program, &args, &dir) else {
                return;
            };
            if warm_acp_gen.load(Ordering::Acquire) != my_gen
                || read_harness_auth_epoch(auth_epoch_path.as_deref(), &harness) != spawn_epoch
            {
                drop(session);
                return;
            }
            if harness != "reasonix" && !model.is_empty() && model != "default" {
                if let Some(lvl) = effort.as_deref() {
                    let _ =
                        session.set_model(&format!("{model}-{lvl}")) || session.set_model(&model);
                } else {
                    let _ = session.set_model(&model);
                }
            }
            if warm_acp_gen.load(Ordering::Acquire) != my_gen
                || read_harness_auth_epoch(auth_epoch_path.as_deref(), &harness) != spawn_epoch
            {
                drop(session);
                return;
            }
            if let Ok(mut guard) = warm_acp.lock() {
                let already_warm = guard.as_mut().is_some_and(|w| {
                    w.harness == harness
                        && w.model == model
                        && w.permission == permission
                        && w.auth_epoch == spawn_epoch
                        && w.session.is_alive()
                });
                if !already_warm
                    && warm_acp_gen.load(Ordering::Acquire) == my_gen
                    && read_harness_auth_epoch(auth_epoch_path.as_deref(), &harness)
                        == spawn_epoch
                {
                    *guard = Some(WarmAcp {
                        harness,
                        model,
                        needs_model: false,
                        effort,
                        permission,
                        auth_epoch: spawn_epoch,
                        session,
                    });
                }
            }
        });
    }

    fn build_full_context_dump(
        &self,
        from_harness: &str,
        to_harness: &str,
    ) -> Option<(String, usize)> {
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
        let word_len = word.find(char::is_whitespace).unwrap_or(word.len());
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

    fn record_history(&mut self, display: &str, expanded: &str, persist: bool) {
        let trimmed = display.trim();
        if trimmed.is_empty() {
            return;
        }
        let pasted_blocks = self.pasted_blocks_in(trimmed);
        if self.history.last().map(|e| e.text.as_str()) != Some(trimmed) {
            self.history.push(HistoryEntry {
                text: trimmed.to_string(),
                pasted_blocks,
            });
            if self.history.len() > MAX_PROMPT_HISTORY {
                let excess = self.history.len() - MAX_PROMPT_HISTORY;
                self.history.drain(..excess);
            }
            if persist {
                let persisted = expanded.trim();
                append_prompt_history(if persisted.is_empty() {
                    trimmed
                } else {
                    persisted
                });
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
        matching_slash_commands(
            &self.input,
            &self.harness,
            &self.harness_commands,
            &self.custom_commands,
        )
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
            let pasted_blocks = self.pasted_blocks_in(&self.input);
            self.history_draft = Some(HistoryEntry {
                text: self.input.clone(),
                pasted_blocks,
            });
        }
        let next = match self.history_idx {
            None => self.history.len() - 1,
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_idx = Some(next);
        self.history_nav_pure = true;
        self.slash_selection = 0;
        let entry = self.history[next].clone();
        for block in entry.pasted_blocks {
            self.remember_pasted_block(block);
        }
        self.input = entry.text;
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
            if let Some(draft) = self.history_draft.take() {
                for block in draft.pasted_blocks {
                    self.remember_pasted_block(block);
                }
                self.input = draft.text;
            } else {
                self.input.clear();
            }
            self.cursor = self.input.len();
            self.composer_scroll = 0;
        } else {
            self.history_idx = Some(idx + 1);
            self.history_nav_pure = true;
            self.slash_selection = 0;
            let entry = self.history[idx + 1].clone();
            for block in entry.pasted_blocks {
                self.remember_pasted_block(block);
            }
            self.input = entry.text;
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
        // A turn that just finished must be on disk before discovery scans.
        flush_transcript_writes();
        self.session_index.refresh(&self.state_dir, &self.host);
        self.resume_picker = Some(ResumePicker::open(query));
    }

    fn open_auth_modal(&mut self) {
        self.auth_modal = Some(AuthModal::open_for(&self.harness));
        self.auth_hub
            .probe_all(self.provider.clone(), self.dir.clone());
    }

    fn open_team_modal(&mut self) {
        self.team_modal = Some(TeamModal::open());
    }

    fn open_team_modal_slot(&mut self, slot: TeamSlot) {
        self.team_modal = Some(TeamModal::open_at(slot));
    }

    /// Build a diagnostic report from the live process and open the exact
    /// payload in an editable review pane. This makes no network request.
    fn open_issue_report(&mut self, kind: IssueKind, description: &str) {
        let description = description.trim();
        if description.is_empty() {
            self.push_system(
                "usage",
                match kind {
                    IssueKind::Bug => "/bug <description>  open the diagnostic report review pane",
                    IssueKind::GitIssue => {
                        "/git_issue <description>  open the diagnostic report review pane"
                    }
                },
                SystemTone::Warning,
            );
            return;
        }
        let busy = self.is_busy();
        let context = DiagnosticContext {
            role: Some(self.role.clone()),
            harness: Some(self.harness.clone()),
            model: Some(self.model.clone()),
            provider: self.provider.clone(),
            permission: Some(self.permission.label().to_string()),
            phase: Some(if busy {
                self.live_status.clone().unwrap_or_else(|| "running".into())
            } else {
                "idle".into()
            }),
            worker_state: Some(if busy {
                "running".into()
            } else {
                "idle".into()
            }),
            worker_elapsed_ms: self
                .busy_since
                .map(|started| started.elapsed().as_millis() as u64),
            uptime_ms: self.started_at.elapsed().as_millis() as u64,
        };
        let report = diagnostics::build_report(kind, description, context);
        let target = IssueTarget::from_env();
        let draft = report.issue_draft(&target.repo, target.visibility.label());
        let auth = issues::auth_status();
        let status = if target.visibility.is_public_warning() {
            (
                "This repository is public or unverified: anyone can read the report.".to_string(),
                false,
            )
        } else {
            (
                "Review the exact title and body before submitting.".to_string(),
                true,
            )
        };
        diagnostics::record(
            DiagnosticEventKind::Note,
            Some("report"),
            format!(
                "{} report opened · fingerprint {}",
                kind.as_str(),
                &draft.fingerprint[..draft.fingerprint.len().min(8)]
            ),
        );
        self.report_pane = Some(ReportPane {
            kind,
            title: draft.title,
            body: draft.body,
            fingerprint: draft.fingerprint,
            target,
            auth,
            focus: ReportFocus::Title,
            editor: None,
            scroll: 0,
            status: Some(status),
            confirm_digest: None,
            comment_confirm: None,
            duplicates: Vec::new(),
            duplicate_selection: 0,
            duplicate_checked: false,
            task: None,
        });
        self.role_toast = Some(format!(
            "/{} review · nothing is sent until you confirm",
            kind.as_str()
        ));
        self.toast_seen = None;
    }

    /// Drain one GitHub worker result. Runs on the UI thread and never blocks.
    fn poll_report_task(&mut self) -> bool {
        let mut message: Option<ReportTaskMsg> = None;
        let mut disconnected = false;
        if let Some(pane) = self.report_pane.as_ref() {
            if let Some(rx) = pane.task.as_ref() {
                match rx.try_recv() {
                    Ok(value) => message = Some(value),
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(mpsc::TryRecvError::Disconnected) => disconnected = true,
                }
            }
        }
        if message.is_none() && !disconnected {
            return false;
        }
        if let Some(pane) = self.report_pane.as_mut() {
            pane.task = None;
        }
        match message {
            Some(ReportTaskMsg::Submitted(Ok(issue))) => {
                let title = self
                    .report_pane
                    .as_ref()
                    .map(|pane| pane.title.clone())
                    .unwrap_or_default();
                self.report_pane = None;
                self.push_system(
                    "issue created",
                    format!("#{} · {}\n{title}", issue.number, issue.url),
                    SystemTone::Success,
                );
                self.role_toast = Some(format!("issue #{} · {}", issue.number, issue.url));
                self.toast_seen = None;
            }
            Some(ReportTaskMsg::Submitted(Err(error))) => {
                if let Some(pane) = self.report_pane.as_mut() {
                    pane.set_status(format!("not submitted: {error}"), false);
                }
            }
            Some(ReportTaskMsg::Duplicates(Ok(duplicates))) => {
                if let Some(pane) = self.report_pane.as_mut() {
                    let count = duplicates.len();
                    pane.duplicates = duplicates;
                    pane.duplicate_selection = 0;
                    pane.duplicate_checked = true;
                    pane.set_status(
                        if count == 0 {
                            "no existing report with this diagnostic fingerprint".to_string()
                        } else {
                            format!(
                                "{count} existing report(s) share this fingerprint · [l] link · [c] comment"
                            )
                        },
                        true,
                    );
                }
            }
            Some(ReportTaskMsg::Duplicates(Err(error))) => {
                if let Some(pane) = self.report_pane.as_mut() {
                    pane.set_status(format!("duplicate check failed: {error}"), false);
                }
            }
            Some(ReportTaskMsg::Commented(number, Ok(comment))) => {
                self.report_pane = None;
                self.push_system(
                    "issue comment created",
                    format!("#{number} · {}", comment.url),
                    SystemTone::Success,
                );
                self.role_toast = Some(format!("commented on #{number} · {}", comment.url));
                self.toast_seen = None;
            }
            Some(ReportTaskMsg::Commented(number, Err(error))) => {
                if let Some(pane) = self.report_pane.as_mut() {
                    pane.comment_confirm = None;
                    pane.set_status(format!("comment on #{number} failed: {error}"), false);
                }
            }
            None => {
                if disconnected {
                    if let Some(pane) = self.report_pane.as_mut() {
                        pane.set_status("GitHub worker stopped unexpectedly", false);
                    }
                }
            }
        }
        true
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
        self.persist_team();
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
                    let canonical_key = canonical_auth_harness(&harness_name);
                    let status = entry.status;
                    let account = entry.account.clone();
                    let detail = entry.detail.clone();
                    let buckets = entry.quota_buckets.clone();
                    if let Some(slot) = self
                        .auth_hub
                        .entries
                        .iter_mut()
                        .find(|e| e.harness == harness_name)
                    {
                        *slot = entry;
                    }
                    let settled_transition = if status != AuthStatusKind::Checking {
                        let prev = self.auth_hub.last_settled.get(&canonical_key);
                        let changed_auth = match prev {
                            Some((prev_status, prev_account, prev_detail)) => {
                                let signed_out = matches!(
                                    prev_status,
                                    AuthStatusKind::SignedIn
                                        | AuthStatusKind::QuotaExhausted
                                        | AuthStatusKind::ApiKeyReady
                                ) && matches!(
                                    status,
                                    AuthStatusKind::SignedOut | AuthStatusKind::ApiKeyMissing
                                );
                                let account_changed = canonical_key != "agy"
                                    && *prev_status == AuthStatusKind::SignedIn
                                    && status == AuthStatusKind::SignedIn
                                    && (prev_account != &account || prev_detail != &detail);
                                let signed_in_over_warm = matches!(
                                    prev_status,
                                    AuthStatusKind::SignedOut | AuthStatusKind::ApiKeyMissing
                                ) && matches!(
                                    status,
                                    AuthStatusKind::SignedIn
                                        | AuthStatusKind::QuotaExhausted
                                        | AuthStatusKind::ApiKeyReady
                                ) && (canonical_key != "agy"
                                    || self.has_session_for(&canonical_key));
                                signed_out || account_changed || signed_in_over_warm
                            }
                            None => false,
                        };
                        self.auth_hub
                            .last_settled
                            .insert(canonical_key.clone(), (status, account, detail));
                        let already_bumped =
                            self.auth_hub.consume_bumped_probe(&canonical_key);
                        changed_auth && !already_bumped
                    } else {
                        false
                    };
                    if settled_transition {
                        self.bump_auth_epoch(&canonical_key);
                        if canonical_key == canonical_auth_harness(&self.harness) {
                            let harness = self.harness.clone();
                            self.ensure_handoff_before_respawn(&harness, &harness);
                            self.reset_cli_session();
                            self.reset_warm_acp();
                        }
                    }
                    if harness_name == self.harness {
                        if harness_name == "agy" {
                            match status {
                                AuthStatusKind::SignedOut => {
                                    // The initial out-of-band usage probe may finish
                                    // after a successful ACP handshake. Only a later
                                    // change of account should invalidate that session.
                                    if self.auth_hub.startup_notified {
                                        let harness = self.harness.clone();
                                        self.ensure_handoff_before_respawn(&harness, &harness);
                                        self.reset_warm_acp();
                                    } else {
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
                    if matches!(action, AuthAction::Logout | AuthAction::SwitchAccount) {
                        if ok || follow_up_login.is_some() {
                            self.bump_auth_epoch(&harness);
                            self.auth_hub.mark_bumped_for_probe(&harness);
                        }
                        if canonical_auth_harness(&harness)
                            == canonical_auth_harness(&self.harness)
                        {
                            self.ensure_handoff_before_respawn(&harness, &harness);
                            self.reset_cli_session();
                            self.reset_warm_acp();
                        }
                    }
                    if let Some(next) = follow_up_login {
                        follow_ups.push(next);
                    } else {
                        self.auth_hub
                            .probe_one(&harness, self.provider.clone(), self.dir.clone());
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

    fn trigger_auth_login(&mut self, harness: &str, pi_provider: Option<&str>, reopen_modal: bool) {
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
        let Some((program, args)) = login_command_for_harness(harness, resolved_prov.as_deref())
        else {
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

        let Some(login) = self.auth_modal.as_mut().and_then(|m| m.active_login.take()) else {
            return dirty;
        };
        let snap = login
            .session
            .snapshot(self.palette.text, self.palette.surface_alt);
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

        if ok {
            self.bump_auth_epoch(&login.harness);
            self.auth_hub.mark_bumped_for_probe(&login.harness);
        }
        if canonical_auth_harness(&login.harness) == canonical_auth_harness(&self.harness) {
            self.ensure_handoff_before_respawn(&login.harness, &login.harness);
            self.reset_cli_session();
            self.reset_warm_acp();
        }
        self.model_catalog.refresh();
        self.auth_hub.startup_notified = false;
        self.auth_hub
            .probe_one(&login.harness, self.provider.clone(), self.dir.clone());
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
        let Some(mut login) = self.auth_modal.as_mut().and_then(|m| m.active_login.take()) else {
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
        if harness == "morpheus" {
            let msg = "built-in morpheus uses API keys from env (e.g. ANTHROPIC_API_KEY / DEEPSEEK_API_KEY) — nothing to log out".to_string();
            if let Some(m) = self.auth_modal.as_mut() {
                m.status_line = Some((msg, false));
            } else {
                self.push_system("logout", msg, SystemTone::Warning);
            }
            return;
        }

        // Bump the shared per-harness auth epoch and drop any warm ACP / CLI
        // session for this harness before any early return (including opencode).
        self.bump_auth_epoch(harness);
        self.auth_hub.mark_bumped_for_probe(harness);
        if canonical_auth_harness(harness) == canonical_auth_harness(&self.harness) {
            self.ensure_handoff_before_respawn(harness, harness);
            self.reset_cli_session();
            self.reset_warm_acp();
        }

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

        let resolved_prov = if harness == "pi" {
            Some(self.selected_pi_provider(pi_provider))
        } else {
            self.provider.clone()
        };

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
                follow_up_login: if ok || follow_up_login {
                    follow_up
                } else {
                    None
                },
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
            base_url: default_m.as_ref().and_then(|m| m.base_url.clone()),
            api_key_env: default_m.as_ref().and_then(|m| m.api_key_env.clone()),
            is_default: true,
        };
        self.apply_model_choice(choice);
        // The auth hub picked the harness default, not the operator.
        self.model_auto = true;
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
        let mut pivoted_partials: Vec<EntryKind> = Vec::new();
        let mut plan_done: Option<Box<PlanCompletion>> = None;
        let mut plan_blocked: Option<String> = None;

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
                                self.live_status =
                                    Some(format!("turn {turn} · fuel {remaining_fuel}"));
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
                                    .or_else(|| {
                                        self.live_tools.iter().rposition(|t| t.tool == tool)
                                    });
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
                                self.live_stream_chars =
                                    self.live_stream_chars.saturating_add(text.chars().count());
                                self.live_text.push_str(&text);
                                self.live_text_version = self.live_text_version.wrapping_add(1);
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
                            BuiltinEvent::Steered {
                                turn,
                                preempted_stream,
                                skipped_tools,
                            } => {
                                if preempted_stream
                                    && (!self.live_text.trim().is_empty()
                                        || !self.live_tools.is_empty())
                                {
                                    let partial = std::mem::take(&mut self.live_text);
                                    let tools = std::mem::take(&mut self.live_tools);
                                    pivoted_partials.push(EntryKind::Assistant {
                                        harness: self.harness.clone(),
                                        text: partial,
                                        tools,
                                        footer: "steered · pivoted mid-stream".into(),
                                        thought: None,
                                    });
                                    self.live_text_version = self.live_text_version.wrapping_add(1);
                                }
                                self.live_status = Some(if preempted_stream {
                                    format!("turn {turn} · pivoted mid-stream")
                                } else if skipped_tools > 0 {
                                    format!(
                                        "turn {turn} · steered (skipped {skipped_tools} tool{})",
                                        if skipped_tools == 1 { "" } else { "s" }
                                    )
                                } else {
                                    format!("turn {turn} · applying steer")
                                });
                            }
                            BuiltinEvent::AssistantText { .. } | BuiltinEvent::Refused { .. } => {}
                        }
                    }
                    Ok(WorkerMsg::Status(status)) => {
                        self.live_status = Some(status.clone());
                        self.live_last_event_at = Some(Instant::now());
                        diagnostics::record(DiagnosticEventKind::Phase, Some("tui"), status);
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
                        // Keep a larger tail of the same stream for the saved
                        // entry. It is bounded so a runaway reasoner cannot grow
                        // the process without limit.
                        self.turn_thought.push_str(&chunk);
                        if self.turn_thought.len() > TURN_THOUGHT_MAX_BYTES {
                            let mut start =
                                self.turn_thought.len() - TURN_THOUGHT_MAX_BYTES * 3 / 4;
                            while !self.turn_thought.is_char_boundary(start) {
                                start += 1;
                            }
                            self.turn_thought.drain(..start);
                        }
                        self.live_status = Some("thinking".into());
                        changed = true;
                    }
                    Ok(WorkerMsg::ToolStart { tool, summary }) => {
                        self.live_status = Some(format!("running {tool}"));
                        self.live_phase_thought = false;
                        self.live_last_event_at = Some(Instant::now());
                        diagnostics::record(
                            DiagnosticEventKind::ToolCall,
                            Some("tui"),
                            format!("tool {tool}"),
                        );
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
                        diagnostics::record(
                            DiagnosticEventKind::ToolResult,
                            Some("tui"),
                            format!("tool {tool} error={is_error}"),
                        );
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
                    Ok(WorkerMsg::Usage(usage)) => {
                        self.context_usage = Some(usage);
                        changed = true;
                    }
                    Ok(WorkerMsg::Permission { request, reply }) => {
                        self.live_status = Some(if request.is_question() {
                            "waiting for your answer".into()
                        } else {
                            "waiting for your approval".into()
                        });
                        diagnostics::record(
                            DiagnosticEventKind::Phase,
                            Some("tui"),
                            "waiting for operator approval",
                        );
                        self.live_last_event_at = Some(Instant::now());
                        self.approval_modal = Some(ApprovalModal {
                            request,
                            selected: 0,
                            reply: Some(reply),
                        });
                        changed = true;
                    }
                    Ok(WorkerMsg::DispatchEvent(event)) => {
                        self.agents_pane.apply(event);
                        changed = true;
                    }
                    Ok(WorkerMsg::PlanDone(completion)) => {
                        self.worker_rx = None;
                        self.busy_since = None;
                        self.live_status = None;
                        plan_done = Some(completion);
                        changed = true;
                        break;
                    }
                    Ok(WorkerMsg::PlanBlocked(reason)) => {
                        self.worker_rx = None;
                        self.busy_since = None;
                        self.live_status = None;
                        plan_blocked = Some(reason);
                        changed = true;
                        break;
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

        for partial_entry in pivoted_partials {
            let trailing_user = if matches!(self.entries.last(), Some(EntryKind::User { .. })) {
                self.entries.pop().map(|entry| {
                    self.transcript_bytes =
                        self.transcript_bytes.saturating_sub(entry_size(&entry));
                    let rendered = self.rendered_entries.pop().flatten();
                    let height = self.rendered_entry_heights.pop();
                    (entry, rendered, height)
                })
            } else {
                None
            };
            self.push_entry(partial_entry);
            if let Some((entry, rendered, height)) = trailing_user {
                self.transcript_bytes = self.transcript_bytes.saturating_add(entry_size(&entry));
                self.entries.push(entry);
                self.rendered_entries.push(rendered);
                self.rendered_entry_heights.push(height.unwrap_or((0, 0)));
            }
        }

        if let Some(completion) = plan_done {
            let cancelled = self.plan_cancel_requested
                || completion.outcome.stopped.as_deref() == Some("cancelled");
            diagnostics::record(
                DiagnosticEventKind::WorkerFinish,
                Some("tui"),
                format!(
                    "plan finished cancelled={cancelled} stopped={:?} rounds={} steps={}",
                    completion.outcome.stopped,
                    completion.outcome.rounds,
                    completion.outcome.steps.len()
                ),
            );
            self.finish_plan_thread();
            self.plan_cancel_requested = false;
            let PlanCompletion {
                plan,
                outcome,
                result_block,
            } = *completion;
            self.agents_pane.finish_plan(&outcome, cancelled);
            self.agent_steers
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clear();
            self.worker_rx = None;
            self.busy_since = None;
            self.live_status = None;
            self.reset_live_stream();
            self.live_tools.clear();
            // A completed plan turn consumes the same one-shot skill/handoff
            // context as a normal assistant turn; a cancelled plan restores it
            // so the next turn still delivers resumed context.
            if cancelled {
                self.restore_pending_handoff();
            } else {
                self.pending_handoff = None;
                self.skill_for_turn = None;
            }
            if cancelled {
                // The operator stopped the plan: never synthesize a result as
                // if it had finished, and let a queued prompt run next.
                self.plan_mode = PlanMode::Off;
                self.push_system(
                    "plan cancelled",
                    "the plan was stopped before it finished",
                    SystemTone::Warning,
                );
                self.requeue_steers();
                if let Some(next_prompt) = self.queued_prompts.pop_front() {
                    self.role_toast = None;
                    self.toast_seen = None;
                    self.failover_used_for_turn = false;
                    self.dispatch_prompt_with_images(
                        next_prompt.display,
                        next_prompt.text,
                        next_prompt.images,
                    );
                }
            } else {
                let incremental = self.decisions.active;
                let prompt =
                    self.decisions
                        .next(&self.plan_original_prompt, &outcome, &result_block);
                self.plan_mode = if self.decisions.active {
                    PlanMode::AwaitingPlan
                } else {
                    PlanMode::Synthesizing
                };
                let mut summary = plan_completion_summary(&plan, &outcome);
                if let Some(run_id) = self.plan_run_id.as_deref() {
                    summary.push_str(&format!("\nrun {run_id} · durable journal written"));
                }
                self.push_system("plan executed", summary, plan_outcome_tone(&outcome).into());
                if self.show_inspector {
                    self.refresh_meta();
                }
                self.requeue_steers();
                if incremental {
                    self.dispatch_internal_prompt(prompt);
                } else {
                    self.dispatch_prompt_with_images(
                        "/plan results".to_string(),
                        prompt,
                        Vec::new(),
                    );
                }
            }
            changed = true;
        }

        if let Some(reason) = plan_blocked {
            diagnostics::record_error("plan_blocked", Some("tui"), reason.clone());
            if let Some(run_id) = self.plan_run_id.as_deref() {
                if let Ok(journal) = PlanJournal::load(&self.state_dir, run_id) {
                    let _ = journal.update(|run| run.mark_interrupted());
                }
            }
            self.finish_plan_thread();
            self.plan_cancel_requested = false;
            self.restore_pending_handoff();
            self.plan_mode = PlanMode::Off;
            self.agents_pane.finish_blocked(&reason);
            self.agent_steers
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clear();
            self.push_system(
                "plan blocked",
                plan_blocked_message(&reason),
                SystemTone::Error,
            );
            // A blocked plan ends the turn like a finished worker, so a prompt
            // queued behind it must still get a chance to run.
            self.requeue_steers();
            if self.worker_rx.is_none() {
                if let Some(next_prompt) = self.queued_prompts.pop_front() {
                    self.role_toast = None;
                    self.toast_seen = None;
                    self.failover_used_for_turn = false;
                    self.dispatch_prompt_with_images(
                        next_prompt.display,
                        next_prompt.text,
                        next_prompt.images,
                    );
                }
            }
            changed = true;
        }

        if let Some(result) = done {
            diagnostics::record(
                DiagnosticEventKind::WorkerFinish,
                Some("tui"),
                match &result {
                    WorkerResult::Assistant { footer, .. } => {
                        format!("worker finished assistant · {footer}")
                    }
                    WorkerResult::AcpResume(_) => "ACP resume finished".to_string(),
                    WorkerResult::DryRun { .. } => "worker finished dry-run".to_string(),
                    WorkerResult::Refused { reason, .. } => {
                        format!("worker finished refused · {reason:?}")
                    }
                    WorkerResult::Error(error) => {
                        format!("worker finished error · {error}")
                    }
                },
            );
            self.worker_rx = None;
            self.busy_since = None;
            self.live_status = None;
            self.approval_modal = None;
            // Take the reasoning before the live buffers are cleared: the
            // finished turn must keep it, collapsed, in its entry.
            let turn_thought = self.take_turn_thought();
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
                    acp_session_id,
                    harness,
                    text,
                    tools,
                    footer,
                    next_fuel,
                } => {
                    if let Some(f) = next_fuel {
                        self.fuel = f;
                    }
                    let footer_failed =
                        footer.starts_with("exit ") || footer.starts_with("terminated");
                    let check_text = text.clone();
                    let check_harness = harness.clone();
                    let final_tools = if tools.is_empty() {
                        streamed_tools
                    } else {
                        tools
                    };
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
                    // A plan is rendered as its own card; never echo the raw
                    // JSON fence in the transcript or in replay/handoff.
                    let plan_summary = if self.role == "orchestrator"
                        && !is_builtin_harness(&check_harness)
                        && matches!(self.plan_mode, PlanMode::AwaitingPlan | PlanMode::Repairing)
                    {
                        match decision::parse(&check_text) {
                            PlanParse::Found(plan) => Some(plan_transcript_summary(&plan)),
                            _ => None,
                        }
                    } else {
                        None
                    };
                    let display_text = if plan_summary.is_some() {
                        if decision::is_action(&check_text) {
                            String::new()
                        } else {
                            strip_plan_blocks(&check_text)
                        }
                    } else {
                        check_text.clone()
                    };
                    // A plan-only reply has no prose of its own: the card below
                    // is the whole message, so do not leave an empty bubble.
                    let has_visible_reply =
                        !display_text.trim().is_empty() || !final_tools.is_empty();
                    if has_visible_reply {
                        self.push_entry(EntryKind::Assistant {
                            harness,
                            text: display_text.clone(),
                            tools: final_tools,
                            footer,
                            thought: turn_thought.clone(),
                        });
                    }
                    // The live card is not persisted, so keep a readable plan
                    // summary in the visual transcript instead of the raw JSON.
                    let transcript_text = match plan_summary {
                        Some(summary) if display_text.trim().is_empty() => summary,
                        Some(summary) => {
                            format!("{}\n\n{summary}", display_text.trim_end())
                        }
                        None => display_text.clone(),
                    };
                    self.pending_handoff = None;
                    self.skill_for_turn = None;
                    self.mark_resumed_handoff_delivered();
                    if !check_harness.starts_with("$ ") {
                        if !transcript_text.trim().is_empty() || !transcript_tools.is_empty() {
                            self.record_visual_transcript(
                                PreviewRole::Assistant,
                                Some(check_harness.clone()),
                                acp_session_id,
                                transcript_text,
                                transcript_tools,
                                Some(transcript_footer),
                                turn_thought,
                            );
                        }
                        failovered = self.maybe_emit_failure_hint(
                            &check_harness,
                            &check_text,
                            footer_failed,
                        );
                    }
                    let was_final_answer = self.plan_mode == PlanMode::FinalAnswer;
                    if was_final_answer
                        && !failovered
                        && (footer_failed || check_text.trim().is_empty())
                    {
                        // The final-answer turn itself failed: report that
                        // plainly instead of accepting a broken reply.
                        self.plan_mode = PlanMode::Off;
                        self.push_system(
                            "delegation skipped",
                            PLAN_DEGRADED_FAILED_NOTE,
                            SystemTone::Warning,
                        );
                    } else {
                        match plan_reply_gate(
                            &self.role,
                            &check_harness,
                            self.plan_mode,
                            failovered,
                            footer_failed,
                        ) {
                            PlanReplyGate::Classify => match classify_orchestrator_reply(
                                &self.role,
                                &check_harness,
                                self.plan_mode,
                                &check_text,
                            ) {
                                OrchestratorAction::Execute(plan) => {
                                    if self.decisions.active && !decision::is_action(&check_text) {
                                        self.plan_mode = PlanMode::Off;
                                        self.push_system(
                                            "delegation stopped",
                                            "expected one action, received a graph",
                                            SystemTone::Warning,
                                        );
                                    } else {
                                        self.decisions.active = decision::is_action(&check_text);
                                        self.propose_plan(plan);
                                    }
                                }
                                OrchestratorAction::Repair { error } => {
                                    self.decisions.active |= decision::is_action(&check_text);
                                    self.request_plan_repair_or_degrade(&error);
                                }
                                // A direct answer is a valid outcome, not a failure.
                                OrchestratorAction::DirectAnswer
                                    if self.decisions.active
                                        && !was_final_answer
                                        && check_text.trim().is_empty() =>
                                {
                                    self.request_plan_repair_or_degrade(
                                        "empty supervisor decision",
                                    );
                                }
                                OrchestratorAction::DirectAnswer => {
                                    let usable =
                                        !was_final_answer || final_answer_is_usable(&check_text);
                                    if was_final_answer {
                                        self.push_system(
                                            "delegation skipped",
                                            if usable {
                                                PLAN_DEGRADED_NOTE
                                            } else {
                                                PLAN_DEGRADED_FAILED_NOTE
                                            },
                                            SystemTone::Warning,
                                        );
                                    }
                                    self.plan_mode = PlanMode::Off;
                                    if self.decisions.active {
                                        self.decisions = Default::default();
                                        self.role_toast = None;
                                    } else if usable {
                                        self.role_toast =
                                            Some("answered directly; no plan executed".into());
                                    } else {
                                        self.role_toast = None;
                                    }
                                    self.toast_seen = None;
                                }
                                // The synthesis turn never accepts a second plan.
                                OrchestratorAction::SynthesizeOnly => {
                                    if decision::is_action(&check_text) {
                                        self.push_system("delegation stopped","worker blocked or action limit reached · additional action ignored", SystemTone::Warning);
                                    }
                                    self.decisions = Default::default();
                                    self.plan_mode = PlanMode::Off;
                                }
                                OrchestratorAction::None => {}
                            },
                            // A failover already re-dispatched this turn; the retry
                            // still owes the plan protocol an answer.
                            PlanReplyGate::KeepPlanMode => {}
                            PlanReplyGate::ClearPlanMode => self.plan_mode = PlanMode::Off,
                            PlanReplyGate::Ignore => {}
                        }
                    }
                }
                WorkerResult::AcpResume(result) => self.finish_acp_resume(result),
                WorkerResult::DryRun { title, body } => {
                    self.plan_mode = PlanMode::Off;
                    self.restore_pending_handoff();
                    self.push_system(title, body, SystemTone::Warning);
                }
                WorkerResult::Refused {
                    reason,
                    detail,
                    ledger,
                } => {
                    diagnostics::record_error(
                        format!("refusal:{reason:?}"),
                        Some("tui"),
                        detail.clone(),
                    );
                    let was_final_answer = self.plan_mode == PlanMode::FinalAnswer;
                    self.plan_mode = PlanMode::Off;
                    self.restore_pending_handoff();
                    self.push_entry(EntryKind::Refusal {
                        reason: refusal_code(reason).to_string(),
                        detail,
                        ledger,
                        hint: theme::refusal_hint(reason).to_string(),
                    });
                    if was_final_answer {
                        self.push_system(
                            "delegation skipped",
                            PLAN_DEGRADED_FAILED_NOTE,
                            SystemTone::Warning,
                        );
                    }
                }
                WorkerResult::Error(err) => {
                    diagnostics::record_error("worker", Some("tui"), err.clone());
                    let was_final_answer = self.plan_mode == PlanMode::FinalAnswer;
                    self.plan_mode = PlanMode::Off;
                    self.restore_pending_handoff();
                    // If a warm ACP or Codex child died during the turn, the
                    // worker dropped the warm slot; arm a fresh handoff so the
                    // next turn's respawned `session/new` retains context.
                    if self.resumed_context.is_none()
                        && (is_acp_harness(&self.harness) || self.harness == "codex")
                    {
                        let slot_empty = if is_acp_harness(&self.harness) {
                            self.warm_acp
                                .try_lock()
                                .ok()
                                .is_some_and(|g| g.is_none())
                        } else {
                            self.warm_codex
                                .try_lock()
                                .ok()
                                .is_some_and(|g| g.is_none())
                        };
                        if slot_empty {
                            let harness = self.harness.clone();
                            self.ensure_handoff_before_respawn(&harness, &harness);
                        }
                    }
                    let check_err = err.clone();
                    let active_harness = self.harness.clone();
                    self.push_system("error", err, SystemTone::Error);
                    if was_final_answer {
                        self.push_system(
                            "delegation skipped",
                            PLAN_DEGRADED_FAILED_NOTE,
                            SystemTone::Warning,
                        );
                    }
                    failovered = self.maybe_emit_failure_hint(&active_harness, &check_err, true);
                }
            }
            if self.show_inspector {
                self.refresh_meta();
            }
            // A steer that arrived too late for a step boundary is still the
            // operator's intent: send it as the next prompt, never drop it.
            self.requeue_steers();
            // The resume picker refreshes on open; don't rescan every harness
            // home after every single turn.
            if !failovered && self.worker_rx.is_none() && self.pending_plan.is_none() {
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
            diagnostics::record_error(
                "worker_disconnect",
                Some("tui"),
                "worker channel disconnected".to_string(),
            );
            self.finish_plan_thread();
            self.plan_cancel_requested = false;
            self.worker_rx = None;
            self.busy_since = None;
            self.live_status = None;
            self.plan_mode = PlanMode::Off;
            self.approval_modal = None;
            self.reset_live_stream();
            self.live_tools.clear();
            self.restore_pending_handoff();
            if self.acp_resume.is_some() {
                self.finish_acp_resume(Err("session/load worker stopped".into()));
            }
            self.push_system("cancelled", "worker stopped", SystemTone::Warning);
        }
        changed
    }

    fn submit(&mut self) {
        let raw_display = self.composer_message();
        if raw_display.trim().is_empty() {
            return;
        }
        let raw = self.expand_pasted_blocks(&raw_display);
        let (clean_prompt, images) = self.extract_attached_images(raw.clone());
        self.record_history(&raw_display, &raw, true);
        self.input.clear();
        self.cursor = 0;
        self.composer_scroll = 0;
        self.desired_col = None;

        if images.is_empty() {
            if let Some(cmd) = crate::commands::strip_slash_command(&raw) {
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

    /// Run a blocking job off the UI thread and report its result as one
    /// system message. `label` names the activity in the toast.
    fn spawn_task<F>(&mut self, label: &str, title: impl Into<String>, job: F)
    where
        F: FnOnce() -> (String, SystemTone) + Send + 'static,
    {
        if self.task_rx.is_some() {
            self.role_toast = Some(format!("{label}: a background task is already running"));
            return;
        }
        let title = title.into();
        let (tx, rx) = mpsc::channel();
        self.task_rx = Some(rx);
        self.role_toast = Some(format!("{label}: {title} ..."));
        std::thread::spawn(move || {
            let (body, tone) = job();
            let _ = tx.send(McpProbeMsg { title, body, tone });
        });
    }

    fn poll_mcp(&mut self) -> bool {
        let Some(rx) = self.task_rx.take() else {
            return false;
        };
        match rx.try_recv() {
            Ok(msg) => {
                self.push_system(msg.title, msg.body, msg.tone);
                true
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.task_rx = Some(rx);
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
            Some("turn") | Some("t") => {
                let target = rest.get(1).map(|s| (*s).to_string());
                DiffMode::Turn(target)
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
                let short =
                    &outcome.restored.commit_oid[..8.min(outcome.restored.commit_oid.len())];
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
                // Pair the transcript when this checkpoint maps to a live
                // prompt. If it does not, say so instead of silently leaving
                // files and conversation in different states.
                match prompt_entry_for_label(&self.entries, &outcome.restored.label) {
                    Some(index) => {
                        let dropped = self.entries.len().saturating_sub(index);
                        self.finish_rewind(index);
                        body.push_str(&format!(
                            "\ntranscript rewound · dropped {dropped} entr{} (turn #{} onwards)",
                            if dropped == 1 { "y" } else { "ies" },
                            index + 1
                        ));
                    }
                    None => body.push_str(
                        "\ntranscript unchanged · no live prompt matches this checkpoint\n           use /rewind for checkpoint-first rewinds, /tree for conversation-only branches",
                    ),
                }
                self.push_system("undo complete", body, SystemTone::Success);
                self.role_toast = Some(format!("restored checkpoint {short}"));
            }
            Err(err) => {
                self.push_system("undo failed", err.to_string(), SystemTone::Error);
            }
        }
    }

    /// Atomic rewind: restore files to `checkpoint`, then drop the prompt it
    /// was captured for and everything after. Refuses before touching the
    /// workspace when the checkpoint has no matching live prompt.
    fn rewind_to_checkpoint(
        &mut self,
        checkpoint: &morpheus_runtime::GitCheckpoint,
    ) -> Result<String, String> {
        let Some(index) = prompt_entry_for_label(&self.entries, &checkpoint.label) else {
            return Err(format!(
                "checkpoint {} does not match any live prompt · nothing changed",
                checkpoint.id
            ));
        };
        // Duplicate prompts make the transcript cut ambiguous. Refuse rather
        // than guess which occurrence this checkpoint belongs to.
        let same_label = morpheus_runtime::list_checkpoints(&self.dir, &self.tab)
            .map_err(|error| format!("cannot list checkpoints: {error}"))?
            .iter()
            .filter(|candidate| candidate.label == checkpoint.label)
            .count();
        if same_label > 1 {
            return Err(format!(
                "{} checkpoints share the label {:?} · ambiguous, nothing changed (use /undo for files only)",
                same_label, checkpoint.label
            ));
        }
        let outcome =
            morpheus_runtime::restore_checkpoint(&self.dir, &self.tab, Some(&checkpoint.id))
                .map_err(|error| format!("file restore failed: {error} · transcript unchanged"))?;
        let dropped = self.entries.len().saturating_sub(index);
        self.finish_rewind(index);
        Ok(format!(
            "files      restored to {} ({} newer file(s) removed)\ntranscript dropped {dropped} entr{} (turn #{} onwards)\nsafety     {}",
            &outcome.restored.commit_oid[..8.min(outcome.restored.commit_oid.len())],
            outcome.files_removed,
            if dropped == 1 { "y" } else { "ies" },
            index + 1,
            outcome
                .safety_checkpoint
                .as_ref()
                .map(|cp| cp.id.clone())
                .unwrap_or_else(|| "(workspace already matched)".into())
        ))
    }

    /// Truncate the transcript so the turn at `index` and everything after it
    /// are gone, and drop provider sessions so the next turn starts clean.
    fn finish_rewind(&mut self, index: usize) {
        self.entries.truncate(index);
        self.queued_prompts.clear();
        self.pending_handoff = None;
        self.rebuild_rendered_entries();
        self.reset_cli_session();
        self.reset_warm_acp();
        self.refresh_meta();
        self.prewarm_acp();
    }

    fn handle_rewind(&mut self, rest: &[&str]) {
        let checkpoints = match morpheus_runtime::list_checkpoints(&self.dir, &self.tab) {
            Ok(checkpoints) => checkpoints,
            Err(error) => {
                self.push_system("rewind", error.to_string(), SystemTone::Error);
                return;
            }
        };
        // Only pre-turn checkpoints participate: their label is the prompt they
        // were captured for, which is also the transcript cut point.
        let candidates: Vec<&morpheus_runtime::GitCheckpoint> = checkpoints
            .iter()
            .filter(|checkpoint| prompt_entry_for_label(&self.entries, &checkpoint.label).is_some())
            .collect();
        if rest.is_empty() || matches!(rest.first().copied(), Some("list")) {
            if candidates.is_empty() {
                self.push_system(
                    "rewind",
                    "no rewindable checkpoints for this tab · checkpoints are captured before each non-read-only turn",
                    SystemTone::Accent,
                );
                return;
            }
            let lines: Vec<String> = candidates
                .iter()
                .take(20)
                .enumerate()
                .map(|(index, checkpoint)| {
                    let short = &checkpoint.commit_oid[..8.min(checkpoint.commit_oid.len())];
                    let turn = prompt_entry_for_label(&self.entries, &checkpoint.label)
                        .map(|entry| entry + 1)
                        .unwrap_or(0);
                    format!(
                        "{:>2}. {}  {}  turn #{}  {}",
                        index + 1,
                        short,
                        checkpoint.id,
                        turn,
                        checkpoint.label
                    )
                })
                .collect();
            self.push_system(
                format!("rewind points ({}, tab {})", candidates.len(), self.tab),
                format!(
                    "{}\n\n`/rewind <n|id>` restores files AND drops that turn and everything after it. Nothing moves if the two cannot be paired.",
                    lines.join("\n")
                ),
                SystemTone::Accent,
            );
            return;
        }
        let target = rest.join(" ");
        let chosen = candidates
            .iter()
            .copied()
            .find(|checkpoint| {
                checkpoint.id == target || checkpoint.commit_oid.starts_with(&target)
            })
            .or_else(|| {
                target
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .and_then(|index| candidates.get(index).copied())
            })
            .cloned();
        let Some(checkpoint) = chosen else {
            self.push_system(
                "rewind",
                format!("no rewindable checkpoint matching {target:?} · run `/rewind` to list"),
                SystemTone::Warning,
            );
            return;
        };
        match self.rewind_to_checkpoint(&checkpoint) {
            Ok(summary) => {
                self.push_system("rewind complete", summary, SystemTone::Success);
                self.role_toast = Some(format!("rewound to {}", checkpoint.label));
            }
            Err(error) => {
                self.push_system("rewind refused", error, SystemTone::Warning);
            }
        }
    }

    /// Restore the working tree to the checkpoint that matches the branch
    /// point: before the turn for a user row, after it for an assistant/tool
    /// row. Used by `/tree` so a transcript branch never leaves files behind.
    fn restore_files_for_entry(&self, entry_idx: usize) -> Result<(), String> {
        if morpheus_runtime::git_repo_root(&self.dir).is_none() {
            return Ok(());
        }
        let Some(user_idx) = user_entry_for_tree_index(&self.entries, entry_idx) else {
            return Ok(());
        };
        let prompt_label = match self.entries.get(user_idx) {
            Some(EntryKind::User { text, .. }) => checkpoint_label_for_prompt(text),
            _ => return Ok(()),
        };
        let keep_response = !matches!(self.entries.get(entry_idx), Some(EntryKind::User { .. }));
        let wanted = if keep_response {
            // Same transformation `create_checkpoint` applies to the after label.
            checkpoint_label_for_prompt(&format!("after {prompt_label}"))
        } else {
            prompt_label
        };
        let checkpoints = morpheus_runtime::list_checkpoints(&self.dir, &self.tab)
            .map_err(|error| format!("cannot list checkpoints: {error}"))?;
        let matching: Vec<&morpheus_runtime::GitCheckpoint> = checkpoints
            .iter()
            .filter(|checkpoint| checkpoint.label == wanted)
            .collect();
        if matching.len() > 1 {
            return Err(format!(
                "{} checkpoints share the label {:?} · ambiguous, refusing to guess",
                matching.len(),
                wanted
            ));
        }
        match matching.first().copied() {
            Some(checkpoint) => {
                morpheus_runtime::restore_checkpoint(&self.dir, &self.tab, Some(&checkpoint.id))
                    .map(|_| ())
                    .map_err(|error| format!("file restore failed: {error}"))
            }
            None => Err(format!(
                "no {} checkpoint for turn #{} · files would desync",
                if keep_response {
                    "after-turn"
                } else {
                    "pre-turn"
                },
                user_idx + 1
            )),
        }
    }

    fn switch_workspace_dir(&mut self, next_dir: PathBuf, next_tab: String) {
        self.stash_current_draft();
        self.dir = next_dir;
        self.tab = next_tab;
        self.load_draft_for_current_tab();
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
                            let w_canon =
                                std::fs::canonicalize(&w.path).unwrap_or_else(|_| w.path.clone());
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
                        let branch = wt
                            .branch
                            .clone()
                            .unwrap_or_else(|| format!("morpheus/{name}"));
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
                    Err(err) => {
                        self.push_system("worktree new failed", err.to_string(), SystemTone::Error)
                    }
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
                                &format!(
                                    "wt-{}",
                                    wt.path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or(target)
                                ),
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
                    Err(err) => {
                        self.push_system("worktree switch", err.to_string(), SystemTone::Error)
                    }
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
                    Err(err) => self.push_system(
                        "worktree remove failed",
                        err.to_string(),
                        SystemTone::Error,
                    ),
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
                    self.push_system(
                        "usage: /mcp show <name>",
                        "list names with /mcp",
                        SystemTone::Warning,
                    );
                    return;
                }
                let registry = self.mcp_registry();
                let Some(server) = registry.get(name.trim()) else {
                    self.push_system(
                        "unknown MCP server",
                        format!(
                            "no server named {:?}; /mcp lists {} discovered servers",
                            name.trim(),
                            registry.len()
                        ),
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
                        server
                            .headers
                            .keys()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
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
                self.spawn_task("mcp", title, move || {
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
                        "No enabled MCP servers returned tools. Check /mcp and /mcp show <name>."
                            .to_string()
                    } else {
                        if lines.len() > 120 {
                            lines.truncate(120);
                            lines.push(
                                "... (tool list truncated; /mcp tools <server> narrows it)".into(),
                            );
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
                    self.push_system(
                        "usage: /mcp call <server> <tool> [json-args]",
                        "missing tool name",
                        SystemTone::Warning,
                    );
                    return;
                };
                let args = if rest.len() > 3 {
                    rest[3..].join(" ")
                } else {
                    "{}".to_string()
                };
                let arguments: serde_json::Value =
                    match serde_json::from_str::<serde_json::Value>(&args) {
                        Ok(value) if value.is_object() => value,
                        Ok(_) => {
                            self.push_system(
                                "mcp call",
                                "arguments must be a JSON object",
                                SystemTone::Warning,
                            );
                            return;
                        }
                        Err(error) => {
                            self.push_system(
                                "mcp call",
                                format!("invalid JSON arguments: {error}"),
                                SystemTone::Warning,
                            );
                            return;
                        }
                    };
                let dir = self.dir.clone();
                let home = std::env::var_os("HOME").map(PathBuf::from);
                let trusted = morpheus_runtime::is_workspace_trusted(&dir);
                let server_owned = server.to_string();
                let tool_owned = tool.to_string();
                let title = format!("mcp call · {server} {tool}");
                self.spawn_task("mcp", title, move || {
                    let manager = McpManager::new(McpRegistry::discover(
                        Some(&dir),
                        home.as_deref(),
                        trusted,
                    ));
                    match manager.call_raw(&server_owned, &tool_owned, arguments) {
                        Ok(result) => {
                            let mut body = truncate_chars(&result.content, 8_000);
                            if !result.images.is_empty() {
                                body.push_str(&format!(
                                    "\n[{} image(s) returned]",
                                    result.images.len()
                                ));
                            }
                            (
                                body,
                                if result.is_error {
                                    SystemTone::Error
                                } else {
                                    SystemTone::Success
                                },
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
                            transport = rest.get(index).and_then(|value| {
                                match value.to_ascii_lowercase().as_str() {
                                    "stdio" => Some(McpTransport::Stdio),
                                    "http" | "streamable-http" => Some(McpTransport::Http),
                                    "sse" => Some(McpTransport::Sse),
                                    _ => None,
                                }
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
                            command
                                .extend(rest[index + 1..].iter().map(|value| (*value).to_string()));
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
                    self.push_system(
                        "mcp add",
                        "cannot resolve the Morpheus config directory",
                        SystemTone::Error,
                    );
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
                        morpheus_runtime::clear_mcp_disk_cache();
                        let mut body = format!("saved to {}", path.display());
                        if workspace && !morpheus_runtime::is_workspace_trusted(&self.dir) {
                            body.push_str(
                                "\nworkspace is not trusted; run `morpheus trust` before it loads",
                            );
                        }
                        self.push_system(format!("mcp · {name}"), body, SystemTone::Success);
                    }
                    Err(error) => {
                        self.push_system("mcp add failed", error.to_string(), SystemTone::Error)
                    }
                }
            }
            "remove" | "import" | "enable" | "disable" | "reload" => {
                if sub == "reload" {
                    morpheus_runtime::clear_mcp_caches();
                    morpheus_runtime::clear_mcp_disk_cache();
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
                        self.push_system(
                            "mcp import",
                            "cannot resolve the Morpheus config directory",
                            SystemTone::Error,
                        );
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
                            morpheus_runtime::clear_mcp_disk_cache();
                            let mut body = format!("{name} -> {}", path.display());
                            if workspace && !morpheus_runtime::is_workspace_trusted(&self.dir) {
                                body.push_str("\nworkspace is not trusted; run `morpheus trust` before it loads");
                            }
                            self.push_system("mcp · imported", body, SystemTone::Success);
                        }
                        Err(error) => self.push_system(
                            "mcp import failed",
                            error.to_string(),
                            SystemTone::Error,
                        ),
                    }
                    return;
                }
                let Some(path) = self.mcp_config_path(workspace) else {
                    self.push_system(
                        "mcp",
                        "cannot resolve the Morpheus config directory",
                        SystemTone::Error,
                    );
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
                        morpheus_runtime::clear_mcp_disk_cache();
                        self.push_system(
                            format!("mcp · {sub}"),
                            format!("{name} -> {}", path.display()),
                            SystemTone::Success,
                        );
                    }
                    Err(error) => {
                        self.push_system("mcp update failed", error.to_string(), SystemTone::Error)
                    }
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
                // The shutdown path (after the event loop) checkpoints any
                // in-flight turn exactly once. Checkpointing here as well would
                // append a duplicate `interrupted` transcript row.
                flush_transcript_writes();
                flush_persist_queue();
                self.should_quit = true;
            }
            "new" => {
                if self.is_busy() {
                    self.cancel_active_turn(false, "new session");
                }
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
                self.stash_current_draft();
                self.tab = next_tab;
                self.clear_entries();
                self.resumed_context = None;
                self.pending_handoff = None;
                self.last_prompt = None;
                self.last_prompt_images.clear();
                self.queued_prompts.clear();
                let _ = self.take_steers();
                self.reset_cli_session();
                self.reset_warm_acp();
                self.fuel = self.max_fuel;
                self.refresh_meta();
                self.session_index.refresh(&self.state_dir, &self.host);
                self.prewarm_acp();
                self.load_draft_for_current_tab();
                self.role_toast = Some(format!("new session · tab {}", self.tab));
            }
            "fork" => {
                if self.is_busy() {
                    self.cancel_active_turn(true, "forked session");
                }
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
                self.stash_current_draft();
                self.tab = fork_tab;
                let dump_note = if let Some((dump, turns)) =
                    self.build_full_context_dump(&self.harness, &self.harness)
                {
                    self.pending_handoff = None;
                    self.resumed_context = Some(dump);
                    format!(" ({turns} turns carried forward)")
                } else {
                    self.pending_handoff = None;
                    String::new()
                };
                self.reset_cli_session();
                self.reset_warm_acp();
                self.refresh_meta();
                self.prewarm_acp();
                self.load_draft_for_current_tab();
                self.push_system(
                    "forked session",
                    format!(
                        "{old_tab} -> {}{dump_note}\nUse /tree to switch back anytime.",
                        self.tab
                    ),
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
            "keybindings" | "keys" => {
                if matches!(rest.first().copied(), Some("reload")) {
                    self.reload_keybindings();
                } else {
                    self.show_keybindings();
                }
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
                    "mouse capture: on (wheel, click & drag-to-select auto-copy)".into()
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
                            let marker = if name == &self.memory_profile {
                                "▸ "
                            } else {
                                "  "
                            };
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
                            "supervisor   {sup}\nimplementer  {imp}\nreviewer     {rev}\n\nOpen interactive UI:               /team\nSet a slot to your current model:  /team <supervisor|implementer|reviewer>\nOr set explicitly:                 /team implementer reasonix/deepseek-flash\nClear a slot:                      /team <slot> clear\nEdit raw roster (diffable TOML):   /team edit"
                        ),
                        SystemTone::Accent,
                    );
                    return;
                }
                if slot_arg == "edit" {
                    match team_config::save_target(&self.dir) {
                        Ok(path) => {
                            self.persist_team();
                            if path.is_file() {
                                self.pending_team_edit = Some(path);
                                self.push_system(
                                    "orchestrator team",
                                    "opening roster in $EDITOR · save and quit to reload",
                                    SystemTone::Accent,
                                );
                            } else {
                                self.push_system(
                                    "orchestrator team",
                                    format!("roster file was not created at {}", path.display()),
                                    SystemTone::Warning,
                                );
                            }
                        }
                        Err(error) => self.push_system(
                            "orchestrator team",
                            format!("could not locate a roster file: {error}"),
                            SystemTone::Warning,
                        ),
                    }
                    return;
                }
                if slot_arg == "clear" {
                    let target = rest.get(1).copied();
                    match target {
                        Some("supervisor" | "orchestrator") => {
                            self.orchestrator_team.supervisor = None;
                            self.persist_team();
                            self.save_prefs();
                            self.push_system(
                                "orchestrator team",
                                "cleared supervisor slot",
                                SystemTone::Success,
                            );
                        }
                        Some("implementer") => {
                            self.orchestrator_team.implementer = None;
                            self.persist_team();
                            self.save_prefs();
                            self.push_system(
                                "orchestrator team",
                                "cleared implementer slot",
                                SystemTone::Success,
                            );
                        }
                        Some("reviewer") => {
                            self.orchestrator_team.reviewer = None;
                            self.persist_team();
                            self.save_prefs();
                            self.push_system(
                                "orchestrator team",
                                "cleared reviewer slot",
                                SystemTone::Success,
                            );
                        }
                        None | Some("all") => {
                            self.orchestrator_team = OrchestratorTeam::default();
                            self.persist_team();
                            self.save_prefs();
                            self.push_system(
                                "orchestrator team",
                                "cleared all team slots",
                                SystemTone::Success,
                            );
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
                    self.persist_team();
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
                        self.push_system(
                            "team",
                            format!("unknown harness '{h}'"),
                            SystemTone::Error,
                        );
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
                self.persist_team();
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
                            self.pending_skill = Some((skill.name.clone(), skill.prompt_block()));
                            self.role_toast =
                                Some(format!("skill queued for next prompt: {label}"));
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
                        lines.push(format!(
                            "... and {} more (filter with /skills <query>)",
                            filtered.len() - 30
                        ));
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
                        if trusted {
                            SystemTone::Success
                        } else {
                            SystemTone::Warning
                        },
                    );
                }
            }
            "diff" => {
                self.handle_diff(&rest);
            }
            "undo" => {
                self.handle_undo(&rest);
            }
            "rewind" => {
                self.handle_rewind(&rest);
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
                    self.push_system(
                        "copy",
                        "no assistant reply to copy yet",
                        SystemTone::Warning,
                    );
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
                    if p.is_absolute() {
                        p
                    } else {
                        self.dir.join(p)
                    }
                };
                let md = export_transcript_markdown(
                    &self.tab,
                    &self.harness,
                    &self.model,
                    &self.entries,
                );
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
            "bug" | "git_issue" => {
                let description = raw
                    .split_once(char::is_whitespace)
                    .map(|(_, description)| description)
                    .unwrap_or("")
                    .trim();
                let kind = if cmd == "bug" {
                    IssueKind::Bug
                } else {
                    IssueKind::GitIssue
                };
                self.open_issue_report(kind, description);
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
                self.stash_current_draft();
                let prev = self.tab.clone();
                let previous_key = draft_key(&self.dir, &prev);
                self.tab = crate::sanitize_segment(&raw_name, "main");
                if let Some(draft) = self.drafts.remove(&previous_key) {
                    self.drafts.insert(draft_key(&self.dir, &self.tab), draft);
                }
                self.refresh_meta();
                self.role_toast = Some(format!("tab renamed: {prev} -> {}", self.tab));
            }
            "compact" => {
                let focus = rest.join(" ");
                let Some((compacted, turns, before_chars)) =
                    build_compacted_context(&self.entries, &self.harness, &focus)
                else {
                    self.push_system(
                        "compact",
                        "no conversation turns to compact yet",
                        SystemTone::Warning,
                    );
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
                    self.agents_pane.invalidate_render_caches();
                }
                self.rebuild_rendered_entries();
                // A reload is an explicit "ask again": drop the cached live
                // catalogs so an upgraded harness is not masked for an hour.
                morpheus_runtime::models::clear_live_model_cache();
                self.model_catalog.refresh();
                self.refresh_harness_commands();
                self.refresh_meta();
                self.role_toast = Some(if custom_count > 0 {
                    format!("reloaded profiles, theme, model catalog & {custom_count} custom harness(es)")
                } else {
                    "reloaded profiles, theme, and model catalog".into()
                });
            }
            "auth" => match rest.first().copied() {
                Some("login") => {
                    let target = rest
                        .get(1)
                        .copied()
                        .unwrap_or(self.harness.as_str())
                        .to_string();
                    let pi_prov = rest.get(2).copied().map(str::to_string);
                    self.trigger_auth_login(&target, pi_prov.as_deref(), false);
                }
                Some("logout") => {
                    let target = rest
                        .get(1)
                        .copied()
                        .unwrap_or(self.harness.as_str())
                        .to_string();
                    let pi_prov = rest.get(2).copied().map(str::to_string);
                    self.trigger_auth_logout(&target, pi_prov.as_deref(), false, false);
                }
                Some("switch") => {
                    let target = rest
                        .get(1)
                        .copied()
                        .unwrap_or(self.harness.as_str())
                        .to_string();
                    let pi_prov = rest.get(2).copied().map(str::to_string);
                    self.trigger_auth_logout(&target, pi_prov.as_deref(), true, true);
                }
                _ => self.open_auth_modal(),
            },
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
                let target = rest
                    .first()
                    .copied()
                    .unwrap_or(self.harness.as_str())
                    .to_string();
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
            "agents" => self.toggle_agents_pane(),
            "plan" => match rest.first().copied() {
                Some("runs") | Some("list") => self.list_plan_runs(),
                Some("resume") => {
                    self.resume_plan_run(rest.get(1).copied());
                }
                _ => self.open_plan_pane(),
            },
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
            "steer" => {
                let msg = rest.join(" ");
                let trimmed = msg.trim();
                if !trimmed.is_empty() {
                    self.steer_prompt(trimmed.to_string(), trimmed.to_string(), Vec::new());
                } else if let Some(next) = self.take_outbound() {
                    self.steer_prompt(next.display, next.text, next.images);
                } else {
                    self.role_toast = Some(
                        "nothing to steer · type a message, or /steer <msg> while a turn runs"
                            .into(),
                    );
                }
            }
            "force" | "send" => {
                let msg = rest.join(" ");
                let trimmed = msg.trim();
                if !trimmed.is_empty() {
                    if self.is_busy() {
                        self.cancel_active_turn(true, "steered");
                        self.role_toast =
                            Some("interrupted active turn · force-sent message".into());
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
                            self.agents_pane.invalidate_render_caches();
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
                    if let Some(exact) = matches.iter().find(|m| {
                        m.full_label().eq_ignore_ascii_case(&query)
                            || m.model_id.eq_ignore_ascii_case(&query)
                    }) {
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
                            base_url: exact.base_url.clone(),
                            api_key_env: exact.api_key_env.clone(),
                            is_default: exact.is_default,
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
                            base_url: m.base_url.clone(),
                            api_key_env: m.api_key_env.clone(),
                            is_default: m.is_default,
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
                match self
                    .open_engine()
                    .and_then(|e| Ok(e.profile(role)?.clone()))
                {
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
                            format!(
                                "unsupported transport '{transport}' (expected acp, cli, or wire)"
                            ),
                            SystemTone::Error,
                        );
                        return;
                    }
                    let program = rest[3].to_string();
                    let prefix_args: Vec<String> =
                        rest[4..].iter().map(|s| (*s).to_string()).collect();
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
                        models_from: Vec::new(),
                        models_pointer: None,
                        default_pointer: None,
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
                        Err(err) => {
                            self.push_system("harness add", err.to_string(), SystemTone::Error)
                        }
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
                    self.push_system(
                        "swap",
                        format!("unknown harness '{target}'"),
                        SystemTone::Error,
                    );
                    return;
                };
                let from = self.harness.clone();
                let next_model = default_model_for_harness(spec.name);

                let handoff_note = match self.open_engine() {
                    Ok(engine) => self.queue_switch_handoff(&engine, &from, spec.name),
                    Err(_) => String::new(),
                };
                self.ensure_handoff_before_respawn(&from, spec.name);

                let naked_note = if self.naked_mode && from != spec.name {
                    if let Some((dump, turns)) = self.build_full_context_dump(&from, spec.name) {
                        let receipt_note = if self.naked_archive {
                            self.open_engine()
                                .ok()
                                .and_then(|e| e.memory().put_receipt(dump.as_bytes()).ok())
                                .map(|h| {
                                    format!(" · archived sha256:{}", theme::short_hash(&h.sha256))
                                })
                                .unwrap_or_default()
                        } else {
                            String::new()
                        };
                        self.resumed_context = Some(dump);
                        format!(
                            "\nnaked   full context queued ({turns} turns verbatim{receipt_note})"
                        )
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
                    self.model_auto = true;
                    if let Some(prov) = m.provider {
                        self.provider = Some(prov);
                    }
                }
                self.reset_cli_session();
                self.reset_warm_acp();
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
                            format!(
                                "/thinking [{}] (or bare /thinking to cycle)",
                                LEVELS.join("|")
                            ),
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
                if self.provider.as_deref() != Some(*p) {
                    self.base_url = None;
                    self.api_key_env = None;
                }
                self.provider = Some((*p).to_string());
                self.prewarm_provider_origin();
                self.push_system("provider", format!("set to {p}"), SystemTone::Success);
            }
            "base-url" | "base_url" => {
                let Some(url) = rest.first() else {
                    self.push_system("usage", "/base-url <url>", SystemTone::Warning);
                    return;
                };
                self.base_url = Some((*url).to_string());
                self.prewarm_provider_origin();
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
                let n = rest
                    .first()
                    .and_then(|s| s.parse::<usize>().ok())
                    .unwrap_or(10);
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
                            Ok(cards) if !cards.is_empty() => {
                                let now = morpheus_runtime::now_unix_s();
                                cards
                                    .iter()
                                    .map(|c| {
                                        format!(
                                            "{}  ({})  {}  · used {}× · last {}d ago",
                                            c.slug,
                                            c.scope,
                                            c.summary,
                                            c.use_count,
                                            now.saturating_sub(c.last_used_unix_s) / 86_400
                                        )
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            }
                            _ => "no Mark-promoted cards yet · run `morpheus verify` to create one"
                                .into(),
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
            "learn" => {
                let request = crate::learn::LearnRequest::parse(&rest);
                if request.text.is_some() {
                    // A note is stored verbatim, so it is instant: no network,
                    // no agent, no key. Do it inline and say so.
                    let outcome = self
                        .open_engine()
                        .and_then(|engine| crate::learn::learn(&engine, &request));
                    match outcome {
                        Ok(outcome) => self.push_system(
                            "learned",
                            format!(
                                "{} · {}\nStored as an operator note; the next turn carries it.",
                                outcome.card.slug, outcome.card.summary
                            ),
                            SystemTone::Success,
                        ),
                        Err(error) => {
                            self.push_system("learn failed", error.to_string(), SystemTone::Error)
                        }
                    }
                    return;
                }
                let dir = self.dir.clone();
                let state_dir = self.state_dir.clone();
                let memory_profile = self.memory_profile.clone();
                let host = self.host.clone();
                let tab = self.tab.clone();
                self.spawn_task("learn", "distilling the newest Mark", move || {
                    let engine = match MorpheusEngine::open_with_profile(
                        &dir,
                        &state_dir,
                        &memory_profile,
                        &host,
                        &tab,
                    ) {
                        Ok(engine) => engine,
                        Err(error) => return (format!("learn failed: {error}"), SystemTone::Error),
                    };
                    match crate::learn::learn(&engine, &request) {
                        Ok(outcome) => {
                            let mut body = format!(
                                "{} → {}\n{}",
                                outcome.card.slug, outcome.card.summary, outcome.card.body
                            );
                            if let Some(note) = outcome.note {
                                body.push('\n');
                                body.push_str(&note);
                            }
                            (body, SystemTone::Success)
                        }
                        Err(error) => (format!("learn failed: {error}"), SystemTone::Error),
                    }
                });
            }
            "unlearn" => {
                let engine = match self.open_engine() {
                    Ok(engine) => engine,
                    Err(error) => {
                        self.push_system("unlearn failed", error.to_string(), SystemTone::Error);
                        return;
                    }
                };
                if rest.is_empty() {
                    // Show what can be forgotten; deleting by an ambiguous
                    // phrase is how memories disappear by accident. Skip
                    // unreadable files instead of claiming there are no cards.
                    let cards = engine
                        .memory()
                        .scan_cards()
                        .map(|(cards, _)| cards)
                        .unwrap_or_default();
                    let body = if cards.is_empty() {
                        "no cards to forget".to_string()
                    } else {
                        let mut body = cards
                            .iter()
                            .rev()
                            .take(10)
                            .map(|card| {
                                format!(
                                    "{}  [{}]  {}{}",
                                    card.slug,
                                    card.origin,
                                    commands::single_line(&card.summary),
                                    if card.pending_echo {
                                        "  · next turn"
                                    } else {
                                        ""
                                    }
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        body.push_str("\n\n/unlearn <slug>  ·  /unlearn last");
                        body
                    };
                    self.push_system("cards · forget", body, SystemTone::Accent);
                    return;
                }
                let target = if rest.len() == 1 && rest[0] == "last" {
                    crate::unlearn::UnlearnTarget::Last
                } else {
                    crate::unlearn::UnlearnTarget::Reference(rest.join(" "))
                };
                match crate::unlearn::unlearn(&engine, &target) {
                    Ok(crate::unlearn::UnlearnOutcome::Removed(card)) => self.push_system(
                        "forgotten",
                        format!(
                            "{} [{}] · {}{}",
                            card.slug,
                            card.origin,
                            card.summary,
                            if card.origin == "verified" {
                                "\nthe Mark stays in the ledger"
                            } else {
                                ""
                            }
                        ),
                        SystemTone::Success,
                    ),
                    Ok(crate::unlearn::UnlearnOutcome::NoMatch(message)) => {
                        self.push_system("unlearn", message, SystemTone::Warning)
                    }
                    Ok(crate::unlearn::UnlearnOutcome::Ambiguous(cards)) => self.push_system(
                        "unlearn · ambiguous",
                        format!(
                            "{}\nnothing deleted — name one slug exactly",
                            crate::unlearn::describe(&cards)
                        ),
                        SystemTone::Warning,
                    ),
                    Err(error) => {
                        self.push_system("unlearn failed", error.to_string(), SystemTone::Error)
                    }
                }
            }
            "marks" => {
                if let Ok(engine) = self.open_engine() {
                    let rows: Vec<String> = engine
                        .ledger()
                        .rows()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|r| {
                            matches!(r.kind, RowKind::MarkRecorded | RowKind::VerificationFailed)
                        })
                        .rev()
                        .take(10)
                        .map(|r| {
                            let detail = r
                                .mark
                                .as_ref()
                                .map(|m| {
                                    format!("{} · {} · {}", m.task_id, m.mark_state, m.verifier)
                                })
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
                    self.push_system(
                        "usage",
                        "/verify <crate_dir> <lockfile>",
                        SystemTone::Warning,
                    );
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
                    "  Ctrl+P models · Ctrl+G team · Ctrl+I xray · Alt+A agents · Ctrl+O tools · Ctrl+T view",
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
                let custom = self
                    .custom_commands
                    .iter()
                    .find(|command| command.name == other)
                    .cloned();
                if let Some(custom) = custom {
                    let args = raw
                        .trim_start()
                        .strip_prefix(other)
                        .unwrap_or("")
                        .trim_start();
                    let display = if args.is_empty() {
                        format!("/{other}")
                    } else {
                        format!("/{other} {args}")
                    };
                    match morpheus_runtime::custom_commands::expand(&custom, args, &self.dir) {
                        Ok(text) => {
                            if self.is_busy() {
                                self.queued_prompts.push_back(QueuedPrompt {
                                    display,
                                    text,
                                    images: Vec::new(),
                                });
                                self.role_toast = None;
                                self.toast_seen = None;
                            } else {
                                self.failover_used_for_turn = false;
                                self.dispatch_prompt_with_images(display, text, Vec::new());
                            }
                        }
                        Err(error) => {
                            self.push_system("command", error.to_string(), SystemTone::Error)
                        }
                    }
                } else if self.harness_commands.iter().any(|(name, _)| name == other) {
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
        diagnostics::record(
            DiagnosticEventKind::WorkerStart,
            Some("tui"),
            "shell passthrough started".to_string(),
        );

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
                    let _ = tx.send(WorkerMsg::Finished(Box::new(WorkerResult::Error(format!(
                        "$ {cmd_owned}: {err}"
                    )))));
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
                acp_session_id: None,
                text: body,
                tools: Vec::new(),
                footer,
                next_fuel: None,
            })));
        });
    }

    /// Build a non-empty fallback handoff block directly from active/replayed
    /// conversation entries when the engine or store cannot seal a packet.
    fn build_unsealed_resume_handoff(&self, from_label: &str, to_harness: &str) -> Option<String> {
        let messages = handoff_messages_from_entries(&self.entries);
        if messages.is_empty() {
            return None;
        }
        let mut lines = Vec::with_capacity(messages.len());
        for message in &messages {
            let role = message.role.to_uppercase();
            lines.push(format!("{role}:\n{}", message.text.trim()));
        }
        Some(format!(
            "[MORPHEUS HANDOFF · fallback · from {from_label} -> {to_harness} · {} messages]\n{}\n---\n",
            messages.len(),
            lines.join("\n\n"),
        ))
    }

    /// Preserve an already-armed handoff or queue a fresh sealed handoff from
    /// active/replayed entries before killing or respawning a warm substrate.
    fn ensure_handoff_before_respawn(&mut self, from_harness: &str, to_harness: &str) {
        if self.resumed_context.is_some() || self.acp_resume.is_some() {
            return;
        }
        let messages = handoff_messages_from_entries(&self.entries);
        if messages.is_empty() {
            return;
        }
        if let Ok(engine) = self.open_engine() {
            let _ = self.queue_switch_handoff(&engine, from_harness, to_harness);
        }
        if self.resumed_context.is_none() {
            if let Some(fallback) = self.build_unsealed_resume_handoff(from_harness, to_harness) {
                self.resumed_context = Some(fallback);
            }
        }
    }

    /// True when an existing warm ACP or Codex child exited unexpectedly or
    /// drifted in harness/model/permission/auth_epoch, or a native CLI session
    /// belongs to an older auth_epoch, meaning the next turn will respawn fresh.
    fn warm_session_needs_respawn(&self) -> bool {
        let current_epoch = self.current_auth_epoch(&self.harness);
        if is_acp_harness(&self.harness) {
            if let Ok(mut guard) = self.warm_acp.try_lock() {
                return guard.as_mut().is_some_and(|w| {
                    w.harness != self.harness
                        || w.model != self.model
                        || w.permission != self.permission
                        || w.auth_epoch != current_epoch
                        || !w.session.is_alive()
                });
            }
            return false;
        }
        if self.harness == "codex" {
            if let Ok(mut guard) = self.warm_codex.try_lock() {
                return guard.as_mut().is_some_and(|w| {
                    w.harness != self.harness
                        || w.model != self.model
                        || w.effort != self.thinking_level
                        || w.permission != self.permission
                        || w.auth_epoch != current_epoch
                        || !w.session.is_alive()
                });
            }
            return false;
        }
        if let Ok(guard) = self.cli_session.try_lock() {
            return guard.as_ref().is_some_and(|(h, _, epoch)| {
                canonical_auth_harness(h) == canonical_auth_harness(&self.harness)
                    && *epoch != current_epoch
            });
        }
        false
    }

    /// Seal a handoff for a harness switch, queue its wire block for the next
    /// prompt, and return a one-line display note. Empty when there is nothing
    /// to hand off yet.
    fn queue_switch_handoff(&mut self, engine: &MorpheusEngine, from: &str, to: &str) -> String {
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
                let folded = packet.earlier_messages.len();
                let note = format!(
                    "\npacket  sha256:{} · {} handles · mark {} · {} verbatim msgs{}",
                    theme::short_hash(&packet.packet_sha256),
                    packet.memory_and_artifact_handles.len(),
                    packet.latest_mark_state,
                    packet.recent_messages.len(),
                    if folded > 0 {
                        format!(" · {folded} older by handle")
                    } else {
                        String::new()
                    },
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
        // A model switch only costs the conversation when the harness binds
        // its substrate to the model (ACP spawns, codex app-server). CLI
        // harnesses resume their own session under a new `--model`.
        let context_restarts = harness_changed
            || (self.model != choice.model_id && harness_restarts_on_model_change(&from_harness));
        let handoff_note = if context_restarts {
            let note = match self.open_engine() {
                Ok(engine) => self.queue_switch_handoff(&engine, &from_harness, &choice.harness),
                Err(_) => String::new(),
            };
            self.ensure_handoff_before_respawn(&from_harness, &choice.harness);
            note
        } else {
            String::new()
        };

        let naked_note = if self.naked_mode && harness_changed {
            if let Some((dump, turns)) =
                self.build_full_context_dump(&from_harness, &choice.harness)
            {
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
        self.model_auto = false;
        if let Some(prov) = choice.provider.clone() {
            if self.provider.as_deref() != Some(prov.as_str()) {
                self.base_url = None;
                self.api_key_env = None;
            }
            self.provider = Some(prov);
        }
        // The route belongs to the model: replace both, never leak a previous
        // model's endpoint onto a cloud model that happens to share a provider.
        self.base_url = choice.base_url.clone();
        self.api_key_env = choice.api_key_env.clone();
        // Keep the native session across a same-harness model change; the CLI
        // resumes it with the new model. Only a harness change invalidates it.
        if harness_changed {
            self.reset_cli_session();
            self.reset_warm_acp();
        } else if context_restarts {
            self.reset_warm_acp();
        }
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
        } else if handoff_note.is_empty() {
            "model switched"
        } else {
            "model switched · handoff sealed"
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

    /// Adopt the harness's own resolved default when a live catalog proves an
    /// automatically selected model is not offered. The startup path uses a
    /// config/cache-only default so the first frame is never blocked; a native
    /// harness may still reject that id (Reasonix, for example, drops unknown
    /// config entries and then fails `session/new`). Reconciliation happens
    /// off the first frame and only for a model the operator did not choose.
    fn reconcile_model_catalog(&mut self) -> bool {
        let version = self.model_catalog.version();
        if !self.model_catalog.live_ready() || version == 0 {
            return false;
        }
        if self.model_catalog_reconciled == (version, self.harness.clone()) {
            return false;
        }
        if self.is_busy() {
            // Never swap a model under a running turn; retry after it finishes.
            return false;
        }
        self.model_catalog_reconciled = (version, self.harness.clone());
        if !self.model_auto {
            return false;
        }
        let choices = self.model_catalog.choices_for_harness(&self.harness);
        let Some(choice) = compatible_model_choice(&choices, &self.model).cloned() else {
            return false;
        };
        let previous = self.model.clone();
        self.model = choice.model_id.clone();
        self.model_tier = choice.tier;
        if let Some(provider) = choice.provider.clone() {
            self.provider = Some(provider);
        }
        self.base_url = choice.base_url.clone();
        self.api_key_env = choice.api_key_env.clone();
        // The harness rejected the auto-selected id; it is safe to restart the
        // warm substrate because no turn has used the model yet. Keep a native
        // session if the harness itself did not change.
        self.prewarm_acp();
        self.save_prefs();
        self.push_system(
            "model updated",
            format!(
                "{} does not offer {previous}; using {}/{} (harness default)\nfrom {}",
                self.harness, self.harness, self.model, choice.source
            ),
            SystemTone::Accent,
        );
        true
    }

    /// Persist the live partial answer of an in-flight turn before the process
    /// exits. `/quit` during a stream that already showed its answer must not
    /// drop the turn from the searchable transcript.
    fn checkpoint_inflight_turn(&self) {
        if !self.is_busy() {
            return;
        }
        let text = self.live_text.trim();
        if text.is_empty() && self.live_tools.is_empty() {
            return;
        }
        let tools = self
            .live_tools
            .iter()
            .map(|pill| ReplayToolCall {
                tool: pill.tool.clone(),
                summary: pill.summary.clone(),
                is_error: pill.is_error,
                duration_ms: pill.duration_ms,
            })
            .collect();
        let thought = (!self.live_thought.trim().is_empty()).then(|| self.live_thought.clone());
        self.record_visual_transcript(
            PreviewRole::Assistant,
            Some(self.harness.clone()),
            None,
            text.to_string(),
            tools,
            Some("interrupted · Morpheus exited while this turn was running".to_string()),
            thought,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn record_visual_transcript(
        &self,
        role: PreviewRole,
        label: Option<String>,
        acp_session_id: Option<String>,
        text: String,
        tools: Vec<ReplayToolCall>,
        footer: Option<String>,
        thought: Option<String>,
    ) {
        if text.trim().is_empty() && tools.is_empty() && thought.is_none() {
            return;
        }
        let state_dir = self.state_dir.clone();
        let host = self.host.clone();
        let tab = self.tab.clone();
        let write = move || {
            let _ = append_morpheus_transcript_message(
                &state_dir,
                &host,
                &tab,
                PreviewMessage {
                    role,
                    label,
                    acp_session_id,
                    text,
                    tools,
                    model: None,
                    footer,
                    thought,
                },
            );
        };
        // A detached writer that outlives `/quit` loses the last turn. Keep
        // the handles so exit (and opening `/resume`) can wait for the bytes
        // to reach disk; fall back to a synchronous write if the registry is
        // poisoned rather than dropping conversation history.
        match TRANSCRIPT_WRITES.lock() {
            Ok(mut writes) => {
                writes.retain(|write| !write.is_finished());
                writes.push(std::thread::spawn(write));
            }
            Err(_) => write(),
        }
    }

    fn current_tab_resume_session(&self) -> ResumableSession {
        let ledger_path = self
            .state_dir
            .join("logs")
            .join(format!("{}-{}.jsonl", self.host, self.tab));
        ResumableSession {
            is_child: false,
            id: self.tab.clone(),
            source: SessionSource::MorpheusTab,
            source_label: self.tab.clone(),
            title: self.tab.clone(),
            excerpt: String::new(),
            path: ledger_path,
            updated_unix_ms: 0,
            turns: 0,
            lineage: None,
        }
    }

    /// Both bare startup and `--tab` reopen the selected transcript.
    fn restore_tab_history(&mut self) {
        let session = self.current_tab_resume_session();
        let replay = self.push_resume_replay(&session, false);
        if replay.turns == 0 {
            return;
        }
        self.auto_scroll = true;
        if is_acp_harness(&self.harness) {
            self.start_acp_resume(session, replay);
            return;
        }
        match self
            .open_engine()
            .and_then(|engine| Ok(resume_foreign_session(&engine, &session, &self.harness)?))
        {
            Ok(packet) => {
                let block = packet.render_prompt_block(Some(&session.path.display().to_string()));
                self.last_prompt = Some(packet.verbatim_user_intent_and_rules);
                self.resumed_context = Some(block);
            }
            Err(err) => {
                if let Some(fallback) =
                    self.build_unsealed_resume_handoff(&session.full_label(), &self.harness)
                {
                    self.resumed_context = Some(fallback);
                }
                self.push_system(
                    "resume handoff warning",
                    format!("sealed handoff unavailable ({err}) · fallback handoff armed"),
                    SystemTone::Warning,
                );
            }
        }
    }

    /// Load and render the full `.jsonl` conversation natively into the viewport
    /// (user prompts, assistant markdown, collapsible tool pills, and metadata
    /// footers) without injecting any of it into the wire prompt.
    fn push_resume_replay(
        &mut self,
        session: &ResumableSession,
        mark_trailing_handoff_users: bool,
    ) -> ResumeReplay {
        let Ok(replay) = extract_conversation_replay(&session.path, session.source.clone()) else {
            return ResumeReplay::default();
        };
        let acp_session_id = session
            .acp_session_id(&self.harness, replay.messages.last())
            .map(str::to_owned);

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
                    self.record_history(&msg.text, &msg.text, false);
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
                        thought: msg.thought,
                    });
                }
            }
        }
        ResumeReplay {
            turns: replay.total_messages,
            tools: replay.total_tools,
            source_bytes: replay.source_bytes,
            acp_session_id,
        }
    }

    fn apply_resume_session(&mut self, session: ResumableSession) {
        if self.is_busy() {
            self.push_system(
                "busy",
                "Finish or cancel the current request before resuming.",
                SystemTone::Warning,
            );
            return;
        }
        // A resume starts a new scope: never carry a queued handoff, draft
        // prompt, or queued prompt from the tab we are leaving.
        self.reset_pending_session_context();
        if session.source == SessionSource::MorpheusTab {
            self.tab = session.id.clone();
            self.load_draft_for_current_tab();
            self.clear_entries();
            self.reset_cli_session();
            self.refresh_meta();
            let replay = self.push_resume_replay(&session, false);
            if is_acp_harness(&self.harness) {
                if replay.turns > 0 {
                    self.start_acp_resume(session, replay);
                    return;
                }
                self.reset_warm_acp();
            } else {
                // Drop any warm Codex/ACP session so the resumed tab never
                // leaks into a stale background thread.
                self.reset_warm_acp();
            }
            let ResumeReplay {
                turns,
                tools,
                source_bytes,
                ..
            } = replay;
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
                // A Morpheus tab has no native CLI thread to reuse: after a
                // `/resume` (or a restart) the next turn starts from a blank
                // model context. Build the same sealed handoff packet foreign
                // sessions get, from this tab's transcript, so the short
                // conversation is replayed verbatim on the wire.
                let seal_result = self.open_engine().and_then(|engine| {
                    Ok(resume_foreign_session(&engine, &session, &self.harness)?)
                });
                let mut mode_label = "morpheus tab".to_string();
                let mut packet_hash = None;
                let mut mark_state = Some(theme::mark_label(self.mark).to_string());
                let mut handle_count = 0usize;
                let mut wire_payload_chars = 0usize;
                let mut handoff_verbatim = None;
                let mut wire_summary = format!(
                    "local tab '{}' · {} ledger rows · fresh prompt unless /compact",
                    self.tab,
                    rows.len()
                );
                match seal_result {
                    Ok(packet) => {
                        let block =
                            packet.render_prompt_block(Some(&session.path.display().to_string()));
                        wire_payload_chars = block.chars().count();
                        packet_hash = Some(theme::short_hash(&packet.packet_sha256));
                        mark_state = Some(packet.latest_mark_state.clone());
                        handle_count = packet.memory_and_artifact_handles.len();
                        mode_label = "sealed handoff".into();
                        wire_summary = format!(
                            "sealed handoff sha256:{} · {} wire · {handle_count} handles · mark {}",
                            packet_hash.as_deref().unwrap_or("-"),
                            format_compact_chars(wire_payload_chars),
                            packet.latest_mark_state,
                        );
                        handoff_verbatim = Some(packet.verbatim_user_intent_and_rules.clone());
                        self.last_prompt = Some(packet.verbatim_user_intent_and_rules);
                        self.resumed_context = Some(block);
                    }
                    Err(err) => {
                        if let Some(fallback) = self.build_unsealed_resume_handoff(
                            &format!("morpheus/{}", self.tab),
                            &self.harness,
                        ) {
                            wire_payload_chars = fallback.chars().count();
                            mode_label = "handoff fallback".into();
                            wire_summary = format!(
                                "unsealed handoff fallback · {} wire · seal error: {}",
                                format_compact_chars(wire_payload_chars),
                                truncate_single_line(&err.to_string(), 100),
                            );
                            self.resumed_context = Some(fallback);
                        }
                        self.push_system(
                            "resume handoff warning",
                            format!("failed to seal handoff packet: {err}"),
                            SystemTone::Error,
                        );
                    }
                }
                self.resumed_meta = Some(ResumedSessionMeta {
                    session_label: format!("morpheus/{}", self.tab),
                    turns,
                    tools,
                    source_bytes,
                    mode_label: mode_label.clone(),
                    wire_payload_chars,
                    is_native: false,
                    delivered: false,
                });
                self.push_entry(EntryKind::ContextBoundary {
                    session_label: format!("morpheus/{}", self.tab),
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

        // Native resume stays on the same harness unless /naked explicitly
        // allows switching back to the source harness.
        if let Some(native_harness) = native_session_harness(&session.source) {
            if self.naked_mode || self.harness == native_harness {
                if self.harness != native_harness {
                    if let Ok(spec) = adapter_for(native_harness) {
                        self.harness = spec.name.to_string();
                        self.adapter_tier = spec.tier;
                        if let Some(m) = default_model_for_harness(spec.name) {
                            self.model = m.id;
                            self.model_tier = m.tier;
                            self.model_auto = true;
                        }
                        self.save_prefs();
                    }
                }
                self.clear_entries();
                if is_acp_harness(native_harness) {
                    self.reset_cli_session();
                    let replay = self.push_resume_replay(&session, false);
                    self.start_acp_resume(session, replay);
                    return;
                }
                self.reset_warm_acp();
                self.set_cli_session(native_harness, &session.id);
                // Native resume can be unsupported by the installed CLI build
                // or fail on a stale id, silently starting a blank thread. Arm
                // the sealed packet as well: the same turns travel verbatim if
                // the native path is not actually honoured, and the receiving
                // agent never loses the conversation.
                let seal_result = self.open_engine().and_then(|engine| {
                    Ok(resume_foreign_session(&engine, &session, &self.harness)?)
                });
                let ResumeReplay {
                    turns,
                    tools,
                    source_bytes,
                    ..
                } = self.push_resume_replay(&session, true);
                let mut packet_hash = None;
                let mut mark_state = None;
                let mut handle_count = 0usize;
                let mut wire_payload_chars = 0usize;
                let mut handoff_verbatim = None;
                match seal_result {
                    Ok(packet) => {
                        let block =
                            packet.render_prompt_block(Some(&session.path.display().to_string()));
                        wire_payload_chars = block.chars().count();
                        packet_hash = Some(theme::short_hash(&packet.packet_sha256));
                        mark_state = Some(packet.latest_mark_state.clone());
                        handle_count = packet.memory_and_artifact_handles.len();
                        handoff_verbatim = Some(packet.verbatim_user_intent_and_rules.clone());
                        self.last_prompt = Some(packet.verbatim_user_intent_and_rules);
                        self.resumed_context = Some(block);
                    }
                    Err(err) => {
                        if let Some(fallback) =
                            self.build_unsealed_resume_handoff(&session.full_label(), &self.harness)
                        {
                            wire_payload_chars = fallback.chars().count();
                            self.resumed_context = Some(fallback);
                        }
                        self.push_system(
                            "resume handoff warning",
                            format!("failed to seal handoff packet: {err}"),
                            SystemTone::Error,
                        );
                    }
                }
                let target_label = format!(
                    "{} ({}) · {}",
                    theme::harness_display(&self.harness),
                    execution_mode_label(&self.harness),
                    self.model
                );
                let wire_summary = format!(
                    "{} continues native thread {} directly (--resume){}",
                    theme::harness_display(&self.harness),
                    session.id,
                    if wire_payload_chars > 0 {
                        " · sealed handoff fallback armed"
                    } else {
                        ""
                    }
                );
                self.resumed_meta = Some(ResumedSessionMeta {
                    session_label: session.full_label(),
                    turns,
                    tools,
                    source_bytes,
                    mode_label: "native --resume".into(),
                    wire_payload_chars,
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
                    packet_hash,
                    mark_state,
                    handle_count,
                    wire_payload_chars,
                    handoff_verbatim,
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

        self.reset_warm_acp();
        let reason = matches!(session.source, SessionSource::Agy | SessionSource::Reasonix)
            .then_some("different target harness");
        self.resume_with_handoff(&session, None, reason);
    }

    /// Load on the worker, keeping the composer responsive. The normal busy
    /// queue holds a prompt typed before the server confirms its destination.
    fn start_acp_resume(&mut self, session: ResumableSession, mut replay: ResumeReplay) {
        let Some(id) = replay.acp_session_id.take() else {
            self.reset_warm_acp();
            self.resume_with_handoff(
                &session,
                Some(replay),
                Some("no native session id for this harness"),
            );
            return;
        };
        // Detach the slot before starting. A late prewarm or cancelled load
        // must never install a different conversation underneath a new turn.
        let generation = self.warm_acp_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let previous = self
            .warm_acp
            .try_lock()
            .ok()
            .and_then(|mut slot| slot.take());
        self.warm_acp = Arc::default();
        let harness = self.harness.clone();
        let model = self.model.clone();
        let permission = self.permission;
        let auth_epoch_path = self.auth_epoch_path.clone();
        let dir = self.dir.clone();
        self.acp_resume = Some(Box::new(PendingAcpResume {
            session,
            replay,
            generation,
            harness: harness.clone(),
            tab: self.tab.clone(),
        }));
        let (tx, rx) = mpsc::channel();
        self.worker_rx = Some(rx);
        self.busy_since = Some(Instant::now());
        self.live_status = Some(format!("{harness} · loading native ACP session…"));
        std::thread::spawn(move || {
            let result = WarmAcp::resume(
                previous,
                harness,
                model,
                permission,
                auth_epoch_path.as_deref(),
                &dir,
                &id,
            )
            .map(Box::new)
            .map_err(|err| err.to_string());
            let _ = tx.send(WorkerMsg::Finished(Box::new(WorkerResult::AcpResume(
                result,
            ))));
        });
    }

    fn finish_acp_resume(&mut self, result: Result<Box<(WarmAcp, AcpResume)>, String>) {
        let Some(pending) = self.acp_resume.take() else {
            return;
        };
        let PendingAcpResume {
            session,
            replay,
            generation,
            harness,
            tab,
        } = *pending;
        if self.tab != tab || self.harness != harness || self.resumed_context.is_some() {
            if let Ok(old) = result {
                std::thread::spawn(move || drop(old));
            }
            return;
        }
        let outcome = match result {
            Ok(pair) => {
                let (warm, outcome) = *pair;
                let current_epoch = self.current_auth_epoch(&harness);
                if warm.model == self.model
                    && warm.permission == self.permission
                    && warm.auth_epoch == current_epoch
                    && self.warm_acp_gen.load(Ordering::Acquire) == generation
                {
                    self.warm_acp = Arc::new(Mutex::new(Some(warm)));
                    outcome
                } else {
                    let msg = if warm.auth_epoch != current_epoch {
                        "auth changed"
                    } else {
                        "target settings changed"
                    };
                    std::thread::spawn(move || drop(warm));
                    AcpResume::Failed(msg.into())
                }
            }
            Err(err) => AcpResume::Failed(format!("session/load failed · {err}")),
        };
        let reason = match outcome {
            AcpResume::Unsupported => "server does not advertise loadSession".to_string(),
            AcpResume::Failed(err) => truncate_single_line(&err, 140),
            AcpResume::Loaded => {
                self.last_prompt = self.entries.iter().rev().find_map(|entry| match entry {
                    EntryKind::ReplayedUser { text, .. } => Some(text.clone()),
                    _ => None,
                });
                // Always arm a sealed handoff packet even when ACP
                // `session/load` succeeded: some ACP servers accept
                // `session/load` without hydrating model context, and a later
                // substrate respawn must still carry the conversation.
                match self.open_engine().and_then(|engine| {
                    Ok(resume_foreign_session(&engine, &session, &self.harness)?)
                }) {
                    Ok(packet) => {
                        self.show_resume_boundary(&session, replay, Some(packet), None, true);
                    }
                    Err(err) => {
                        if let Some(fallback) =
                            self.build_unsealed_resume_handoff(&session.full_label(), &self.harness)
                        {
                            self.resumed_context = Some(fallback);
                        }
                        self.push_system(
                            "resume handoff warning",
                            format!("failed to seal handoff packet: {err}"),
                            SystemTone::Error,
                        );
                        self.show_resume_boundary(&session, replay, None, None, true);
                    }
                }
                return;
            }
        };
        self.resume_with_handoff(&session, Some(replay), Some(&reason));
    }

    fn resume_with_handoff(
        &mut self,
        session: &ResumableSession,
        replay: Option<ResumeReplay>,
        reason: Option<&str>,
    ) {
        match self
            .open_engine()
            .and_then(|engine| Ok(resume_foreign_session(&engine, session, &self.harness)?))
        {
            Ok(packet) => {
                let replay = replay.unwrap_or_else(|| {
                    self.clear_entries();
                    self.push_resume_replay(session, true)
                });
                self.show_resume_boundary(session, replay, Some(packet), reason, false);
            }
            Err(err) => {
                let replay = replay.unwrap_or_else(|| {
                    self.clear_entries();
                    self.push_resume_replay(session, true)
                });
                if let Some(fallback) =
                    self.build_unsealed_resume_handoff(&session.full_label(), &self.harness)
                {
                    self.resumed_context = Some(fallback);
                }
                self.push_system("resume failed", err.to_string(), SystemTone::Error);
                if replay.turns > 0 {
                    self.show_resume_boundary(session, replay, None, reason, false);
                }
            }
        }
    }

    fn show_resume_boundary(
        &mut self,
        session: &ResumableSession,
        replay: ResumeReplay,
        packet: Option<morpheus_runtime::HandoffPacket>,
        reason: Option<&str>,
        is_native_acp: bool,
    ) {
        let ResumeReplay {
            turns,
            tools,
            source_bytes,
            ..
        } = replay;
        let is_native = is_native_acp || packet.is_none();
        let mut packet_hash = None;
        let mut mark_state = None;
        let mut handle_count = 0;
        let mut handoff_verbatim = None;
        let (mode_label, wire_summary, wire_payload_chars) = if let Some(packet) = packet {
            let block = packet.render_prompt_block(Some(&session.path.display().to_string()));
            let wire_payload_chars = block.chars().count();
            let short_hash = theme::short_hash(&packet.packet_sha256);
            handle_count = packet.memory_and_artifact_handles.len();
            let (mode, summary) = if is_native_acp {
                let mode = "native ACP reload".to_string();
                let summary = format!(
                    "native ACP reload succeeded · session/load · sealed handoff fallback armed · sha256:{short_hash} · {} wire · {handle_count} handles · mark {}",
                    format_compact_chars(wire_payload_chars),
                    packet.latest_mark_state,
                );
                (mode, summary)
            } else {
                let mode = reason.map_or_else(
                    || "sealed handoff".to_string(),
                    |why| format!("handoff fallback · {why}"),
                );
                let summary = format!(
                    "{mode} · sha256:{short_hash} · {} wire · {handle_count} handles · mark {}",
                    format_compact_chars(wire_payload_chars),
                    packet.latest_mark_state,
                );
                (mode, summary)
            };
            self.resumed_context = Some(block);
            self.last_prompt = Some(packet.verbatim_user_intent_and_rules.clone());
            packet_hash = Some(short_hash);
            mark_state = Some(packet.latest_mark_state);
            handoff_verbatim = Some(packet.verbatim_user_intent_and_rules);
            (mode, summary, wire_payload_chars)
        } else {
            let wire_payload_chars = self
                .resumed_context
                .as_ref()
                .map_or(0, |ctx| ctx.chars().count());
            (
                "native ACP reload".into(),
                if wire_payload_chars > 0 {
                    format!(
                        "native ACP reload succeeded · session/load · fallback handoff armed · {} wire",
                        format_compact_chars(wire_payload_chars),
                    )
                } else {
                    "native ACP reload succeeded · session/load".into()
                },
                wire_payload_chars,
            )
        };
        let target_label = format!(
            "{} ({}) · {}",
            theme::harness_display(&self.harness),
            execution_mode_label(&self.harness),
            self.model
        );
        let delivered = self.resumed_context.is_none();
        self.resumed_meta = Some(ResumedSessionMeta {
            session_label: session.full_label(),
            turns,
            tools,
            source_bytes,
            mode_label: mode_label.clone(),
            wire_payload_chars,
            is_native,
            delivered,
        });
        self.push_entry(EntryKind::ContextBoundary {
            session_label: session.full_label(),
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
            file_path: session.path.display().to_string(),
            is_native,
            delivered,
        });
        self.role_toast = Some(format!(
            "opened {} ({turns} turns · {tools} tools) · Ctrl+T agent context · Ctrl+O tools",
            session.full_label()
        ));
    }

    fn dispatch_prompt(&mut self, prompt: String) {
        self.dispatch_prompt_with_images(prompt.clone(), prompt, Vec::new());
    }

    /// Validate and run one plan on a background thread.
    ///
    /// Returns `false` only when validation failed (no thread started); the
    /// caller then leaves the turn un-busy so queued prompts may proceed.
    /// Repair a malformed/invalid plan automatically, or degrade without
    /// asking the operator to resend. Configuration errors are never repaired.
    /// Returns `true` when a repair turn started.
    fn request_plan_repair_or_degrade(&mut self, error: &str) -> bool {
        match plan_repair_decision(self.plan_repair_attempts, error) {
            PlanRepairDecision::Config { command } => {
                self.plan_mode = PlanMode::Off;
                self.push_system(
                    "orchestrator plan blocked",
                    format!(
                        "{}\n\nConfigure it first:\n{command}",
                        operator_reason(error)
                    ),
                    SystemTone::Error,
                );
                false
            }
            PlanRepairDecision::Repair { attempt } => {
                self.plan_repair_attempts = attempt;
                self.plan_mode = PlanMode::Repairing;
                self.push_system(
                    "plan repair",
                    format!("automatic repair attempt {attempt}/{MAX_PLAN_REPAIRS}: {error}"),
                    SystemTone::Warning,
                );
                let prompt = self
                    .decisions
                    .repair(&self.plan_original_prompt, error, attempt);
                self.dispatch_internal_prompt(prompt);
                true
            }
            PlanRepairDecision::Degraded => {
                // Ask for one prose answer instead of showing the malformed
                // plan JSON as if it were the answer.
                self.plan_mode = PlanMode::FinalAnswer;
                self.push_system(
                    "plan skipped",
                    "asking the model for one direct answer",
                    SystemTone::Warning,
                );
                let prompt = plan_direct_answer_prompt(&self.plan_original_prompt);
                self.dispatch_internal_prompt(prompt);
                true
            }
        }
    }

    /// The dispatch roster used to validate plans and resolve repair targets.
    fn plan_dispatch_config(&self) -> DispatchConfig {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        dispatch_config_for_team(
            &self.orchestrator_team,
            &self.cached_profiles,
            &self.tab,
            self.permission,
            &self.dir,
            home.as_deref(),
        )
    }

    /// Validate a plan and show it as a card waiting for the operator.
    ///
    /// Pre-authorized actions may run immediately. Invalid plans go through
    /// the same automatic repair ladder as before, so a malformed plan never
    /// reaches the operator as a dead end.
    fn propose_plan(&mut self, plan: TeamPlan) -> bool {
        let config = self.plan_dispatch_config();
        if let Err(reason) = validate_plan(&plan, |role| config.target(role).is_some()) {
            return self.request_plan_repair_or_degrade(&reason);
        }
        self.plan_mode = PlanMode::Off;
        if let Err(reason) = self.decisions.check(&plan) {
            self.push_system("delegation stopped", reason, SystemTone::Warning);
            return false;
        }
        if self.decisions.approved(&config, &self.dir) && self.queued_prompts.is_empty() {
            self.push_system(
                "automatic delegation",
                format!("{} · {}", plan.steps[0].role, plan.goal),
                SystemTone::Accent,
            );
            return self.start_plan_execution(plan);
        }
        self.decisions.revoke();
        self.push_entry(EntryKind::Plan {
            plan: plan.clone(),
            state: PlanCardState::Proposed,
        });
        let entry_index = self.entries.len().saturating_sub(1);
        self.pending_plan = Some(PendingPlan { plan, entry_index });
        self.plan_pane = Some(PlanPane::new());
        self.role_toast = Some("plan ready · review, [a]ccept, or [e]dit in $EDITOR".into());
        self.toast_seen = None;
        self.auto_scroll = true;
        true
    }

    fn set_plan_entry_state(&mut self, entry_index: usize, state: PlanCardState) {
        if let Some(EntryKind::Plan { state: current, .. }) = self.entries.get_mut(entry_index) {
            *current = state;
            if let Some(slot) = self.rendered_entries.get_mut(entry_index) {
                *slot = None;
            }
            if let Some(slot) = self.rendered_entry_heights.get_mut(entry_index) {
                *slot = (0, 0);
            }
        }
    }

    fn authorize_decisions(&mut self) {
        if self.pending_plan.is_some() && self.decisions.active {
            let config = self.plan_dispatch_config();
            self.decisions.approve(&config, &self.dir);
            self.accept_pending_plan();
        }
    }
    fn accept_pending_plan(&mut self) {
        let Some(pending) = self.pending_plan.take() else {
            return;
        };
        self.plan_pane = None;
        self.role_toast = None;
        let started = self.start_plan_execution(pending.plan);
        self.set_plan_entry_state(
            pending.entry_index,
            if started {
                PlanCardState::Accepted
            } else {
                PlanCardState::Refused
            },
        );
    }

    fn refuse_pending_plan(&mut self) {
        let Some(pending) = self.pending_plan.take() else {
            return;
        };
        self.plan_pane = None;
        self.decisions = Default::default();
        self.set_plan_entry_state(pending.entry_index, PlanCardState::Refused);
        self.plan_mode = PlanMode::Off;
        self.role_toast = None;
        self.toast_seen = None;
        self.push_system(
            "plan refused",
            "nothing was dispatched · ask for another plan or edit the request",
            SystemTone::Warning,
        );
        if let Some(next_prompt) = self.queued_prompts.pop_front() {
            self.failover_used_for_turn = false;
            self.dispatch_prompt_with_images(
                next_prompt.display,
                next_prompt.text,
                next_prompt.images,
            );
        }
    }

    /// Open the proposed plan's strict JSON in `$EDITOR`.
    ///
    /// The schema is enforced on return: an edit that does not parse and
    /// validate is rejected, and the previous plan stays pending.
    fn edit_pending_plan(&mut self) {
        let Some(pending) = self.pending_plan.as_ref() else {
            return;
        };
        let path = self.state_dir.join("plan-review.json");
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let body = match serde_json::to_string_pretty(&pending.plan) {
            Ok(body) => body,
            Err(error) => {
                self.push_system(
                    "plan edit",
                    format!("could not serialize the plan: {error}"),
                    SystemTone::Error,
                );
                return;
            }
        };
        if let Err(error) = std::fs::write(&path, format!("{body}\n")) {
            self.push_system(
                "plan edit",
                format!("could not write {}: {error}", path.display()),
                SystemTone::Error,
            );
            return;
        }
        self.pending_plan_edit = Some(path);
        self.role_toast = Some("editing plan · save and quit to review".into());
    }

    /// Apply edited plan JSON, keeping the pending card in sync.
    ///
    /// Validation failures leave the existing plan untouched so the operator
    /// can retry the edit instead of losing the proposal.
    fn apply_edited_plan(&mut self, raw: &str) -> std::result::Result<(), String> {
        let plan: TeamPlan =
            serde_json::from_str(raw).map_err(|error| format!("invalid plan JSON: {error}"))?;
        self.update_pending_plan(|current| {
            *current = plan;
            Ok(())
        })?;
        self.plan_pane = Some(PlanPane::new());
        self.role_toast = Some("plan updated · [a]ccept [e]dit [r]efuse".into());
        Ok(())
    }

    /// Validate and store a new version of the pending plan, refreshing the
    /// transcript card. The previous plan is untouched on any error.
    fn update_pending_plan<F>(&mut self, apply: F) -> std::result::Result<(), String>
    where
        F: FnOnce(&mut TeamPlan) -> std::result::Result<(), String>,
    {
        let mut plan = self
            .pending_plan
            .as_ref()
            .ok_or_else(|| "no plan is waiting for review".to_string())?
            .plan
            .clone();
        apply(&mut plan)?;
        let config = self.plan_dispatch_config();
        validate_plan(&plan, |role| config.target(role).is_some())?;
        let Some(pending) = self.pending_plan.as_mut() else {
            return Err("no plan is waiting for review".to_string());
        };
        pending.plan = plan.clone();
        let entry_index = pending.entry_index;
        if let Some(EntryKind::Plan {
            plan: current,
            state,
        }) = self.entries.get_mut(entry_index)
        {
            *current = plan;
            *state = PlanCardState::Proposed;
        }
        if let Some(slot) = self.rendered_entries.get_mut(entry_index) {
            *slot = None;
        }
        if let Some(slot) = self.rendered_entry_heights.get_mut(entry_index) {
            *slot = (0, 0);
        }
        self.transcript_bytes = self.entries.iter().map(entry_size).sum();
        Ok(())
    }

    fn open_plan_pane(&mut self) {
        if self.pending_plan.is_some() {
            self.plan_pane = Some(PlanPane::new());
        } else {
            self.role_toast = Some("no plan is waiting for review".into());
        }
    }

    fn plan_pane_move(&mut self, delta: isize) {
        let Some(pending) = self.pending_plan.as_ref() else {
            return;
        };
        let steps = pending.plan.steps.len();
        let Some(pane) = self.plan_pane.as_mut() else {
            return;
        };
        if steps == 0 {
            pane.selected = 0;
            return;
        }
        let selected = pane.selected as isize + delta;
        pane.selected = selected.clamp(0, steps as isize - 1) as usize;
    }

    fn plan_pane_cycle_focus(&mut self, forward: bool) {
        let step_count = self
            .pending_plan
            .as_ref()
            .map(|pending| pending.plan.steps.len())
            .unwrap_or(0);
        let Some(pane) = self.plan_pane.as_mut() else {
            return;
        };
        let mut focus = next_plan_focus(pane.focus, forward);
        // A step field with no selected step would edit nothing.
        if !focus.is_plan_level() && step_count == 0 {
            focus = if forward {
                PlanFocus::Goal
            } else {
                PlanFocus::StepRepairs
            };
        }
        pane.focus = focus;
        pane.editor = None;
    }

    fn plan_pane_begin_edit(&mut self) {
        let Some(pending) = self.pending_plan.as_ref() else {
            return;
        };
        let Some(pane) = self.plan_pane.as_mut() else {
            return;
        };
        let focus = pane.focus;
        if focus.is_toggle() {
            let index = pane.selected;
            match self.update_pending_plan(|plan| toggle_plan_field(plan, index, focus)) {
                Ok(()) => {
                    if let Some(pane) = self.plan_pane.as_mut() {
                        pane.set_status(format!("{} updated", focus.label()), true);
                    }
                }
                Err(error) => {
                    if let Some(pane) = self.plan_pane.as_mut() {
                        pane.set_status(error, false);
                    }
                }
            }
            return;
        }
        let value = plan_focus_value(&pending.plan, pane.selected, focus);
        pane.editor = Some((focus, InlineEditor::new(&value)));
    }

    fn plan_pane_commit_edit(&mut self) {
        let Some((focus, editor)) = self.plan_pane.as_mut().and_then(|pane| pane.editor.take())
        else {
            return;
        };
        let value = editor.text();
        let index = self
            .plan_pane
            .as_ref()
            .map(|pane| pane.selected)
            .unwrap_or(0);
        match self.update_pending_plan(|plan| apply_plan_field(plan, index, focus, &value)) {
            Ok(()) => {
                if let Some(pane) = self.plan_pane.as_mut() {
                    pane.set_status(format!("{} updated", focus.label()), true);
                }
            }
            Err(error) => {
                if let Some(pane) = self.plan_pane.as_mut() {
                    pane.set_status(error, false);
                    pane.editor = Some((focus, editor));
                }
            }
        }
    }

    fn plan_pane_add_step(&mut self) {
        let Some(x) = self.pending_plan.as_ref() else {
            return;
        };
        if x.plan.steps.len() >= MAX_PLAN_STEPS {
            if let Some(pane) = self.plan_pane.as_mut() {
                pane.set_status(
                    format!("a plan holds at most {MAX_PLAN_STEPS} steps"),
                    false,
                );
            }
            return;
        }
        let previous = x.plan.steps.last().map(|step| step.id.clone());
        let mut number = x.plan.steps.len() + 1;
        while x
            .plan
            .steps
            .iter()
            .any(|step| step.id == format!("step-{number}"))
        {
            number += 1;
        }
        let id = format!("step-{number}");
        let step = PlanStep {
            id,
            role: "implementer".into(),
            task: "TODO: describe this step".into(),
            timeout_ms: None,
            depends_on: previous.into_iter().collect(),
            read_only: false,
            repair: true,
            repairs: None,
        };
        match self.update_pending_plan(|plan| {
            plan.steps.push(step);
            Ok(())
        }) {
            Ok(()) => {
                let new_index = self
                    .pending_plan
                    .as_ref()
                    .map(|pending| pending.plan.steps.len().saturating_sub(1))
                    .unwrap_or(0);
                if let Some(pane) = self.plan_pane.as_mut() {
                    pane.selected = new_index;
                    pane.focus = PlanFocus::StepTask;
                    pane.editor = Some((PlanFocus::StepTask, InlineEditor::default()));
                    pane.set_status("new step added · type its task", true);
                }
            }
            Err(error) => {
                if let Some(pane) = self.plan_pane.as_mut() {
                    pane.set_status(error, false);
                }
            }
        }
    }

    fn plan_pane_delete_step(&mut self) {
        let Some(pending) = self.pending_plan.as_ref() else {
            return;
        };
        if pending.plan.steps.len() <= 1 {
            if let Some(pane) = self.plan_pane.as_mut() {
                pane.set_status("a plan needs at least one step", false);
            }
            return;
        }
        let Some(pane) = self.plan_pane.as_mut() else {
            return;
        };
        let index = pane.selected;
        let removed = pending.plan.steps.get(index).map(|step| step.id.clone());
        let Some(removed) = removed else {
            return;
        };
        match self.update_pending_plan(|plan| {
            plan.steps.remove(index);
            for step in &mut plan.steps {
                step.depends_on.retain(|dependency| dependency != &removed);
                if step.repairs.as_deref() == Some(removed.as_str()) {
                    step.repairs = None;
                }
            }
            Ok(())
        }) {
            Ok(()) => {
                let steps = self
                    .pending_plan
                    .as_ref()
                    .map(|pending| pending.plan.steps.len())
                    .unwrap_or(0);
                if let Some(pane) = self.plan_pane.as_mut() {
                    pane.selected = pane.selected.min(steps.saturating_sub(1));
                    pane.set_status(format!("removed step {removed}"), true);
                }
            }
            Err(error) => {
                if let Some(pane) = self.plan_pane.as_mut() {
                    pane.set_status(error, false);
                }
            }
        }
    }

    fn start_plan_execution(&mut self, mut plan: TeamPlan) -> bool {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let config = dispatch_config_for_team(
            &self.orchestrator_team,
            &self.cached_profiles,
            &self.tab,
            self.permission,
            &self.dir,
            home.as_deref(),
        );
        if let Err(reason) = validate_plan(&plan, |role| config.target(role).is_some()) {
            return self.request_plan_repair_or_degrade(&reason);
        }
        if let Err(reason) = self.decisions.check(&plan) {
            self.push_system("delegation stopped", reason, SystemTone::Warning);
            return false;
        }
        self.decisions.started(&mut plan);
        let journal = self.create_plan_journal(&plan, &config);
        self.start_plan_execution_with(plan, config, journal, None)
    }

    /// Best-effort durable journal. A read-only profile store or a full disk
    /// must not stop the plan; it only loses crash recovery for this run.
    fn create_plan_journal(
        &mut self,
        plan: &TeamPlan,
        config: &DispatchConfig,
    ) -> Option<PlanJournal> {
        let prompt = if self.plan_original_prompt.trim().is_empty() {
            self.last_prompt.clone().unwrap_or_default()
        } else {
            self.plan_original_prompt.clone()
        };
        match PlanJournal::create(
            &self.state_dir,
            PlanRun::new(&self.dir, &self.tab, plan, &prompt, config)
                .with_session_root(&self.state_dir, &self.host),
        ) {
            Ok(journal) => Some(journal),
            Err(error) => {
                self.push_system(
                    "plan run",
                    format!("durable journal unavailable; this run cannot be resumed: {error}"),
                    SystemTone::Warning,
                );
                None
            }
        }
    }

    fn start_plan_execution_with(
        &mut self,
        plan: TeamPlan,
        mut config: DispatchConfig,
        journal: Option<PlanJournal>,
        resumed: Option<PlanRun>,
    ) -> bool {
        let steps = plan.steps.len();
        let (tx, rx) = mpsc::channel();
        let event_tx = tx.clone();
        config.monitor = Some(Arc::new(move |event| {
            let _ = event_tx.send(WorkerMsg::DispatchEvent(event));
        }));
        config.steers = Some(Arc::clone(&self.agent_steers));
        self.plan_run_id = journal
            .as_ref()
            .map(PlanJournal::run_id)
            .or_else(|| resumed.as_ref().map(|run| run.id.clone()));
        if let Some(run) = resumed.as_ref() {
            self.agents_pane.load_run(run);
        } else if self.decisions.active {
            let step = &plan.steps[0];
            let pane = &mut self.agents_pane;
            pane.steering = None;
            pane.selected = pane.agents.len();
            pane.agents.push(AgentView::new(
                step.id.clone(),
                step.role.clone(),
                step.task.clone(),
            ));
        } else {
            self.agents_pane.load_plan(&plan);
        }
        if let Some(journal) = journal.as_ref() {
            let _ = journal.update(|run| run.status = PlanRunStatus::Running);
        }
        self.worker_rx = Some(rx);
        self.busy_since = Some(Instant::now());
        // Stay AwaitingPlan while executing: the next assistant reply we accept
        // is the synthesis turn, which flips to Synthesizing on PlanDone.
        self.plan_mode = PlanMode::AwaitingPlan;
        self.live_status = Some(format!("plan 0/{steps} · Alt+A monitor"));
        diagnostics::record(
            DiagnosticEventKind::WorkerStart,
            Some("tui"),
            format!(
                "plan started · {steps} steps · harness={} model={}",
                self.harness, self.model
            ),
        );
        // A plan runs as a real worker: Ctrl+C / force-send must reach it.
        self.next_turn_id = self.next_turn_id.wrapping_add(1);
        let turn = TurnToken::new(self.next_turn_id);
        let cancel = Arc::new(AtomicBool::new(false));
        if let Ok(mut g) = self.active_cancel.lock() {
            *g = Some(ActiveCancel::Plan {
                flag: Arc::clone(&cancel),
                token: turn.clone(),
            });
        }
        let active_cancel = Arc::clone(&self.active_cancel);
        let workspace = self.dir.clone();
        // No forced break: plan steps run until they finish unless the plan
        // carries an explicit per-step safety cap.
        let timeout_ms = DEFAULT_PLAN_STEP_TIMEOUT_MS;
        let interrupt_journal = journal.clone();
        self.plan_cancel_requested = false;
        self.plan_thread = Some(std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let total_steps = plan.steps.len();
                let progress_tx = tx.clone();
                let progress = move |dispatched: usize, total: usize| {
                    let _ = progress_tx.send(WorkerMsg::Status(format!(
                        "plan {}/{} · Alt+A monitor",
                        dispatched.min(total),
                        total
                    )));
                };
                let mut runner = SubprocessPlanRunner {
                    workspace,
                    config,
                    progress: Some(Arc::new(Mutex::new(Box::new(progress)))),
                    cancel: Arc::clone(&cancel),
                    dispatched: Arc::new(AtomicUsize::new(0)),
                    total_steps,
                    state_dir: None,
                    journal,
                };
                let outcome = execute_plan(&plan, &mut runner, timeout_ms);
                let cancelled = cancel.load(Ordering::SeqCst)
                    || outcome.stopped.as_deref() == Some("cancelled");
                let _ = runner.finish_run(&outcome, cancelled);
                let block = render_results_block(&plan, &outcome);
                PlanCompletion {
                    plan,
                    outcome,
                    result_block: block,
                }
            }));
            // Retire only this plan's registration; a newer turn may have
            // replaced it already.
            if let Ok(mut g) = active_cancel.lock() {
                if g.as_ref().is_some_and(|c| c.turn_id() == turn.id) {
                    *g = None;
                }
            }
            turn.finish();
            match result {
                Ok(completion) => {
                    let _ = tx.send(WorkerMsg::PlanDone(Box::new(completion)));
                }
                Err(payload) => {
                    if let Some(journal) = interrupt_journal {
                        let _ = journal.update(|run| run.mark_interrupted());
                    }
                    let reason = payload
                        .downcast_ref::<&str>()
                        .map(|reason| (*reason).to_string())
                        .or_else(|| payload.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "unknown panic".to_string());
                    let _ = tx.send(WorkerMsg::PlanBlocked(format!(
                        "plan execution panicked: {reason}"
                    )));
                }
            }
        }));
        true
    }

    /// Resume an interrupted durable run. With no id, the newest resumable run
    /// for this workspace is chosen. Completed steps are skipped from the
    /// journal; the TUI reattaches its agent tabs to the same run.
    fn resume_plan_run(&mut self, id: Option<&str>) -> bool {
        if self.is_busy() {
            self.role_toast =
                Some("a turn is already running · cancel it before resuming a plan".into());
            return false;
        }
        let id = match id {
            Some(id) if !id.trim().is_empty() => id.trim().to_string(),
            _ => match PlanJournal::latest_resumable(&self.state_dir, &self.dir) {
                Some(run) => run.id,
                None => {
                    self.role_toast = Some("no resumable plan run for this workspace".into());
                    return false;
                }
            },
        };
        let journal = match PlanJournal::load(&self.state_dir, &id) {
            Ok(journal) => journal,
            Err(error) => {
                self.push_system(
                    "plan resume",
                    format!("could not load run {id}: {error}"),
                    SystemTone::Error,
                );
                return false;
            }
        };
        let run = journal.snapshot();
        if run.status == PlanRunStatus::Completed {
            self.role_toast = Some(format!("plan run {id} is already complete"));
            return false;
        }
        let workspace = morpheus_runtime::plan_run::normalize_workspace(&self.dir);
        if run.workspace != workspace {
            self.push_system(
                "plan resume",
                format!(
                    "run {id} belongs to {} · open that workspace to resume it",
                    run.workspace
                ),
                SystemTone::Warning,
            );
            return false;
        }
        let config = run.roster.to_dispatch();
        if let Err(reason) = validate_plan(&run.plan, |role| config.target(role).is_some()) {
            self.push_system(
                "plan resume",
                format!("run {id} no longer validates: {reason}"),
                SystemTone::Error,
            );
            return false;
        }
        self.role_toast = Some(format!(
            "resuming plan run {id} · {} step(s) already complete · {} attempts recorded",
            run.completed_steps.len(),
            run.steps
                .iter()
                .map(|step| step.attempts.len())
                .sum::<usize>()
        ));
        self.decisions = Default::default();
        self.start_plan_execution_with(run.plan.clone(), config, Some(journal), Some(run))
    }

    fn list_plan_runs(&mut self) {
        let runs = match PlanJournal::list(&self.state_dir) {
            Ok(runs) => runs,
            Err(error) => {
                self.push_system(
                    "plan runs",
                    format!("could not list runs: {error}"),
                    SystemTone::Error,
                );
                return;
            }
        };
        if runs.is_empty() {
            self.push_system(
                "plan runs",
                "no durable plan runs yet · accepted plans create one automatically",
                SystemTone::Accent,
            );
            return;
        }
        let mut body = String::new();
        for run in runs.iter().take(20) {
            body.push_str(&format!(
                "{} · {} · {}/{} steps · {} attempt(s) · {}{}
",
                run.id,
                run.status.label(),
                run.completed,
                run.steps,
                run.attempts,
                run.goal.lines().next().unwrap_or(""),
                if run.workspace == morpheus_runtime::plan_run::normalize_workspace(&self.dir) {
                    ""
                } else {
                    " (other workspace)"
                }
            ));
        }
        body.push_str("\n/plan resume [id] continues the newest resumable run for this workspace.");
        self.push_system("plan runs", body, SystemTone::Accent);
    }

    fn dispatch_prompt_with_images(
        &mut self,
        display: String,
        prompt: String,
        images: Vec<AttachedImage>,
    ) {
        self.dispatch_prompt_with_images_inner(display, prompt, images, false);
    }

    /// Dispatch an automatic internal turn (repair/final answer). It must not
    /// look like a user prompt: no User entry, no visual transcript row, and it
    /// leaves `last_prompt` alone. The assistant reply still streams normally.
    fn dispatch_internal_prompt(&mut self, prompt: String) {
        self.dispatch_prompt_with_images_inner(String::new(), prompt, Vec::new(), true);
    }

    fn dispatch_prompt_with_images_inner(
        &mut self,
        display: String,
        prompt: String,
        images: Vec<AttachedImage>,
        internal: bool,
    ) {
        // Quota failover must retry exactly this turn; internal turns keep
        // their instructions instead of falling back to the user's prompt.
        self.plan_inflight = Some(PlanInflight {
            prompt: prompt.clone(),
            internal,
        });
        if !internal {
            // If the warm ACP or Codex child died unexpectedly (or the shared
            // auth epoch changed in another pane) before this turn (so the
            // worker will spawn a fresh session), queue a fresh sealed handoff
            // from the existing conversation entries BEFORE appending the new
            // user prompt.
            if self.resumed_context.is_none() && self.warm_session_needs_respawn() {
                let harness = self.harness.clone();
                self.ensure_handoff_before_respawn(&harness, &harness);
            }
            // Unconditionally clear any stale CLI session whose recorded auth
            // epoch differs from the current shared epoch (even if
            // `resumed_context` was already armed, e.g. by
            // `apply_resume_session`), after handoff generation above.
            let current_epoch = self.current_auth_epoch(&self.harness);
            if let Ok(mut guard) = self.cli_session.lock() {
                if guard.as_ref().is_some_and(|(h, _, epoch)| {
                    canonical_auth_harness(h) == canonical_auth_harness(&self.harness)
                        && *epoch != current_epoch
                }) {
                    *guard = None;
                }
            }
            self.last_prompt = Some(prompt.clone());
            self.last_prompt_images = images.clone();
            // Sending consumes the draft for this tab; persist that immediately
            // so a crash cannot resurrect a prompt the user already submitted.
            if self.input.trim().is_empty() && self.attached_images.is_empty() {
                self.drafts.remove(&draft_key(&self.dir, &self.tab));
                self.save_prefs();
            }
            let transcript_text = if prompt.trim().is_empty() {
                display.clone()
            } else {
                prompt.clone()
            };
            let expanded = (!prompt.trim().is_empty() && prompt != display).then(|| prompt.clone());
            self.record_visual_transcript(
                PreviewRole::User,
                None,
                None,
                transcript_text,
                Vec::new(),
                None,
                None,
            );
            self.push_entry(EntryKind::User {
                text: display,
                expanded,
            });
        }
        let mut effective_prompt = String::new();
        if internal {
            // Internal turns carry their own instructions and must not consume
            // a queued skill or handoff meant for the next operator prompt.
            effective_prompt.push_str(&prompt);
        } else {
            let skill = self.pending_skill.take();
            self.skill_for_turn = skill.clone();
            let handoff = self.resumed_context.take();
            if let Some(ctx) = handoff.as_ref() {
                self.pending_handoff = Some(ctx.clone());
            }
            if let Some((_, block)) = skill.as_ref() {
                effective_prompt.push_str(block);
            }
            if let Some(ctx) = handoff.as_ref() {
                effective_prompt.push_str(ctx);
            }
            if effective_prompt.is_empty() {
                if self
                    .resumed_meta
                    .as_ref()
                    .is_some_and(|m| m.is_native && !m.delivered)
                {
                    self.mark_resumed_handoff_delivered();
                }
                effective_prompt.push_str(&prompt);
            } else {
                effective_prompt.push_str(&prompt);
            }
        }
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let mut dispatch_config = if self.role == "orchestrator" {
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
        if !internal {
            // An external orchestrator has no `dispatch` tool, so every fresh
            // turn asks for a plan instead. The built-in harness and every
            // other role stay out of the plan protocol entirely.
            if self.role == "orchestrator" && !is_builtin_harness(&self.harness) {
                if self.plan_mode == PlanMode::Off {
                    // A brand-new operator request starts the repair budget
                    // over. Repair, final-answer, and synthesis turns keep it.
                    self.decisions = Default::default();
                    self.plan_original_prompt = effective_prompt.clone();
                    self.plan_repair_attempts = 0;
                    self.plan_mode = PlanMode::AwaitingPlan;
                }
            } else {
                self.plan_mode = PlanMode::Off;
            }
            if let Some(preamble) =
                orchestrator_preamble(&self.role, &self.harness, self.plan_mode, &dispatch_config)
            {
                effective_prompt = format!("{preamble}\n{effective_prompt}");
            }
        }

        let (tx, rx) = mpsc::channel();
        let event_tx = tx.clone();
        dispatch_config.monitor = Some(Arc::new(move |event| {
            let _ = event_tx.send(WorkerMsg::DispatchEvent(event));
        }));
        dispatch_config.steers = Some(Arc::clone(&self.agent_steers));
        // A fresh operator turn starts a new delegation record; repair,
        // synthesis, and internal turns keep the tabs the plan produced.
        if !internal && self.plan_mode != PlanMode::Synthesizing {
            self.agents_pane.clear();
            self.agent_steers
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clear();
        }
        self.next_turn_id = self.next_turn_id.wrapping_add(1);
        let turn = TurnToken::new(self.next_turn_id);
        self.worker_rx = Some(rx);
        self.busy_since = Some(Instant::now());
        self.live_tools.clear();
        self.reset_live_stream();
        self.turn_thought.clear();
        self.live_status = Some(format!(
            "dispatching to {}",
            theme::harness_display(&self.harness)
        ));
        diagnostics::record(
            DiagnosticEventKind::WorkerStart,
            Some("tui"),
            format!(
                "turn {}{} role={} harness={} model={} provider={}",
                self.next_turn_id,
                if internal { " internal" } else { "" },
                self.role,
                self.harness,
                self.model,
                self.provider.as_deref().unwrap_or("-")
            ),
        );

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
        let api_key_env = self.api_key_env.clone();
        let freehand_override = self.freehand_override;
        let thinking_level = self.thinking_level.clone();
        let permission = self.permission;
        let dry_run = self.dry_run;
        let fuel = self.fuel;
        let warm_acp = Arc::clone(&self.warm_acp);
        let warm_codex = Arc::clone(&self.warm_codex);
        let active_cancel = Arc::clone(&self.active_cancel);
        let steer_mailbox = Arc::clone(&self.steer_mailbox);
        let cli_session = Arc::clone(&self.cli_session);
        let auth_epoch_path = self.auth_epoch_path.clone();

        let checkpoint_label = prompt.clone();
        std::thread::spawn(move || {
            if !dry_run && permission != PermissionPosture::Reject {
                let _ = tx.send(WorkerMsg::Status("checkpointing…".into()));
                let _ = morpheus_runtime::create_checkpoint(&dir, &tab, &checkpoint_label);
            }
            let _ = tx.send(WorkerMsg::Status(format!(
                "dispatching to {}",
                theme::harness_display(&harness)
            )));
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
                api_key_env.as_deref(),
                freehand_override,
                thinking_level,
                permission,
                dry_run,
                fuel,
                dispatch_config,
                &effective_prompt,
                &images,
                warm_acp,
                warm_codex,
                Arc::clone(&active_cancel),
                steer_mailbox,
                cli_session,
                auth_epoch_path,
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
            // Stable "after" state for the turn, so diffs and future rewinds do
            // not depend on whatever the next turn happens to leave behind.
            if !dry_run && permission != PermissionPosture::Reject {
                let label = format!("after {}", checkpoint_label_for_prompt(&checkpoint_label));
                let _ = morpheus_runtime::create_checkpoint(&dir, &tab, &label);
            }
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
    api_key_env_override: Option<&str>,
    freehand_override: Option<FreehandMode>,
    thinking_level: Option<String>,
    permission: PermissionPosture,
    dry_run: bool,
    current_fuel: u64,
    dispatch: DispatchConfig,
    prompt: &str,
    images: &[AttachedImage],
    warm_acp: Arc<Mutex<Option<WarmAcp>>>,
    warm_codex: Arc<Mutex<Option<WarmCodex>>>,
    active_cancel: Arc<Mutex<Option<ActiveCancel>>>,
    steer_mailbox: SteerMailbox,
    cli_session: Arc<Mutex<Option<(String, String, u64)>>>,
    auth_epoch_path: Option<PathBuf>,
    turn: TurnToken,
    tx: Sender<WorkerMsg>,
) -> WorkerResult {
    let engine = match MorpheusEngine::open_with_profile(dir, state_dir, memory_profile, host, tab)
    {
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

        let mut cfg = match ProviderConfig::resolve(&ctx.provider, base_url_override) {
            Ok(c) => c,
            Err(e) => return WorkerResult::Error(e.to_string()),
        };
        if let Some(env) = api_key_env_override.filter(|env| !env.trim().is_empty()) {
            cfg.api_key_env = env.trim().to_string();
        }
        let provider = match provider_for(&cfg) {
            Ok(p) => p,
            Err(e) => return WorkerResult::Error(e.to_string()),
        };
        let cancel_flag = Arc::new(AtomicBool::new(false));
        if let Ok(mut cg) = active_cancel.lock() {
            *cg = Some(ActiveCancel::Builtin {
                flag: Arc::clone(&cancel_flag),
                token: turn.clone(),
            });
        }
        let req = BuiltinLoopRequest::new(&profile, ctx.clone(), grant, prompt)
            .with_images(image_parts)
            .with_dispatch(Some(dispatch))
            .with_cancel(cancel_flag)
            .with_steer(steer_mailbox);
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
                    acp_session_id: None,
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
    //
    // The exception is the orchestrator/planner, which `context_for_role`
    // marks read-only: it is narrowed to the harness's own read-only
    // filesystem tools, so plan-mode context gathering works without handing
    // the planner write or shell authority. A harness with no documented tool
    // allowlist gets no names and keeps its native surface (opencode/codex are
    // instead given their own read-only mode by the adapter).
    let allowed_tools: Vec<String> =
        if ctx.read_only_planner && spec.cli.is_some_and(|cli| cli.allowed_tools_flag.is_some()) {
            read_only_native_tools(spec.name)
                .iter()
                .map(|tool| (*tool).to_string())
                .collect()
        } else {
            Vec::new()
        };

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

    // Codex `app-server`: a real JSON-RPC approval bridge. `codex exec --json`
    // has no approval channel, so interactive turns use app-server instead and
    // surface command/file approvals as the same cards ACP uses.
    if spec.name == "codex" {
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
        let codex_program = spec.cli.map(|cli| cli.program).unwrap_or("codex");
        let mut guard = match warm_codex.lock() {
            Ok(guard) => guard,
            Err(error) => return WorkerResult::Error(format!("warm codex lock poisoned: {error}")),
        };
        let current_auth_epoch = read_harness_auth_epoch(auth_epoch_path.as_deref(), spec.name);
        let needs_spawn = match guard.as_mut() {
            Some(warm) => {
                warm.harness != spec.name
                    || warm.model != ctx.model
                    || warm.effort != ctx.thinking_effort
                    || warm.permission != ctx.permission
                    || warm.auth_epoch != current_auth_epoch
                    || !warm.session.is_alive()
            }
            None => true,
        };
        let warm_label = if needs_spawn { "cold->warm" } else { "warm" };
        if needs_spawn {
            let spawn_epoch = read_harness_auth_epoch(auth_epoch_path.as_deref(), spec.name);
            let _ = tx.send(WorkerMsg::Status(format!(
                "warming {} app-server…",
                spec.name
            )));
            match CodexSession::spawn_with(codex_program, &["app-server"], dir) {
                Ok(session) => {
                    *guard = Some(WarmCodex {
                        harness: spec.name.to_string(),
                        model: ctx.model.clone(),
                        effort: ctx.thinking_effort.clone(),
                        permission: ctx.permission,
                        auth_epoch: spawn_epoch,
                        session,
                    });
                }
                Err(error) => return WorkerResult::Error(error.to_string()),
            }
        }
        let Some(warm) = guard.as_mut() else {
            return WorkerResult::Error("warm codex session unavailable".into());
        };
        if let Ok(mut cg) = active_cancel.lock() {
            *cg = Some(ActiveCancel::Codex {
                handle: warm.session.cancel_handle(),
                token: turn.clone(),
            });
        }
        let stream_tx = tx.clone();
        let permission_tx = tx.clone();
        let codex_permission = ctx.permission;
        let codex_model = ctx.model.clone();
        let codex_effort = ctx.thinking_effort.clone();
        let codex_prompt = append_image_file_refs(prompt, images);
        let _ = tx.send(WorkerMsg::Status("codex thinking…".into()));
        let mut turn_usage: Option<ContextUsage> = None;
        match warm.session.prompt_streaming_answering(
            dir,
            &codex_model,
            codex_effort.as_deref(),
            codex_permission,
            &codex_prompt,
            |event| match event {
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
                AcpEvent::Commands(commands) => {
                    let _ = stream_tx.send(WorkerMsg::HarnessCommands {
                        harness: "codex".to_string(),
                        commands,
                    });
                }
                AcpEvent::Usage(usage) => {
                    turn_usage = Some(usage);
                    let _ = stream_tx.send(WorkerMsg::Usage(usage));
                }
            },
            move |request| {
                if permission_needs_operator(codex_permission, &request) {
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
                match codex_permission {
                    PermissionPosture::Allow => request.first_allow_answer(),
                    _ => AcpPermissionAnswer::Cancelled,
                }
            },
        ) {
            Ok(text) => {
                let _ = engine.record_response_observed(&ctx.request_id, spec.name, 1);
                let seq = last_seq(&engine);
                let mut footer = format!(
                    "ok · codex app-server ({warm_label}) · {:.1}s · fuel {} · seq {}",
                    started.elapsed().as_secs_f64(),
                    metrics.next_fuel,
                    seq,
                );
                if let Some(usage) = turn_usage {
                    footer.push_str(&format!(" · {}", format_context_usage(&usage)));
                }
                turn.finish();
                return WorkerResult::Assistant {
                    harness: spec.name.to_string(),
                    acp_session_id: None,
                    text: if text.trim().is_empty() {
                        "(no output)".to_string()
                    } else {
                        text
                    },
                    tools: Vec::new(),
                    footer,
                    next_fuel: Some(metrics.next_fuel),
                };
            }
            Err(e) => {
                turn.finish();
                // A cancelled turn leaves a healthy warm session intact;
                // transport failures drop it so the next turn respawns.
                let keep_warm = turn.was_cancelled() && warm.session.is_alive();
                if !keep_warm {
                    *guard = None;
                }
                return WorkerResult::Error(e.to_string());
            }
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
        let mut guard = {
            let mut announced_wait = false;
            let wait_start = Instant::now();
            loop {
                if turn.was_cancelled() {
                    return WorkerResult::Error("cancelled before acquiring ACP session".into());
                }
                match warm_acp.try_lock() {
                    Ok(g) => break g,
                    Err(std::sync::TryLockError::Poisoned(e)) => {
                        return WorkerResult::Error(format!("warm acp lock poisoned: {e}"));
                    }
                    Err(std::sync::TryLockError::WouldBlock) => {
                        if !announced_wait {
                            announced_wait = true;
                            let _ = tx.send(WorkerMsg::Status(format!(
                                "waiting for {} session…",
                                spec.name
                            )));
                        }
                        if wait_start.elapsed() >= Duration::from_secs(3) {
                            return WorkerResult::Error(format!(
                                "{} ACP session stayed locked for >3s (previous turn still exiting); retry now",
                                spec.name
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
            }
        };
        let current_auth_epoch = read_harness_auth_epoch(auth_epoch_path.as_deref(), spec.name);
        let needs_spawn = match guard.as_mut() {
            Some(w) => {
                w.harness != spec.name
                    || w.model != ctx.model
                    || w.permission != ctx.permission
                    || w.auth_epoch != current_auth_epoch
                    || !w.session.is_alive()
            }
            None => true,
        };
        let warm_label = if needs_spawn { "cold->warm" } else { "warm" };
        if needs_spawn {
            let spawn_epoch = read_harness_auth_epoch(auth_epoch_path.as_deref(), spec.name);
            let _ = tx.send(WorkerMsg::Status(format!("warming {} acp…", spec.name)));
            let (program, args) = acp_launch(spec.name, ctx.permission, &ctx.model);
            match AcpSession::spawn(program, &args, dir) {
                Ok(session) => {
                    *guard = Some(WarmAcp {
                        harness: spec.name.to_string(),
                        model: ctx.model.clone(),
                        needs_model: true,
                        effort: None,
                        permission: ctx.permission,
                        auth_epoch: spawn_epoch,
                        session,
                    });
                }
                Err(e) => return WorkerResult::Error(e.to_string()),
            }
        }

        let Some(warm) = guard.as_mut() else {
            return WorkerResult::Error("warm acp session unavailable".into());
        };
        // Register cancel handle BEFORE `set_model` so Esc can interrupt a
        // stalled model-switch RPC as well as the prompt turn itself.
        if let Ok(mut cg) = active_cancel.lock() {
            *cg = Some(ActiveCancel::Acp {
                handle: warm.session.cancel_handle(),
                token: turn.clone(),
            });
        }
        let mut agy_model_note: Option<&'static str> = None;
        if spec.name == "agy"
            && !ctx.model.is_empty()
            && (warm.needs_model || warm.effort != ctx.thinking_effort)
        {
            let _ = tx.send(WorkerMsg::Status(format!("setting {} model…", spec.name)));
            let switched = if let Some(lvl) = ctx.thinking_effort.as_deref() {
                let with_effort = format!("{}-{lvl}", ctx.model);
                warm.session.set_model(&with_effort) || warm.session.set_model(&ctx.model)
            } else {
                warm.session.set_model(&ctx.model)
            };
            warm.needs_model = false;
            warm.effort = ctx.thinking_effort.clone();
            if !switched {
                agy_model_note = Some("model:agy-default");
            }
        }
        let stream_tx = tx.clone();
        let permission_tx = tx.clone();
        let acp_permission = ctx.permission;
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
                AcpEvent::Usage(usage) => {
                    let _ = stream_tx.send(WorkerMsg::Usage(usage));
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
                    acp_session_id: Some(warm.session.session_id().to_owned()),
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

    let spawn_epoch = read_harness_auth_epoch(auth_epoch_path.as_deref(), spec.name);
    let existing_sid = cli_session.lock().ok().and_then(|mut g| {
        if g.as_ref()
            .is_some_and(|(h, _, epoch)| h == spec.name && *epoch != spawn_epoch)
        {
            *g = None;
        }
        g.as_ref()
            .filter(|(h, _, epoch)| h == spec.name && *epoch == spawn_epoch)
            .map(|(_, id, _)| id.clone())
    });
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
                            *g = Some((harness_owned.clone(), sid, spawn_epoch));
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
            let footer = format_footer(
                res.status_code,
                started.elapsed(),
                stats.as_ref(),
                res.metrics.next_fuel,
                seq,
            );
            WorkerResult::Assistant {
                harness: spec.name.to_string(),
                acp_session_id: None,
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
            let ledger = engine.ledger().last_row().ok().flatten().map(|r| {
                format!(
                    "seq {} · sha256:{}",
                    r.seq,
                    theme::short_hash(&r.row_sha256)
                )
            });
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
    let engine =
        MorpheusEngine::open_with_profile(&app.dir, &state_dir, &memory_profile, host, tab)?;
    let mut state = TuiState::new(app, &engine, role, harness, provider, base_url)?;
    state.restore_tab_history();
    if state.harness != "agy" && state.acp_resume.is_none() {
        state.prewarm_acp();
    }
    // Warm DNS + TLS keep-alive sockets in the background while the user types.
    state.prewarm_provider_origin();

    let mut active_mouse_capture = state.mouse_capture;
    let guard = TerminalGuard::enter(active_mouse_capture)?;
    let enhanced_keys = guard.enhanced_keys;
    let backend = AtomicCrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut dirty = true;
    let mut stream_dirty = false;
    let mut last_draw = Instant::now() - EMBLEM_FRAME_INTERVAL;
    let mut last_drag_scroll = Instant::now();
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
            if outcome.1 {
                state.bump_auth_epoch(&action.harness);
                state.auth_hub.mark_bumped_for_probe(&action.harness);
            }
            if canonical_auth_harness(&action.harness) == canonical_auth_harness(&state.harness) {
                state.ensure_handoff_before_respawn(&action.harness, &action.harness);
                state.reset_cli_session();
                state.reset_warm_acp();
            }
            state.model_catalog.refresh();
            state.auth_hub.startup_notified = false;
            state
                .auth_hub
                .probe_one(&action.harness, state.provider.clone(), state.dir.clone());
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
                    if outcome.1 {
                        SystemTone::Success
                    } else {
                        SystemTone::Warning
                    },
                );
            }
            dirty = true;
        }

        if let Some(path) = state.pending_team_edit.take() {
            if let Some((program, mut args)) = resolve_editor() {
                args.push(path.display().to_string());
                let banner = format!("editing {} · save and quit to reload", path.display());
                match run_foreground_command(
                    &mut terminal,
                    &program,
                    &args,
                    &state.dir,
                    enhanced_keys,
                    active_mouse_capture,
                    Some(&banner),
                ) {
                    Ok((message, ok)) => {
                        if !ok {
                            state.push_system("orchestrator team", message, SystemTone::Warning);
                        }
                        match team_config::load(&state.dir) {
                            Ok(load) => {
                                state.orchestrator_team = state_team_from_config(&load.config);
                                state.team_ignored_untrusted = load.workspace_ignored_untrusted;
                                state.team_fingerprint = team_file_fingerprint(&state.dir);
                                if ok {
                                    state.push_system(
                                        "orchestrator team",
                                        "team.toml reloaded",
                                        SystemTone::Accent,
                                    );
                                }
                            }
                            Err(error) => state.push_system(
                                "orchestrator team",
                                format!(
                                    "roster not reloaded: {error} · fix the file and run /team edit again"
                                ),
                                SystemTone::Warning,
                            ),
                        }
                    }
                    Err(error) => state.push_system(
                        "orchestrator team",
                        format!("could not launch {program}: {error}"),
                        SystemTone::Warning,
                    ),
                }
            } else {
                state.push_system(
                    "orchestrator team",
                    "no editor found: set $VISUAL or $EDITOR",
                    SystemTone::Warning,
                );
            }
            dirty = true;
        }

        if let Some(path) = state.pending_plan_edit.take() {
            if let Some((program, mut args)) = resolve_editor() {
                args.push(path.display().to_string());
                let banner = "editing plan · save and quit to review".to_string();
                match run_foreground_command(
                    &mut terminal,
                    &program,
                    &args,
                    &state.dir,
                    enhanced_keys,
                    active_mouse_capture,
                    Some(&banner),
                ) {
                    Ok((_message, ok)) if ok => match std::fs::read_to_string(&path) {
                        Ok(raw) => match state.apply_edited_plan(&raw) {
                            Ok(()) => state.push_system(
                                "plan updated",
                                "schema valid · nothing has been dispatched",
                                SystemTone::Accent,
                            ),
                            Err(reason) => state.push_system(
                                "plan edit rejected",
                                format!("{reason}\nthe previous plan is still pending"),
                                SystemTone::Error,
                            ),
                        },
                        Err(error) => state.push_system(
                            "plan edit",
                            format!("could not read {}: {error}", path.display()),
                            SystemTone::Warning,
                        ),
                    },
                    Ok((_message, _)) => state.push_system(
                        "plan edit",
                        "editor exited without saving · the plan is unchanged",
                        SystemTone::Warning,
                    ),
                    Err(error) => state.push_system(
                        "plan edit",
                        format!("could not launch {program}: {error}"),
                        SystemTone::Warning,
                    ),
                }
            } else {
                state.push_system(
                    "plan edit",
                    "no editor found: set $VISUAL or $EDITOR",
                    SystemTone::Warning,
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
        if state.reconcile_model_catalog() {
            dirty = true;
        }
        if state.poll_team_file() {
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
        if state.poll_report_task() {
            dirty = true;
        }
        if state.poll_toast_expiry() {
            dirty = true;
        }
        let picker_open = state.resume_picker.is_some();
        if let Some(picker) = state.resume_picker.as_mut() {
            // Raw-text search runs on its own thread; keep polling it here so a
            // late hit reaches the screen even when the picker is idle.
            if !state.session_index.scanning {
                picker.ensure_deep_search(&state.session_index.sessions);
            }
            if picker.poll_deep_search() {
                dirty = true;
            }
        }
        let was_scanning = state.session_index.scanning;
        let index_changed = state.session_index.poll(picker_open);
        if was_scanning && !state.session_index.scanning {
            if let Some(picker) = state.resume_picker.as_mut() {
                picker.stop_deep_search();
                picker.deep_hits.clear();
                picker.deep_version = picker.deep_version.wrapping_add(1);
                dirty = true;
            }
        }
        if !state.session_index.scanning && state.session_index.pending_refresh {
            state.session_index.refresh(&state.state_dir, &state.host);
        }
        if index_changed && picker_open {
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

        if let Some(sel) = state
            .text_selection
            .as_mut()
            .filter(|s| s.dragging && s.edge != 0)
        {
            let period = Duration::from_millis(60);
            anim_interval = Some(anim_interval.unwrap_or(period).min(period));
            if now.duration_since(last_drag_scroll) >= period {
                last_drag_scroll = now;
                let next = if sel.edge < 0 {
                    state.scroll.saturating_sub(1)
                } else {
                    (state.scroll + 1).min(state.last_max_scroll)
                };
                if next != state.scroll {
                    sel.scroll(state.scroll, next);
                    state.scroll = next;
                    state.auto_scroll = next == state.last_max_scroll;
                    dirty = true;
                }
            }
        }
        if stream_dirty
            && now.saturating_duration_since(last_draw) + POLL_JITTER_ALLOWANCE
                >= EMBLEM_FRAME_INTERVAL
        {
            dirty = true;
        }

        if dirty {
            // `AtomicCrosstermBackend` brackets the entire frame in one DEC
            // 2026 synchronized update with `Hide -> diff -> MoveTo -> Show`
            // so the cursor never flashes on a diffed cell (status bar, timer,
            // or transcript) on any terminal.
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
                let rem =
                    EMBLEM_FRAME_INTERVAL.saturating_sub(now.saturating_duration_since(last_draw));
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
                            picker.insert_str(text.trim());
                        } else if state.team_modal.is_some()
                            || state.tree_modal.is_some()
                            || state.settings_modal.is_some()
                            || state.approval_modal.is_some()
                            || state.report_pane.is_some()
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
                            // Capture the initial page and every crossed page even if
                            // release is already queued in this input batch.
                            if state.text_selection.as_ref().is_some_and(|s| s.dragging)
                                && !matches!(mouse.kind, MouseEventKind::Drag(_))
                            {
                                break;
                            }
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

    // Ctrl+C and other direct exits bypass the `/quit` handler; never leave a
    // finished (or streaming) turn, preference, or prompt-history write only
    // in memory.
    state.checkpoint_inflight_turn();
    flush_transcript_writes();
    flush_persist_queue();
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
            let had_selection = state.text_selection.take().is_some();
            // Active floating modals receive clicks first; clicking outside closes them.
            if state.plan_pane.is_some() {
                if let Some(modal_rect) = state.hit_map.modal_rect {
                    if !rect_contains(modal_rect, col, row) {
                        state.plan_pane = None;
                        return true;
                    }
                }
                return false;
            }
            if state.agents_pane.open {
                if let Some(modal_rect) = state.hit_map.modal_rect {
                    if !rect_contains(modal_rect, col, row) {
                        state.agents_pane.open = false;
                        return true;
                    }
                }
                return false;
            }
            if state.auth_modal.is_some() {
                let in_subflow = state
                    .auth_modal
                    .as_ref()
                    .is_some_and(|m| m.active_login.is_some() || m.api_key_prompt.is_some());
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
                        }
                        return true;
                    }
                }
                if let Some(search_rect) = state.hit_map.modal_search_inner {
                    if rect_contains(search_rect, col, row) {
                        if let Some(picker) = state.resume_picker.as_mut() {
                            let rel_col =
                                col.saturating_sub(search_rect.x.saturating_add(2)) as usize;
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
                            let Some(picker) = state.resume_picker.as_mut() else {
                                return false;
                            };
                            let Some(item) = picker.row_at(&state.session_index, clicked_idx)
                            else {
                                return false;
                            };
                            (picker.selected == clicked_idx, item)
                        };
                        if was_selected {
                            let chosen = chosen.clone();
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
                            let rel_col =
                                col.saturating_sub(search_rect.x.saturating_add(2)) as usize;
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
                            let was_sel = state
                                .tree_modal
                                .as_ref()
                                .is_some_and(|m| m.selected == clicked_idx);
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
            // Drag-to-select inside the transcript area (no Shift required).
            if let Some(rect) = state.transcript_rect {
                if rect_contains(rect, col, row) {
                    state.text_selection = Some(TextSelection::new(rect, state.scroll, col, row));
                    return true;
                }
            }
            return had_selection;
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if let (Some(rect), Some(sel)) = (state.transcript_rect, state.text_selection.as_mut())
            {
                if sel.dragging {
                    sel.drag(rect, state.scroll, col, row);
                    return true;
                }
            }
            return false;
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if let (Some(rect), Some(sel)) = (state.transcript_rect, state.text_selection.as_mut())
            {
                if sel.dragging {
                    sel.drag(rect, state.scroll, col, row);
                    let text = sel.finish();
                    #[cfg(test)]
                    test_hooks::record_copy(&text);
                    if text.is_empty() {
                        state.text_selection = None;
                    } else {
                        let chars = text.chars().count();
                        match copy_to_clipboard(&text) {
                            Ok(method) => {
                                state.role_toast =
                                    Some(format!("copied {chars} chars via {method}"));
                            }
                            Err(err) => {
                                state.role_toast = Some(format!("copy failed: {err}"));
                            }
                        }
                    }
                    return true;
                }
            }
            return false;
        }
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            if let Some(sel) = state.text_selection.as_mut().filter(|s| s.dragging) {
                let step = TRANSCRIPT_SCROLL_LINES
                    .min(state.transcript_rect.map_or(1, |r| r.height as usize));
                let next = if matches!(mouse.kind, MouseEventKind::ScrollUp) {
                    state.scroll.saturating_sub(step)
                } else {
                    (state.scroll + step).min(state.last_max_scroll)
                };
                sel.scroll(state.scroll, next);
                state.scroll = next;
                state.auto_scroll = next == state.last_max_scroll;
                return true;
            }
            state.text_selection = None;
        }
        _ => return false,
    }

    let delta_up = matches!(mouse.kind, MouseEventKind::ScrollUp);

    if state.plan_pane.is_some() {
        state.plan_pane_move(if delta_up { -1 } else { 1 });
        return true;
    }
    if state.agents_pane.open {
        state
            .agents_pane
            .scroll_selected(if delta_up { -3 } else { 3 });
        return true;
    }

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

/// Keys for the plan review card: accept, edit in `$EDITOR`, or refuse.
fn handle_report_key(state: &mut TuiState, key: KeyEvent) {
    let Some(mut pane) = state.report_pane.take() else {
        return;
    };
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    // A network request owns the pane until it completes. Do not accept edits
    // that would make the submitted payload diverge from what is on screen.
    if pane.task.is_some() {
        if key.code == KeyCode::Esc {
            pane.set_status(
                "a GitHub request is in flight; wait for it to finish",
                false,
            );
        }
        state.report_pane = Some(pane);
        return;
    }

    if pane.editor.is_some() {
        handle_report_editor_key(&mut pane, key);
        state.report_pane = Some(pane);
        return;
    }

    if let Some(number) = pane.comment_confirm {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                if !pane.auth.available {
                    pane.comment_confirm = None;
                    pane.set_status(format!("cannot comment: {}", pane.auth.display()), false);
                } else {
                    spawn_report_comment(&mut pane, number);
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                pane.comment_confirm = None;
                pane.set_status("comment cancelled; nothing sent", true);
            }
            _ => {}
        }
        state.report_pane = Some(pane);
        return;
    }

    if let Some(approved) = pane.confirm_digest.clone() {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                if pane.digest() != approved {
                    pane.confirm_digest = None;
                    pane.set_status(
                        "payload changed since confirmation; review and confirm again",
                        false,
                    );
                } else if !pane.auth.available {
                    pane.confirm_digest = None;
                    pane.set_status(format!("cannot submit: {}", pane.auth.display()), false);
                } else {
                    spawn_report_submit(&mut pane);
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                pane.confirm_digest = None;
                pane.set_status("submission cancelled; nothing sent", true);
            }
            KeyCode::Char('e') | KeyCode::Char('E') if !ctrl => {
                // Editing from the confirmation prompt is always allowed, but
                // it invalidates the pending approval.
                let value = match pane.focus {
                    ReportFocus::Title => pane.title.clone(),
                    ReportFocus::Body => pane.body.clone(),
                };
                pane.confirm_digest = None;
                pane.editor = Some((pane.focus, InlineEditor::new(&value)));
                pane.set_status(
                    "confirmation cleared · Enter saves the edit · confirm again",
                    false,
                );
            }
            _ => {}
        }
        state.report_pane = Some(pane);
        return;
    }

    let mut keep_pane = true;
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') if !ctrl => {
            keep_pane = false;
        }
        KeyCode::Tab | KeyCode::BackTab => {
            pane.focus = pane.focus.next();
        }
        KeyCode::Enter | KeyCode::Char('e') | KeyCode::Char('E') if !ctrl => {
            let value = match pane.focus {
                ReportFocus::Title => pane.title.clone(),
                ReportFocus::Body => pane.body.clone(),
            };
            pane.editor = Some((pane.focus, InlineEditor::new(&value)));
            pane.set_status(
                format!(
                    "editing {} · Enter save · Alt+Enter newline · Esc cancel",
                    pane.focus.label()
                ),
                true,
            );
        }
        KeyCode::Up => pane.scroll = pane.scroll.saturating_sub(1),
        KeyCode::Down => pane.scroll = pane.scroll.saturating_add(1),
        KeyCode::PageUp => pane.scroll = pane.scroll.saturating_sub(10),
        KeyCode::PageDown => pane.scroll = pane.scroll.saturating_add(10),
        KeyCode::Home => pane.scroll = 0,
        KeyCode::End => pane.scroll = pane.body.lines().count().saturating_sub(1),
        KeyCode::Char('[') => {
            pane.duplicate_selection = pane.duplicate_selection.saturating_sub(1);
        }
        KeyCode::Char(']') => {
            if pane.duplicate_selection + 1 < pane.duplicates.len() {
                pane.duplicate_selection += 1;
            }
        }
        KeyCode::Char('w') | KeyCode::Char('W') if !ctrl => match pane.export() {
            Ok(path) => pane.set_status(format!("exported Markdown to {}", path.display()), true),
            Err(error) => pane.set_status(format!("export failed: {error}"), false),
        },
        KeyCode::Char('d') | KeyCode::Char('D') if !ctrl => {
            spawn_duplicate_check(&mut pane);
        }
        KeyCode::Char('l') | KeyCode::Char('L') if !ctrl => {
            if let Some(duplicate) = pane.selected_duplicate().cloned() {
                let reference = format!("Related: #{}", duplicate.number);
                if !pane.body.contains(&reference) {
                    pane.body.push_str(&format!("\n\n{reference}\n"));
                    pane.confirm_digest = None;
                    pane.set_status(
                        format!("linked existing issue #{} in the body", duplicate.number),
                        true,
                    );
                } else {
                    pane.set_status(
                        format!("issue #{} is already linked", duplicate.number),
                        true,
                    );
                }
            } else {
                pane.set_status("no duplicate selected; press [d] to check", false);
            }
        }
        KeyCode::Char('c') | KeyCode::Char('C') if !ctrl => {
            if let Some(duplicate) = pane.selected_duplicate().cloned() {
                pane.comment_confirm = Some(duplicate.number);
                pane.set_status(
                    format!(
                        "comment on #{} posts the exact body above · y confirm · n cancel",
                        duplicate.number
                    ),
                    false,
                );
            } else {
                pane.set_status("no duplicate selected; press [d] to check", false);
            }
        }
        KeyCode::Char('s') | KeyCode::Char('S') if ctrl => {
            if pane.title.trim().is_empty() {
                pane.set_status("title cannot be empty", false);
            } else if !pane.auth.available {
                pane.set_status(format!("cannot submit: {}", pane.auth.display()), false);
            } else {
                pane.confirm_digest = Some(pane.digest());
                pane.set_status(
                    format!(
                        "submit to {} ({})? y confirms the exact payload · n returns",
                        pane.target.repo,
                        pane.target.visibility.label()
                    ),
                    false,
                );
            }
        }
        _ => {}
    }
    if keep_pane {
        state.report_pane = Some(pane);
    }
}

fn handle_report_editor_key(pane: &mut ReportPane, key: KeyEvent) {
    let Some((focus, mut editor)) = pane.editor.take() else {
        return;
    };
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let mut keep = true;
    let mut commit = false;
    match key.code {
        KeyCode::Esc => {
            keep = false;
            pane.set_status(format!("{} edit cancelled", focus.label()), true);
        }
        KeyCode::Enter if alt => editor.insert_char('\n'),
        KeyCode::Enter => commit = true,
        KeyCode::Char('j') | KeyCode::Char('J') if ctrl => editor.insert_char('\n'),
        KeyCode::Backspace if alt => editor.delete_word_back(),
        KeyCode::Backspace => editor.backspace(),
        KeyCode::Delete => editor.delete_forward(),
        KeyCode::Left => editor.move_left(),
        KeyCode::Right => editor.move_right(),
        KeyCode::Home => editor.move_home(),
        KeyCode::End => editor.move_end(),
        KeyCode::Char('u') | KeyCode::Char('U') if ctrl => editor.kill_to_start(),
        KeyCode::Char('w') | KeyCode::Char('W') if ctrl => editor.delete_word_back(),
        KeyCode::Char(ch) if !ctrl && !alt => editor.insert_char(ch),
        _ => {}
    }
    if commit {
        let cleaned = diagnostics::sanitize_text(&editor.text());
        match focus {
            ReportFocus::Title => {
                // A title is one line; Enter saves, it never splits the title.
                pane.title = cleaned
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(256)
                    .collect();
            }
            ReportFocus::Body => {
                pane.body = clamp_text_bytes(&cleaned, MAX_ISSUE_BODY_BYTES);
            }
        }
        pane.confirm_digest = None;
        pane.comment_confirm = None;
        pane.set_status(
            format!(
                "{} saved · previous confirmation invalidated",
                focus.label()
            ),
            true,
        );
        keep = false;
    }
    if keep {
        pane.editor = Some((focus, editor));
    }
}

fn spawn_report_submit(pane: &mut ReportPane) {
    let (tx, rx) = mpsc::channel();
    let target = pane.target.clone();
    let title = pane.title.clone();
    let body = pane.body.clone();
    pane.confirm_digest = None;
    pane.task = Some(rx);
    pane.set_status(
        format!(
            "submitting to {} ({}) · exact reviewed payload",
            target.repo,
            target.visibility.label()
        ),
        true,
    );
    std::thread::spawn(move || {
        let result = issues::submit_report(target, &title, &body);
        let _ = tx.send(ReportTaskMsg::Submitted(result));
    });
}

fn spawn_duplicate_check(pane: &mut ReportPane) {
    let (tx, rx) = mpsc::channel();
    let target = pane.target.clone();
    let fingerprint = pane.fingerprint.clone();
    pane.task = Some(rx);
    pane.set_status(
        "checking existing issues (read-only; no diagnostic content is sent)",
        true,
    );
    std::thread::spawn(move || {
        let result = issues::find_duplicate_reports(target, &fingerprint, 5);
        let _ = tx.send(ReportTaskMsg::Duplicates(result));
    });
}

fn spawn_report_comment(pane: &mut ReportPane, number: u64) {
    let (tx, rx) = mpsc::channel();
    let target = pane.target.clone();
    let body = pane.body.clone();
    pane.comment_confirm = None;
    pane.task = Some(rx);
    pane.set_status(
        format!("commenting on #{number} · exact reviewed payload"),
        true,
    );
    std::thread::spawn(move || {
        let result = issues::comment_report(target, number, &body);
        let _ = tx.send(ReportTaskMsg::Commented(number, result));
    });
}

fn handle_plan_review_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl {
        // Ctrl+C cancels the proposal instead of quitting; a second Ctrl+C
        // (with no plan pending) keeps its usual quit behavior.
        if matches!(key.code, KeyCode::Char('c')) {
            state.refuse_pending_plan();
        }
        return;
    }
    match key.code {
        KeyCode::Char('u') => state.authorize_decisions(),
        KeyCode::Char('a') | KeyCode::Char('A') | KeyCode::Enter => state.accept_pending_plan(),
        KeyCode::Char('e') | KeyCode::Char('E') => state.edit_pending_plan(),
        KeyCode::Char('p') | KeyCode::Char('P') => state.open_plan_pane(),
        KeyCode::Char('r') | KeyCode::Char('R') | KeyCode::Esc => state.refuse_pending_plan(),
        _ => {}
    }
}

fn handle_plan_editor_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if ctrl {
        match key.code {
            KeyCode::Char('c') => {
                if let Some(pane) = state.plan_pane.as_mut() {
                    pane.editor = None;
                    pane.set_status("edit cancelled", true);
                }
                return;
            }
            KeyCode::Char('j') | KeyCode::Char('J') => {
                if let Some(editor) = state
                    .plan_pane
                    .as_mut()
                    .and_then(|pane| pane.editor.as_mut())
                    .map(|(_, editor)| editor)
                {
                    editor.insert_char('\n');
                }
                return;
            }
            KeyCode::Char('a') => {
                if let Some(editor) = state
                    .plan_pane
                    .as_mut()
                    .and_then(|pane| pane.editor.as_mut())
                    .map(|(_, editor)| editor)
                {
                    editor.move_home();
                }
                return;
            }
            KeyCode::Char('e') => {
                if let Some(editor) = state
                    .plan_pane
                    .as_mut()
                    .and_then(|pane| pane.editor.as_mut())
                    .map(|(_, editor)| editor)
                {
                    editor.move_end();
                }
                return;
            }
            KeyCode::Char('u') => {
                if let Some(editor) = state
                    .plan_pane
                    .as_mut()
                    .and_then(|pane| pane.editor.as_mut())
                    .map(|(_, editor)| editor)
                {
                    editor.kill_to_start();
                }
                return;
            }
            KeyCode::Char('w') => {
                if let Some(editor) = state
                    .plan_pane
                    .as_mut()
                    .and_then(|pane| pane.editor.as_mut())
                    .map(|(_, editor)| editor)
                {
                    editor.delete_word_back();
                }
                return;
            }
            _ => {}
        }
    }
    match key.code {
        KeyCode::Esc => {
            if let Some(pane) = state.plan_pane.as_mut() {
                pane.editor = None;
                pane.set_status("edit cancelled", true);
            }
        }
        KeyCode::Enter if !alt => state.plan_pane_commit_edit(),
        KeyCode::Enter if alt => {
            if let Some(editor) = state
                .plan_pane
                .as_mut()
                .and_then(|pane| pane.editor.as_mut())
                .map(|(_, editor)| editor)
            {
                editor.insert_char('\n');
            }
        }
        KeyCode::Backspace => {
            if let Some(editor) = state
                .plan_pane
                .as_mut()
                .and_then(|pane| pane.editor.as_mut())
                .map(|(_, editor)| editor)
            {
                editor.backspace();
            }
        }
        KeyCode::Delete => {
            if let Some(editor) = state
                .plan_pane
                .as_mut()
                .and_then(|pane| pane.editor.as_mut())
                .map(|(_, editor)| editor)
            {
                editor.delete_forward();
            }
        }
        KeyCode::Left => {
            if let Some(editor) = state
                .plan_pane
                .as_mut()
                .and_then(|pane| pane.editor.as_mut())
                .map(|(_, editor)| editor)
            {
                editor.move_left();
            }
        }
        KeyCode::Right => {
            if let Some(editor) = state
                .plan_pane
                .as_mut()
                .and_then(|pane| pane.editor.as_mut())
                .map(|(_, editor)| editor)
            {
                editor.move_right();
            }
        }
        KeyCode::Home => {
            if let Some(editor) = state
                .plan_pane
                .as_mut()
                .and_then(|pane| pane.editor.as_mut())
                .map(|(_, editor)| editor)
            {
                editor.move_home();
            }
        }
        KeyCode::End => {
            if let Some(editor) = state
                .plan_pane
                .as_mut()
                .and_then(|pane| pane.editor.as_mut())
                .map(|(_, editor)| editor)
            {
                editor.move_end();
            }
        }
        KeyCode::Char(ch) if !ctrl && !alt => {
            if let Some(editor) = state
                .plan_pane
                .as_mut()
                .and_then(|pane| pane.editor.as_mut())
                .map(|(_, editor)| editor)
            {
                editor.insert_char(ch);
            }
        }
        _ => {}
    }
}

fn handle_plan_pane_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if state
        .plan_pane
        .as_ref()
        .is_some_and(|pane| pane.editor.is_some())
    {
        handle_plan_editor_key(state, key);
        return;
    }
    if ctrl {
        match key.code {
            KeyCode::Char('c') => {
                state.plan_pane = None;
                state.role_toast = Some("plan review closed · Esc again to refuse".into());
            }
            KeyCode::Char('j') | KeyCode::Char('J') => state.plan_pane_move(1),
            KeyCode::Char('k') | KeyCode::Char('K') => state.plan_pane_move(-1),
            KeyCode::Char('a') => state.accept_pending_plan(),
            _ => {}
        }
        return;
    }
    match key.code {
        KeyCode::Esc => {
            state.plan_pane = None;
            state.role_toast = Some("plan review closed · [p] reopens".into());
        }
        KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => state.plan_pane_cycle_focus(true),
        KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => state.plan_pane_cycle_focus(false),
        KeyCode::Up | KeyCode::Char('k') => state.plan_pane_move(-1),
        KeyCode::Down | KeyCode::Char('j') => state.plan_pane_move(1),
        KeyCode::PageUp => state.plan_pane_move(-5),
        KeyCode::PageDown => state.plan_pane_move(5),
        KeyCode::Home => state.plan_pane_move(-(MAX_PLAN_STEPS as isize)),
        KeyCode::End => state.plan_pane_move(MAX_PLAN_STEPS as isize),
        KeyCode::Enter | KeyCode::Char(' ') => state.plan_pane_begin_edit(),
        KeyCode::Char('u') => state.authorize_decisions(),
        KeyCode::Char('a') | KeyCode::Char('A') => state.accept_pending_plan(),
        KeyCode::Char('r') | KeyCode::Char('R') => state.refuse_pending_plan(),
        KeyCode::Char('e') | KeyCode::Char('E') => state.edit_pending_plan(),
        KeyCode::Char('g') | KeyCode::Char('G') => {
            let goal = state
                .pending_plan
                .as_ref()
                .map(|pending| pending.plan.goal.clone())
                .unwrap_or_default();
            if let Some(pane) = state.plan_pane.as_mut() {
                pane.focus = PlanFocus::Goal;
                pane.editor = Some((PlanFocus::Goal, InlineEditor::new(&goal)));
            }
        }
        KeyCode::Char('n') | KeyCode::Char('N') => state.plan_pane_add_step(),
        KeyCode::Char('d') | KeyCode::Char('D') => state.plan_pane_delete_step(),
        _ => {}
    }
}

fn handle_agent_steer_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if ctrl {
        match key.code {
            KeyCode::Char('c') => {
                state.agents_pane.steering = None;
            }
            KeyCode::Char('u') => {
                if let Some(editor) = state.agents_pane.steering.as_mut() {
                    editor.kill_to_start();
                }
            }
            KeyCode::Char('w') => {
                if let Some(editor) = state.agents_pane.steering.as_mut() {
                    editor.delete_word_back();
                }
            }
            KeyCode::Char('j') => {
                if let Some(editor) = state.agents_pane.steering.as_mut() {
                    editor.insert_char('\n');
                }
            }
            _ => {}
        }
        return;
    }
    match key.code {
        KeyCode::Esc => {
            state.agents_pane.steering = None;
        }
        KeyCode::Enter if !alt => {
            let text = state
                .agents_pane
                .steering
                .take()
                .map(|editor| editor.text())
                .unwrap_or_default();
            if text.trim().is_empty() {
                return;
            }
            state.push_agent_steer(text);
        }
        KeyCode::Enter if alt => {
            if let Some(editor) = state.agents_pane.steering.as_mut() {
                editor.insert_char('\n');
            }
        }
        KeyCode::Backspace => {
            if let Some(editor) = state.agents_pane.steering.as_mut() {
                editor.backspace();
            }
        }
        KeyCode::Delete => {
            if let Some(editor) = state.agents_pane.steering.as_mut() {
                editor.delete_forward();
            }
        }
        KeyCode::Left => {
            if let Some(editor) = state.agents_pane.steering.as_mut() {
                editor.move_left();
            }
        }
        KeyCode::Right => {
            if let Some(editor) = state.agents_pane.steering.as_mut() {
                editor.move_right();
            }
        }
        KeyCode::Home => {
            if let Some(editor) = state.agents_pane.steering.as_mut() {
                editor.move_home();
            }
        }
        KeyCode::End => {
            if let Some(editor) = state.agents_pane.steering.as_mut() {
                editor.move_end();
            }
        }
        KeyCode::Char(ch) if !ctrl && !alt => {
            if let Some(editor) = state.agents_pane.steering.as_mut() {
                editor.insert_char(ch);
            }
        }
        _ => {}
    }
}

fn handle_agents_key(state: &mut TuiState, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    if state.agents_pane.steering.is_some() {
        handle_agent_steer_key(state, key);
        return;
    }
    if ctrl {
        match key.code {
            KeyCode::Char('c') => {
                if state.is_busy() {
                    state.queued_prompts.clear();
                    state.cancel_active_turn(true, "cancelled");
                    state.push_system("cancelled", "cancelled active request", SystemTone::Warning);
                } else {
                    state.agents_pane.open = false;
                }
            }
            KeyCode::Char('u') => {
                state.agents_pane.scroll_selected(-10);
            }
            KeyCode::Char('d') => {
                state.agents_pane.scroll_selected(10);
            }
            _ => {}
        }
        return;
    }
    if alt && matches!(key.code, KeyCode::Char('a') | KeyCode::Char('A')) {
        state.agents_pane.open = false;
        return;
    }
    match key.code {
        KeyCode::Esc => state.agents_pane.open = false,
        KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => state.agents_pane.select_next(true),
        KeyCode::BackTab | KeyCode::Left | KeyCode::Char('h') => {
            state.agents_pane.select_next(false)
        }
        KeyCode::Char(ch @ '1'..='9') => {
            let index = ch as usize - '1' as usize;
            state.agents_pane.select(index);
        }
        KeyCode::Up | KeyCode::Char('k') => {
            state.agents_pane.scroll_selected(-3);
        }
        KeyCode::Down | KeyCode::Char('j') => {
            state.agents_pane.scroll_selected(3);
        }
        KeyCode::PageUp => {
            state.agents_pane.scroll_selected(-20);
        }
        KeyCode::PageDown => {
            state.agents_pane.scroll_selected(20);
        }
        KeyCode::Home => {
            state.agents_pane.jump_selected_top();
        }
        KeyCode::End => {
            state.agents_pane.follow_selected(true);
        }
        KeyCode::Char('i') | KeyCode::Char('I') => {
            state.agents_pane.steering = Some(InlineEditor::default());
            state.agents_pane.follow_selected(true);
        }
        KeyCode::Char('f') | KeyCode::Char('F') => {
            state.agents_pane.toggle_selected_follow();
        }
        _ => {}
    }
}

fn handle_key(state: &mut TuiState, key: KeyEvent) {
    state.text_selection = None;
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
    if state.report_pane.is_some() {
        handle_report_key(state, key);
        return;
    }
    if state.plan_pane.is_some() {
        handle_plan_pane_key(state, key);
        return;
    }
    if state.agents_pane.open {
        handle_agents_key(state, key);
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
    // A proposed plan owns the keyboard until the operator decides.
    if state.pending_plan.is_some() {
        handle_plan_review_key(state, key);
        return;
    }

    // User keybindings (global commands only) run before the built-in map.
    if let Some(event) = binding_event(&key) {
        if let Some(command) = state.resolve_keybinding(&event) {
            if state.run_keybinding(&command) {
                return;
            }
        }
    }

    if ctrl {
        match key.code {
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
            } else if crate::commands::strip_slash_command(&state.input).is_some()
                || state.input == "/"
            {
                // Esc dismisses the slash-command palette. A normal draft (and
                // absolute filesystem paths) are preserved so an accidental Esc
                // never throws away the prompt, and the paste registry stays
                // intact so recalled history entries never lose pasted content.
                state.input.clear();
                state.cursor = 0;
                state.composer_scroll = 0;
                state.slash_selection = 0;
                state.desired_col = None;
                state.history_idx = None;
                state.history_draft = None;
                state.history_nav_pure = false;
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
    let slash_matches = matching_slash_commands(
        &state.input,
        &state.harness,
        &state.harness_commands,
        &state.custom_commands,
    );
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

    state.transcript_rect = None;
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
    if let (Some(sel), Some(rect)) = (&state.text_selection, state.transcript_rect) {
        sel.highlight(frame.buffer_mut(), rect, state.scroll, p.accent, p.bg);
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
            Span::styled(
                " force-send now · ",
                Style::default().fg(p.muted).bg(p.surface_alt),
            ),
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
            Span::styled(toast, Style::default().fg(p.text_dim).bg(p.surface_alt)),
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
        || state.settings_modal.is_some()
        || state.plan_pane.is_some()
        || state.report_pane.is_some()
        || state.agents_pane.open;
    draw_composer(
        frame,
        chunks[2],
        state,
        &p,
        !any_modal_open,
        composer_visual,
    );
    draw_top_bar(frame, chunks[3], state, &p);
    draw_bottom_bar(frame, chunks[4], state, &p);

    if let Some(approval) = &state.approval_modal {
        draw_approval_modal(frame, area, approval, &p);
    } else if state.auth_modal.is_some() {
        draw_auth_modal(frame, area, state, &p);
    } else if state.report_pane.is_some() {
        draw_report_pane(frame, area, state, &p);
    } else if state.plan_pane.is_some() {
        draw_plan_pane(frame, area, state, &p);
    } else if state.agents_pane.open {
        draw_agents_pane(frame, area, state, &p);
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

    let emblem =
        ["◇", "◈", "◆", "❖"][((state.started_at.elapsed().as_millis() / 240) as usize) % 4];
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
            format!(
                " ⚙ team {}/3 · ^G ",
                state.orchestrator_team.configured_count()
            )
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
    spans.push(Span::styled(
        "· ",
        Style::default().fg(p.muted).bg(p.surface),
    ));
    spans.push(Span::styled(
        format!("{mark_glyph} {} ", theme::mark_label(state.mark)),
        Style::default().fg(mark_color).bg(p.surface),
    ));
    spans.push(Span::styled(
        "· ",
        Style::default().fg(p.muted).bg(p.surface),
    ));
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
        Span::styled(
            "◆ ",
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
        ),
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
    let mut tail = welcome_tail(role, p);
    normalize_display_lines(&mut tail);
    welcome.extend(tail);
    // Per-line alignment keeps the title page centered when it shares a
    // paragraph with the left-aligned transcript turns. The emblem rows keep
    // their exact fixed `cols` width (trailing spaces intact) so centering
    // never shifts or shears the 4D projection per row.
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

/// Terminal cells consumed by one tab stop.
const TAB_WIDTH: usize = 4;
const TAB_SPACES: &str = "        ";

/// Expand `\t` to four-column tab stops starting at `start_col`.
///
/// Raw tabs are poison for a cell grid: `unicode-width` scores them as 0 while
/// terminals jump to the next tab stop, so every column after a tab (selection
/// math, soft-wrap widths, `Buffer` symbols) disagrees. Expanding here keeps a
/// single column model everywhere while copying clean indentation.
pub(super) fn expand_tabs_at(text: &str, start_col: usize) -> String {
    let mut out = String::with_capacity(text.len() + TAB_WIDTH);
    let mut col = start_col;
    for grapheme in unicode_segmentation::UnicodeSegmentation::graphemes(text, true) {
        if grapheme == "\t" {
            let pad = TAB_WIDTH - col % TAB_WIDTH;
            out.push_str(&TAB_SPACES[..pad]);
            col += pad;
        } else {
            out.push_str(grapheme);
            col += Span::raw(grapheme).width();
        }
    }
    out
}

/// [`expand_tabs_at`] from column 0, borrowing when the text is already clean.
pub(super) fn expand_tabs(text: &str) -> Cow<'_, str> {
    if !text.as_bytes().contains(&b'\t') {
        return Cow::Borrowed(text);
    }
    Cow::Owned(expand_tabs_at(text, 0))
}

/// Strip trailing blanks from a rendered row.
///
/// Rendering used to append a space to code lines, user prompts and refusal
/// banners (`format!("{raw} ")`). Those spaces are invisible on screen but land
/// in the clipboard as silent padding. Trim them once, at the producer, so
/// height math, painting and copying all see the same text.
pub(super) fn normalize_display_line(line: &mut Line<'static>) {
    if line.spans.iter().any(|s| s.content.contains('\t')) {
        let mut col = 0usize;
        for span in &mut line.spans {
            if span.content.contains('\t') {
                let expanded = expand_tabs_at(&span.content, col);
                col += Span::raw(expanded.as_str()).width();
                span.content = Cow::Owned(expanded);
            } else {
                col += span.width();
            }
        }
    }
    let blanks = [' ', '\t', '\r'];
    let keep = line
        .spans
        .iter()
        .rposition(|span| !span.content.trim_end_matches(blanks).is_empty())
        .map_or(0, |index| index + 1);
    line.spans.truncate(keep);
    if let Some(span) = line.spans.last_mut() {
        let trimmed = span.content.trim_end_matches(blanks).len();
        if trimmed < span.content.len() {
            span.content.to_mut().truncate(trimmed);
        }
    }
}

/// Normalize every line produced by one render step.
pub(super) fn normalize_display_lines(lines: &mut [Line<'static>]) {
    for line in lines {
        normalize_display_line(line);
    }
}

/// Exact wrapped row count for a single `Line` matching
/// `Paragraph::wrap(Wrap { trim: false }).line_count(width)`.
///
/// Fast-paths pure printable ASCII lines whose total byte length fits inside
/// `width` (guaranteed 1 row, zero allocations, zero `WordWrapper` work), and
/// falls back to [`wrap::row_count`], the shared port of Ratatui's wrapper that
/// mouse selection also uses to slice the same visual rows.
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
    wrap::row_count(line, width)
}

/// Incrementally parse newly appended bytes of `state.live_text` into
/// `cached_live_complete_lines` (with per-line wrapped heights) and
/// `cached_live_tail_lines`. Reparse the unfinished line on append and
/// rebuild completed rows only when the layout changes.
fn update_live_markdown_cache(state: &mut TuiState, width: u16, p: &TuiPalette) {
    let md = Markdown {
        palette: p,
        width,
        details: state.expand_tools,
    };
    if state.cached_live_width != width {
        state.invalidate_live_cache();
    }
    if state.cached_live_version != state.live_text_version || state.cached_live_width != width {
        if state.live_text.len() < state.cached_live_bytes {
            state.invalidate_live_cache();
        }
        let remainder = &state.live_text[state.cached_live_bytes..];
        let mut cursor = 0usize;
        while let Some(nl_rel) = remainder[cursor..].find('\n') {
            let line_end = cursor + nl_rel;
            let raw = remainder[cursor..line_end].trim_end_matches('\r');
            let before = state.cached_live_complete_lines.len();
            md.line(
                &mut state.cached_live_complete_lines,
                &mut state.cached_live_in_code,
                raw,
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
        state.cached_live_tail_lines.clear();
        if !tail.is_empty() {
            let mut code = state.cached_live_in_code;
            md.line(&mut state.cached_live_tail_lines, &mut code, tail);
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
            state.welcome_rows_cache = Some((inner.width, inner.height, state.role.clone(), rows));
            rows
        }
    };

    // Reflow list continuations after a resize.
    if state.transcript_width != inner.width {
        state.transcript_width = inner.width;
        state.rendered_entries.fill(None);
        state.rendered_entry_heights.fill((0, 0));
    }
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
                            state.transcript_width,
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
            if let Some((tail, prior)) = state.cached_live_tail_lines.split_last() {
                live_post_lines.extend_from_slice(prior);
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
        if !state.live_thought.is_empty() {
            let thought_w = max_w.saturating_sub(4).max(16);
            let cache_key = (state.live_thought_version, thought_w);
            if state.cached_thought_key != cache_key {
                state.cached_thought_tail = wrap_thought_tail(&state.live_thought, thought_w, 4);
                state.cached_thought_key = cache_key;
            }
            // The header is stable whether or not text is streaming, so the
            // pane no longer oscillates between the answer and the reasoning.
            // The rolling tail is shown while there is no answer yet, or when
            // details are expanded.
            let show_body = state.expand_tools || state.live_text.is_empty();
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
                if !show_body {
                    hdr.push(Span::styled(
                        " · Ctrl+O to expand",
                        Style::default().fg(p.muted),
                    ));
                }
                live_post_lines.push(Line::from(hdr));
                if show_body {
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
        }
        let wave = render_activity_wave(wave_tick);
        let elapsed = state
            .busy_since
            .map(|t| format!("{:.1}s", t.elapsed().as_secs_f64()))
            .unwrap_or_default();
        let status = state.live_status.as_deref().unwrap_or("working");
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

    normalize_display_lines(&mut live_pre_lines);
    normalize_display_lines(&mut live_post_lines);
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
        if state.text_selection.as_ref().is_some_and(|s| s.dragging) {
            state.scroll = state.scroll.min(max_scroll);
        } else {
            state.scroll = scroll;
            state.auto_scroll = auto_scroll;
        }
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
                    state.transcript_width,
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
                    b.spans
                        .push(Span::styled("▍", Style::default().fg(p.accent)));
                }
                borrowed.push(b);
            }
        }
        borrowed.extend(live_post_lines.iter().map(borrow_line));

        let actual_rows = total_lines.min(viewport_h) as u16;
        let top_pad = inner.height.saturating_sub(actual_rows) / 2;
        let anchored = Rect {
            x: inner.x,
            y: inner.y.saturating_add(top_pad),
            width: inner.width,
            height: actual_rows,
        };
        state.transcript_rect = Some(anchored);
        paint_transcript(
            frame,
            borrowed,
            anchored,
            state.scroll,
            0,
            &mut state.text_selection,
        );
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
                        state.transcript_width,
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
                        b.spans
                            .push(Span::styled("▍", Style::default().fg(p.accent)));
                    }
                    borrowed.push(b);
                    row_cursor = line_end;
                }
            }

            if live_post_rows > 0 && row_cursor < view_end {
                borrowed.extend(live_post_lines.iter().map(borrow_line));
            }
        }

        let local_scroll = view_start
            .saturating_sub(skipped_rows)
            .min(u16::MAX as usize) as u16;
        state.transcript_rect = Some(inner);
        paint_transcript(
            frame,
            borrowed,
            inner,
            state.scroll,
            local_scroll,
            &mut state.text_selection,
        );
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

/// A compact, persisted form of a proposed plan.
///
/// The live TUI renders the plan as a card and strips the raw JSON from the
/// transcript. Replay cannot rebuild a card, so it stores this readable digest
/// instead of the fence.
fn plan_transcript_summary(plan: &TeamPlan) -> String {
    let mut out = format!("◆ plan proposed\nGoal: {}\n", plan.goal);
    for (index, step) in plan.steps.iter().enumerate() {
        let task = step.task.lines().next().unwrap_or("").trim();
        out.push_str(&format!(
            "{}. {} · {} — {}",
            index + 1,
            step.id,
            step.role,
            truncate_single_line(task, 120)
        ));
        if !step.depends_on.is_empty() {
            out.push_str(&format!(" (after {})", step.depends_on.join(", ")));
        }
        out.push('\n');
    }
    out
}

fn render_entry(
    lines: &mut Vec<Line<'static>>,
    entry: &EntryKind,
    p: &TuiPalette,
    expand_tools: bool,
    history_view: HistoryViewMode,
    width: u16,
) {
    let start = lines.len();
    render_entry_inner(lines, entry, p, expand_tools, history_view, width);
    // Tabs must never reach a terminal cell and invisible trailing padding must
    // never reach the clipboard; normalize each entry once as it is built.
    normalize_display_lines(&mut lines[start..]);
}

fn render_entry_inner(
    lines: &mut Vec<Line<'static>>,
    entry: &EntryKind,
    p: &TuiPalette,
    expand_tools: bool,
    history_view: HistoryViewMode,
    width: u16,
) {
    match entry {
        EntryKind::User { text, .. } => {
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
                    line.to_owned(),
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
            thought,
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
            render_thought_block(lines, thought.as_deref(), p, expand_tools);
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
            Markdown {
                palette: p,
                width,
                details: expand_tools,
            }
            .render(lines, text);
            lines.push(Line::from(vec![
                Span::styled("  ", Style::default()),
                Span::styled(footer.clone(), Style::default().fg(p.muted)),
            ]));
        }
        EntryKind::Plan { plan, state } => {
            let (label, color) = match state {
                PlanCardState::Proposed => ("plan proposed", p.accent),
                PlanCardState::Accepted => ("plan accepted", p.success),
                PlanCardState::Refused => ("plan refused", p.warning),
            };
            lines.push(Line::from(vec![
                Span::styled("▎ ", Style::default().fg(color)),
                Span::styled(
                    format!("◆ {label}"),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(
                        " · {} steps · rounds {} · parallel {}",
                        plan.steps.len(),
                        plan.max_rounds,
                        plan.max_parallel
                    ),
                    Style::default().fg(p.muted),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled("▎   ", Style::default().fg(color)),
                Span::styled("goal  ", Style::default().fg(p.muted)),
                Span::styled(
                    plan.goal.clone(),
                    Style::default().fg(p.text).add_modifier(Modifier::BOLD),
                ),
            ]));
            for (index, step) in plan.steps.iter().enumerate() {
                let mut spans = vec![
                    Span::styled("▎   ", Style::default().fg(p.muted)),
                    Span::styled(format!("{}  ", index + 1), Style::default().fg(p.muted)),
                    Span::styled(
                        step.id.clone(),
                        Style::default()
                            .fg(p.accent_alt)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!(" · {}", step.role), Style::default().fg(p.text_dim)),
                ];
                if step.read_only && step.role == "reviewer" {
                    spans.push(Span::styled(" · read-only", Style::default().fg(p.success)));
                } else if step.role == "reviewer" && step.repair {
                    spans.push(Span::styled(" · repairs", Style::default().fg(p.warning)));
                    if let Some(target) = step.repairs.as_deref() {
                        spans.push(Span::styled(
                            format!(" {target}"),
                            Style::default().fg(p.warning),
                        ));
                    }
                }
                lines.push(Line::from(spans));
                if let Some(task) = step
                    .task
                    .lines()
                    .next()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                {
                    lines.push(Line::from(vec![
                        Span::styled("▎       ", Style::default().fg(p.muted)),
                        Span::styled(truncate_single_line(task, 110), Style::default().fg(p.text)),
                    ]));
                }
                if !step.depends_on.is_empty() {
                    lines.push(Line::from(vec![
                        Span::styled("▎       ", Style::default().fg(p.muted)),
                        Span::styled(
                            format!("after {}", step.depends_on.join(", ")),
                            Style::default().fg(p.muted),
                        ),
                    ]));
                }
            }
            let footer = match state {
                PlanCardState::Proposed => {
                    "▎   [a] accept   [p] plan pane   [e] edit in $EDITOR   [r] refuse"
                }
                PlanCardState::Accepted => "▎   accepted · see the plan result below",
                PlanCardState::Refused => "▎   refused · nothing was dispatched",
            };
            lines.push(Line::from(Span::styled(
                footer,
                Style::default().fg(if *state == PlanCardState::Proposed {
                    p.accent
                } else {
                    p.muted
                }),
            )));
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
                    format!("⊘ REFUSED · {reason}"),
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
                    Style::default().fg(bar_color).add_modifier(Modifier::BOLD),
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
                    line.to_owned(),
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
            thought,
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
            render_thought_block(lines, thought.as_deref(), p, expand_tools);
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
                Markdown {
                    palette: p,
                    width,
                    details: expand_tools,
                }
                .render(lines, text);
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
                        "↑ full .jsonl replayed above · ↓ sealed handoff carries recent turns"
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
                            Style::default().fg(p.text_dim).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(wire_summary.clone(), Style::default().fg(p.text)),
                    ]));
                    lines.push(Line::from(vec![
                        Span::styled("▎ ", Style::default().fg(p.muted)),
                        Span::styled(
                            "Ctrl+T",
                            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            " toggle Agent Context view · ",
                            Style::default().fg(p.muted),
                        ),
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
                        lines.push(Line::from(Span::styled("▎ ", Style::default().fg(p.muted))));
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
                    lines.push(Line::from(Span::styled("▎ ", Style::default().fg(p.muted))));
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

/// Fit one line into `max_chars` by keeping both ends. Session titles are
/// stored as `first request … latest request`, so a head-only cut threw away
/// the half that tells two sessions apart.
fn elide_middle(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let chars: Vec<char> = raw.chars().collect();
    if chars.len() <= max_chars {
        return chars.into_iter().collect();
    }
    if max_chars <= 2 {
        return "…".chars().take(max_chars).collect();
    }
    let head = max_chars / 2;
    let tail = max_chars - head - 1;
    let head: String = chars[..head].iter().collect();
    let tail: String = chars[chars.len() - tail..].iter().collect();
    format!("{head}…{tail}")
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
        if let Some((_, count)) = counts
            .iter_mut()
            .find(|(name, _)| *name == tool.tool.as_str())
        {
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
fn select_live_tools(tools: &[ToolPill], window: usize) -> (Vec<&ToolPill>, Vec<&ToolPill>) {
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
        format!(
            "  ▸ +{total} earlier {}",
            if total == 1 { "tool" } else { "tools" }
        )
    } else {
        format!("  ▸ {total} {}", if total == 1 { "tool" } else { "tools" })
    };
    let hint = " · Ctrl+O expand";
    let err_part = if errors > 0 {
        format!(
            " · {errors} {}",
            if errors == 1 { "error" } else { "errors" }
        )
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
            Style::default().fg(p.code_fg).add_modifier(Modifier::BOLD),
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

/// A finished turn's reasoning, collapsed to one line by default. `Ctrl+O`
/// (the existing details toggle) expands it in place; the full tail is already
/// kept in the entry, so no disk read is needed.
fn render_thought_block(
    lines: &mut Vec<Line<'static>>,
    thought: Option<&str>,
    p: &TuiPalette,
    expanded: bool,
) {
    let Some(thought) = thought.map(str::trim).filter(|t| !t.is_empty()) else {
        return;
    };
    let chars = thought.chars().count();
    lines.push(Line::from(vec![
        Span::styled("  ▸ ", Style::default().fg(p.muted)),
        Span::styled(
            "thinking",
            Style::default()
                .fg(p.text_dim)
                .add_modifier(Modifier::ITALIC | Modifier::BOLD),
        ),
        Span::styled(
            format!(" · {}", format_compact_chars(chars)),
            Style::default().fg(p.muted),
        ),
        Span::styled(
            if expanded {
                " · Ctrl+O collapses"
            } else {
                " · Ctrl+O expands"
            },
            Style::default().fg(p.muted),
        ),
    ]));
    if expanded {
        for raw in thought.lines() {
            lines.push(Line::from(vec![
                Span::styled("    ", Style::default()),
                Span::styled(
                    raw.to_string(),
                    Style::default()
                        .fg(p.text_dim)
                        .add_modifier(Modifier::ITALIC),
                ),
            ]));
        }
    }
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
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
        )),
        Line::default(),
    ];

    if let Some(meta) = &state.resumed_meta {
        lines.push(Line::from(Span::styled(
            "RESUMED CONTEXT",
            Style::default()
                .fg(p.accent_alt)
                .add_modifier(Modifier::BOLD),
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
            if fh == FreehandMode::On {
                "on (bash)"
            } else {
                "off"
            },
            p,
        ));
        lines.push(kv_line(
            "receipts",
            if a.receipts == ReceiptsMode::Handle {
                "handle"
            } else {
                "full"
            },
            p,
        ));
        lines.push(kv_line(
            "edg",
            if a.edg == EdgMode::GdrCcs {
                "gdr_ccs"
            } else {
                "off"
            },
            p,
        ));
        lines.push(kv_line(
            "meter",
            if a.budget_meter == BudgetMeterMode::Visible {
                "visible"
            } else {
                "off"
            },
            p,
        ));
    }
    if let Some(g) = snap.grant {
        lines.push(kv_line(
            "fuel cap",
            &format!("{}/{}", state.fuel, g.max_fuel),
            p,
        ));
        lines.push(kv_line("epoch", &g.policy_epoch.to_string(), p));
    }
    lines.push(kv_line(
        "barricade",
        if snap.barricade { "on" } else { "off" },
        p,
    ));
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
                .fg(if snap.workspace_trusted {
                    p.muted
                } else {
                    p.warning
                })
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
                    .add_modifier(if active {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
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
                    .add_modifier(if active {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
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
        let row_bg = if is_selected {
            p.surface
        } else {
            p.surface_alt
        };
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
            spans.push(Span::styled(" ".repeat(pad), Style::default().bg(row_bg)));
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
        let cy = inner
            .y
            .saturating_add(vis_row.min(inner.height.saturating_sub(1)));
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
    } else if let Some(report) = state.report_pane.as_ref() {
        if report.confirm_digest.is_some() {
            Cow::Borrowed(" y confirms the exact payload · n/Esc returns without sending")
        } else if report.comment_confirm.is_some() {
            Cow::Borrowed(" y posts the exact body as a comment · n/Esc cancels")
        } else if report.task.is_some() {
            Cow::Borrowed(" waiting for GitHub · Esc only dismisses the notice")
        } else {
            Cow::Borrowed(
                " [e] edit · Tab field · ↑/↓ scroll · [d] duplicates · [w] export · Ctrl+S submit · Esc cancel",
            )
        }
    } else if auth_key_open {
        Cow::Borrowed(" Type API key · Tab/←/→ provider · Ctrl+V paste · Enter save · Esc cancel")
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
            " Type to fuzzy-find · ←/→ cursor · Tab filter · Ctrl+T subs · ↑/↓ select · Enter resume · Ctrl+C/Esc close",
        )
    } else if state.model_picker.is_some() {
        Cow::Borrowed(
            " Type to fuzzy-find · ←/→ cursor · Tab filter · ↑/↓ select · Enter apply · Ctrl+C/Esc close",
        )
    } else if state.settings_modal.is_some() {
        Cow::Borrowed(" ↑/↓ select · Enter/Space/←/→ change · Ctrl+C/Esc close")
    } else if state.tree_modal.is_some() {
        Cow::Borrowed(
            " Type to filter · ↑/↓ select · Enter rewind+branch · Ctrl+Enter branch only · Ctrl+U clear · Esc close",
        )
    } else if state.is_busy() {
        Cow::Borrowed(
            " Ctrl+S / Alt+Enter force-send · Esc cancel · Alt+A agents · Ctrl+O tools · Ctrl+P models · Ctrl+I xray · PgUp/Dn scroll",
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
        .map(|h| {
            PathBuf::from(h)
                .join(".local")
                .join("share")
                .join("morpheus")
                .join("profiles")
        })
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
fn resolve_profile_state_dir(workspace: &std::path::Path, prefs: &TuiPrefs) -> (String, PathBuf) {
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
    crate::commands::is_builtin_slash_name(slash_cmd)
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
    custom_commands: &[morpheus_runtime::CustomCommand],
) -> Vec<SlashMatch> {
    if !input.starts_with('/') || input.contains(' ') || input[1..].contains('/') {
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
    for command in custom_commands {
        let cmd = format!("/{}", command.name);
        if is_morpheus_command(&cmd) || !cmd.starts_with(input) {
            continue;
        }
        out.push(SlashMatch {
            cmd,
            desc: command.description.clone(),
            harness: Some("morpheus".to_string()),
        });
    }
    for (name, desc) in harness_commands {
        let cmd = format!("/{name}");
        if is_morpheus_command(&cmd)
            || !cmd.starts_with(input)
            || out.iter().any(|existing| existing.cmd == cmd)
        {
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

fn discover_custom_commands(dir: &std::path::Path) -> Vec<morpheus_runtime::CustomCommand> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    morpheus_runtime::custom_commands::discover(
        dir,
        home.as_deref(),
        morpheus_runtime::is_workspace_trusted(dir),
    )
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
                (
                    "goal",
                    "Run until the specified goal is completely finished",
                ),
                ("plan", "Step-by-step planning before execution"),
                ("grill-me", "Align on a plan through interactive Q&A"),
                ("teamwork", "Coordinate a team of autonomous agents"),
                ("learn", "Persist a lesson or behavior for future tasks"),
                ("boost", "Deep thinking and rigorous verification mode"),
                (
                    "schedule",
                    "Run an instruction on a timer or recurring schedule",
                ),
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
                let first_line = read_file_head_utf8(&path, 4096)
                    .and_then(|s| {
                        s.lines()
                            .find(|l| !l.trim().is_empty() && !l.trim().starts_with("---"))
                            .map(|l| {
                                l.trim()
                                    .trim_start_matches('#')
                                    .trim()
                                    .chars()
                                    .take(60)
                                    .collect::<String>()
                            })
                    })
                    .unwrap_or_else(|| format!("{harness} custom command"));
                push_unique(stem.to_string(), first_line);
            }
        }
    }
    cmds
}

fn read_file_head_utf8(path: &Path, max_bytes: usize) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity(max_bytes.min(4096));
    file.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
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
    Model,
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
        HarnessFailure::Model => format!(
            "model issue on {harness} · press Ctrl+P to choose a model this harness offers, or run /model <id>; the current selection was rejected"
        ),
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
        || (footer_failed
            && (lower.contains("429") || lower.contains("quota") || lower.contains("overloaded")));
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
        || (footer_failed
            && (lower.contains("401")
                || lower.contains("unauthorized")
                || lower.contains("please login")));
    if is_auth {
        return Some(HarnessFailure::Auth);
    }
    // A rejected model id is actionable: pick one the harness offers. This
    // must come last so a quota message mentioning a model stays quota.
    let is_model = lower.contains("unknown model")
        || lower.contains("model not found")
        || lower.contains("invalid model")
        || lower.contains("unsupported model")
        || lower.contains("no such model")
        || lower.contains("model does not exist")
        || lower.contains("model_not_found")
        || lower.contains("unknown_model")
        || lower.contains("invalid_model");
    if is_model {
        return Some(HarnessFailure::Model);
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

/// Compact context meter: `ctx 19.0k/128.0k`, or `ctx 19.0k` when the harness
/// does not report a window. Never invents a denominator.
fn format_context_usage(usage: &ContextUsage) -> String {
    fn short(tokens: u64) -> String {
        if tokens >= 1000 {
            format!("{:.1}k", tokens as f64 / 1000.0)
        } else {
            tokens.to_string()
        }
    }
    match usage.window_tokens.filter(|window| *window > 0) {
        Some(window) => format!("ctx {}/{}", short(usage.used_tokens()), short(window)),
        None => format!("ctx {}", short(usage.used_tokens())),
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
        "orchestrator" => {
            "read-only supervisor · delegates to implementer/reviewer (Ctrl+G or /team to edit)"
        }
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
        SessionSource::Qwen => Some("qwen-code"),
        SessionSource::Agy | SessionSource::Reasonix => Some(source.prefix()),
        SessionSource::MorpheusTab => None,
    }
}

/// True when changing the model on `harness` forces a new substrate process,
/// dropping the live conversation with it.
///
/// ACP sessions bind the model at spawn (reasonix even takes it as a process
/// argument), and the codex app-server keys its warm session on the model.
/// CLI harnesses resume their own session under a new `--model`, so a model
/// switch there costs no context and must not queue a handoff.
fn harness_restarts_on_model_change(harness: &str) -> bool {
    is_acp_harness(harness) || harness == "codex"
}

/// Rough in-memory size of one entry's owned text, used for transcript bounds.
fn entry_size(entry: &EntryKind) -> usize {
    match entry {
        EntryKind::User { text, expanded } => text.len() + expanded.as_deref().map_or(0, str::len),
        EntryKind::Assistant {
            harness,
            text,
            tools,
            footer,
            thought,
        } => {
            harness.len()
                + text.len()
                + footer.len()
                + thought.as_deref().map_or(0, str::len)
                + tools
                    .iter()
                    .map(|tool| tool.tool.len() + tool.summary.len())
                    .sum::<usize>()
        }
        EntryKind::Plan { plan, .. } => {
            plan.goal.len()
                + plan
                    .steps
                    .iter()
                    .map(|step| {
                        step.id.len()
                            + step.role.len()
                            + step.task.len()
                            + step.depends_on.iter().map(String::len).sum::<usize>()
                    })
                    .sum::<usize>()
        }
        EntryKind::Refusal {
            reason,
            detail,
            hint,
            ..
        } => reason.len() + detail.len() + hint.len(),
        EntryKind::System { title, body, .. } => title.len() + body.len(),
        EntryKind::ReplayedUser { text, .. } => text.len(),
        EntryKind::ReplayedAssistant {
            harness,
            text,
            tools,
            footer,
            thought,
        } => {
            harness.len()
                + text.len()
                + footer.len()
                + thought.as_deref().map_or(0, str::len)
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
    let messages: Vec<HandoffMessage> = entries
        .iter()
        .filter_map(|entry| match entry {
            EntryKind::User { text, expanded } => Some(HandoffMessage::new(
                "user",
                expanded.as_deref().unwrap_or(text),
            )),
            EntryKind::Assistant { harness, text, .. } => {
                Some(HandoffMessage::new(format!("assistant ({harness})"), text))
            }
            EntryKind::ReplayedUser { text, .. } => Some(HandoffMessage::new("user", text)),
            EntryKind::ReplayedAssistant { harness, text, .. } => {
                Some(HandoffMessage::new(format!("assistant ({harness})"), text))
            }
            _ => None,
        })
        .filter(|message| !message.text.trim().is_empty())
        .collect();
    // The packet decides how much travels on the wire; do not trim here, or
    // the older turns never reach its reference document.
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
            EntryKind::User { text, expanded } => {
                blocks.push(format!(
                    "USER:\n{}",
                    expanded.as_deref().unwrap_or(text).trim()
                ));
            }
            EntryKind::ReplayedUser { text, .. } => {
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
    matches!(
        harness,
        "morpheus" | "builtin" | "pi" | "claude" | "codex" | "opencode" | "agy"
    )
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
        if let Some(s) = val
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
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

pub(crate) fn monitor_cli_line(
    normalizer: &mut theme::StreamNormalizer,
    line: &str,
    mut emit: impl FnMut(DispatchEvent),
) {
    let text = if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
        for event in extract_cli_live_events_val(&value) {
            let (tool, summary, is_error) = match event {
                WorkerMsg::ToolStart { tool, summary } => (tool, summary, None),
                WorkerMsg::ToolEnd { tool, is_error } => (tool, String::new(), Some(is_error)),
                _ => continue,
            };
            emit(DispatchEvent::Tool {
                id: String::new(),
                tool,
                summary,
                is_error,
            });
        }
        normalizer.push_value(&value)
    } else {
        normalizer.push_plain_line(line)
    };
    if let Some(text) = text {
        emit(DispatchEvent::Text {
            id: String::new(),
            text,
        });
    }
}

fn extract_cli_live_events_val(val: &serde_json::Value) -> Vec<WorkerMsg> {
    let mut out = Vec::new();
    let kind = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match kind {
        "thinking" | "reasoning" => {
            if let Some(t) = val
                .get("text")
                .or_else(|| val.get("delta"))
                .and_then(|v| v.as_str())
            {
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
                    let cmd = item
                        .get("command")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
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
                            if delta.get("type").and_then(|v| v.as_str()) == Some("thinking_delta")
                            {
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

fn suspend_terminal<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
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

fn run_foreground_command<B: ratatui::backend::Backend>(
    terminal: &mut Terminal<B>,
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
                status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".into())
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
            Some((
                "pi".into(),
                vec!["auth".into(), "login".into(), prov.into()],
            ))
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
            let detail = if detail.is_empty() {
                out_txt.trim()
            } else {
                detail
            };
            let snippet = truncate_single_line(detail, 90);
            (
                false,
                if snippet.is_empty() {
                    format!(
                        "`{program} {}` exited with {:?}",
                        args.join(" "),
                        out.status.code()
                    )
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

fn export_transcript_markdown(
    tab: &str,
    harness: &str,
    model: &str,
    entries: &[EntryKind],
) -> String {
    let mut out = format!(
        "# Morpheus Session: {tab}\n\n- Harness: `{harness}`\n- Model: `{model}`\n\n---\n\n"
    );
    for entry in entries {
        match entry {
            EntryKind::User { text, expanded } => {
                out.push_str("## User\n\n");
                out.push_str(expanded.as_deref().unwrap_or(text).trim());
                out.push_str("\n\n");
            }
            EntryKind::Assistant {
                harness,
                text,
                footer,
                ..
            } => {
                out.push_str(&format!("## Assistant (`{harness}`)\n\n"));
                out.push_str(text.trim());
                out.push_str(&format!("\n\n_{footer}_\n\n"));
            }
            EntryKind::Refusal { reason, detail, .. } => {
                out.push_str(&format!("> **Refused (`{reason}`):** {detail}\n\n"));
            }
            EntryKind::Plan { plan, state } => {
                let label = match state {
                    PlanCardState::Proposed => "proposed",
                    PlanCardState::Accepted => "accepted",
                    PlanCardState::Refused => "refused",
                };
                out.push_str(&format!("## Plan ({label})\n\n**Goal:** {}\n\n", plan.goal));
                for step in &plan.steps {
                    out.push_str(&format!(
                        "- `{}` · {} — {}\n",
                        step.id, step.role, step.task
                    ));
                }
                out.push('\n');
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
            EntryKind::User { text, expanded } => {
                let body = expanded.as_deref().unwrap_or(text);
                turns += 1;
                before_chars += body.len();
                let one_line: String = body
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(240)
                    .collect();
                bullets.push(format!("- USER: {one_line}"));
            }
            EntryKind::ReplayedUser { text, .. } => {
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
            EntryKind::Assistant { text, .. } | EntryKind::ReplayedAssistant { text, .. } => {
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
            EntryKind::User { text, .. } => rows.push(TreeRow::Turn {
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
                EntryKind::User { text, .. } | EntryKind::ReplayedUser { text, .. } => {
                    Some(tree_preview(text, 72))
                }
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
                    if ctrl {
                        // Explicit escape hatch: conversation-only branch.
                        branch_tree_at(state, *entry_idx);
                    } else {
                        // Rewind files first; refuse rather than desync them.
                        match state.restore_files_for_entry(*entry_idx) {
                            Ok(()) => branch_tree_at(state, *entry_idx),
                            Err(error) => state.push_system(
                                "tree",
                                format!("{error} · Ctrl+Enter branches transcript-only"),
                                SystemTone::Warning,
                            ),
                        }
                    }
                }
                TreeRow::Branch { branch_idx, .. } => {
                    switch_tree_branch(state, *branch_idx);
                }
            }
        }
        _ => {}
    }
}

/// The exact label `create_checkpoint` stores for a prompt. Delegates to the
/// runtime so the mapping can never drift from what git_safety writes.
fn checkpoint_label_for_prompt(prompt: &str) -> String {
    morpheus_runtime::checkpoint_label(prompt)
}

/// Newest live user entry whose stored label equals `label`.
fn prompt_entry_for_label(entries: &[EntryKind], label: &str) -> Option<usize> {
    entries.iter().rposition(|entry| match entry {
        EntryKind::User { text, .. } => checkpoint_label_for_prompt(text) == label,
        _ => false,
    })
}

/// The user turn that owns `entry_idx` (itself, or the nearest user turn before
/// an assistant/tool row).
fn user_entry_for_tree_index(entries: &[EntryKind], entry_idx: usize) -> Option<usize> {
    if entry_idx >= entries.len() {
        return None;
    }
    if matches!(entries[entry_idx], EntryKind::User { .. }) {
        return Some(entry_idx);
    }
    (0..entry_idx)
        .rev()
        .find(|index| matches!(entries[*index], EntryKind::User { .. }))
}

#[cfg(test)]
mod rewind_label_tests {
    use super::EntryKind;
    use super::{checkpoint_label_for_prompt, prompt_entry_for_label, user_entry_for_tree_index};

    fn user(text: &str) -> EntryKind {
        EntryKind::User {
            text: text.to_string(),
            expanded: None,
        }
    }

    #[test]
    fn checkpoint_labels_are_the_same_transformation_git_safety_uses() {
        assert_eq!(checkpoint_label_for_prompt("fix it\nmore detail"), "fix it");
        assert_eq!(checkpoint_label_for_prompt("   "), "morpheus checkpoint");
        let long = "x".repeat(100);
        assert_eq!(checkpoint_label_for_prompt(&long).chars().count(), 72);
    }

    #[test]
    fn prompt_lookup_prefers_the_newest_matching_turn() {
        let entries = vec![user("same"), user("other"), user("same")];
        assert_eq!(prompt_entry_for_label(&entries, "same"), Some(2));
        assert_eq!(prompt_entry_for_label(&entries, "missing"), None);
    }

    #[test]
    fn tree_rows_map_back_to_their_owning_user_turn() {
        let entries = vec![user("first"), user("second")];
        assert_eq!(user_entry_for_tree_index(&entries, 0), Some(0));
        assert_eq!(user_entry_for_tree_index(&entries, 1), Some(1));
        assert_eq!(user_entry_for_tree_index(&entries, 9), None);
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
    let modal_w = ((area.width as f32 * 0.72) as u16)
        .clamp(48, 92)
        .min(area.width);
    let modal_h = ((area.height as f32 * 0.68) as u16)
        .clamp(12, 26)
        .min(area.height);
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
                "   ↑/↓ · PgUp/PgDn · Enter rewind+branch · Ctrl+Enter branch only · Esc close",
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
                    tab,
                    turns,
                    preview,
                    ..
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
            let idx = state
                .settings_modal
                .as_ref()
                .map(|m| m.selected)
                .unwrap_or(0);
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
                        let pos = available
                            .iter()
                            .position(|&h| h == state.harness)
                            .unwrap_or(0);
                        let next = available[(pos + 1) % available.len()];
                        if let Ok(spec) = adapter_for(next) {
                            state.harness = spec.name.to_string();
                            state.adapter_tier = spec.tier;
                            if let Some(m) = default_model_for_harness(spec.name) {
                                state.model = m.id;
                                state.model_tier = m.tier;
                                state.model_auto = true;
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
                        let pos = themes
                            .iter()
                            .position(|t| t == &state.palette.name)
                            .unwrap_or(0);
                        let next = &themes[(pos + 1) % themes.len()];
                        if let Ok(pal) = TuiPalette::resolve(&state.dir, Some(next)) {
                            state.palette = pal;
                            state.agents_pane.invalidate_render_caches();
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
    let title = truncate_single_line(&modal.request.title, inner.width.saturating_sub(2) as usize);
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
                    .add_modifier(if selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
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
    lines.push(Line::from(Span::styled(hint, Style::default().fg(p.muted))));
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
    let modal_w = ((area.width as f32 * 0.62) as u16)
        .clamp(48, 76)
        .min(area.width);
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
        (
            "Harness",
            format!(
                "{} ({})",
                state.harness,
                execution_mode_label(&state.harness)
            ),
        ),
        ("Role", state.role.clone()),
        (
            "Orchestrator team",
            state.orchestrator_team.settings_summary(),
        ),
        (
            "Thinking effort",
            state.thinking_level.clone().unwrap_or_else(|| "off".into()),
        ),
        ("Naked mode", naked_val.into()),
        (
            "Freehand mode",
            if state.effective_freehand() == FreehandMode::On {
                "on (bash-only)".into()
            } else {
                "off".into()
            },
        ),
        (
            "Model tier",
            theme::model_tier_label(state.model_tier).into(),
        ),
        ("Theme", state.palette.name.clone()),
        (
            "Dry-run preview",
            if state.dry_run {
                "on".into()
            } else {
                "off".into()
            },
        ),
        (
            "Inspector drawer",
            if state.show_inspector {
                "on".into()
            } else {
                "off".into()
            },
        ),
        (
            "Smart hints",
            if state.show_hints {
                "on".into()
            } else {
                "off".into()
            },
        ),
        (
            "Quota auto-failover",
            if state.auto_failover {
                "on".into()
            } else {
                "off".into()
            },
        ),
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
                    .add_modifier(if is_sel {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(val.clone(), Style::default().fg(p.accent_alt).bg(row_bg)),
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

/// Test-only capture of the last dragged selection. The release handler still
/// goes through the real clipboard code; this records what it handed over so a
/// TestBackend drag can be asserted end to end.
#[cfg(test)]
mod test_hooks {
    use std::cell::RefCell;

    thread_local! {
        static LAST_COPY: RefCell<Option<String>> = const { RefCell::new(None) };
    }

    pub(super) fn record_copy(text: &str) {
        LAST_COPY.with(|slot| *slot.borrow_mut() = Some(text.to_owned()));
    }

    pub(super) fn take_copy() -> Option<String> {
        LAST_COPY.with(|slot| slot.borrow_mut().take())
    }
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
    let idx = state.auth_modal.as_ref().map(|m| m.selected).unwrap_or(0);
    let Some(entry) = state.auth_hub.entries.get(idx).cloned() else {
        return;
    };
    if !entry.installed && entry.harness != "morpheus" {
        if let Some(m) = state.auth_modal.as_mut() {
            m.status_line = Some((format!("{} is not installed in PATH", entry.harness), false));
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
                    p.env_idx =
                        (p.env_idx + MORPHEUS_API_KEY_ENVS.len() - 1) % MORPHEUS_API_KEY_ENVS.len();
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
                        state.bump_auth_epoch("morpheus");
                        state.auth_hub.mark_bumped_for_probe("morpheus");
                        state.auth_hub.probe_one(
                            "morpheus",
                            state.provider.clone(),
                            state.dir.clone(),
                        );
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

fn draw_auth_login_subview(frame: &mut Frame, area: Rect, state: &mut TuiState, p: &TuiPalette) {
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
            .map(|u| {
                format!(
                    " · {}",
                    truncate_single_line(u, chunks[1].width.saturating_sub(28) as usize)
                )
            })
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
        actions.push((
            " [Ctrl+O] Open Browser ",
            AuthAction::OpenLoginUrl,
            true,
            p.accent,
        ));
        actions.push((
            " [Ctrl+Y] Copy URL ",
            AuthAction::CopyLoginUrl,
            true,
            p.accent_alt,
        ));
    }
    if last_code.is_some() {
        actions.push((
            " [Ctrl+K] Copy Code ",
            AuthAction::CopyDeviceCode,
            true,
            p.success,
        ));
    }
    actions.push((
        " [Esc] Cancel Login ",
        AuthAction::CancelLogin,
        true,
        p.warning,
    ));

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

fn draw_api_key_subview(frame: &mut Frame, area: Rect, state: &mut TuiState, p: &TuiPalette) {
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
            Span::styled(
                "· Tab cycles provider",
                Style::default().fg(p.muted).bg(p.surface),
            ),
        ]),
        Line::default(),
        Line::from(prov_spans),
        Line::from(vec![
            Span::styled(
                format!("  env var:  {env_key} "),
                Style::default().fg(p.text_dim).bg(p.surface),
            ),
            Span::styled(
                if already_set {
                    "(currently set)"
                } else {
                    "(not set)"
                },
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
                    .fg(if prompt.value.is_empty() {
                        p.muted
                    } else {
                        p.text
                    })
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

fn draw_auth_modal(frame: &mut Frame, area: Rect, state: &mut TuiState, p: &TuiPalette) {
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
            Constraint::Length(1),                                   // header
            Constraint::Length(1),                                   // spacer
            Constraint::Length(state.auth_hub.entries.len() as u16), // harness rows
            Constraint::Length(1),                                   // spacer
            Constraint::Length(2), // selected harness detail / quota / pi provider
            Constraint::Length(1), // action bar (clickable)
            Constraint::Min(1),    // status / busy feedback
        ])
        .split(inner);

    let spin = SPINNER_FRAMES
        [((state.started_at.elapsed().as_millis() / 80) as usize) % SPINNER_FRAMES.len()];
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
                    .fg(if is_sel || is_active {
                        p.accent
                    } else {
                        p.muted
                    })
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
                Span::styled(
                    "  target provider: ",
                    Style::default().fg(p.muted).bg(p.surface),
                ),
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
                    qspans.push(Span::styled(
                        " · ",
                        Style::default().fg(p.muted).bg(p.surface),
                    ));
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
        (
            " [s] Switch Account ",
            AuthAction::SwitchAccount,
            can_switch,
            p.accent,
        ),
        (
            " [Enter] Use ",
            AuthAction::UseHarness,
            can_use,
            p.accent_alt,
        ),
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
            Span::styled(
                format!("{spin} "),
                Style::default().fg(p.accent).bg(p.surface),
            ),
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
                    picker.delete_word_back();
                }
                return;
            }
            KeyCode::Char('u') => {
                if let Some(picker) = state.resume_picker.as_mut() {
                    picker.kill_to_start();
                }
                return;
            }
            KeyCode::Char('t') => {
                if let Some(picker) = state.resume_picker.as_mut() {
                    picker.toggle_children();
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
                picker.backspace();
            }
        }
        KeyCode::Delete => {
            if let Some(picker) = state.resume_picker.as_mut() {
                picker.delete_forward();
            }
        }
        KeyCode::Enter => {
            let chosen = state.resume_picker.as_mut().and_then(|picker| {
                picker
                    .row_at(&state.session_index, picker.selected)
                    .cloned()
            });
            state.resume_picker = None;
            if let Some(session) = chosen {
                state.apply_resume_session(session);
            }
        }
        KeyCode::Char(c) if !ctrl => {
            if let Some(picker) = state.resume_picker.as_mut() {
                picker.insert_char(c);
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
    frame.render_widget(
        Block::default().style(Style::default().bg(p.surface)),
        modal,
    );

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

    picker.filtered_indices_cached(&index.sessions, index.version);
    let hidden_children = if picker.children_visible {
        0
    } else {
        index
            .sessions
            .iter()
            .filter(|session| session.is_child)
            .count()
    };
    let count_badge = if index.scanning {
        format!("({} · scanning…)", index.sessions.len())
    } else if picker.deep_incomplete {
        format!("({} · partial search)", index.sessions.len())
    } else if hidden_children > 0 {
        format!("({} · {hidden_children} sub hidden)", index.sessions.len())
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

    let deep_running = picker.deep_search_running();
    let item_indices = &picker.cached_indices;
    let mut rows: Vec<Line<'static>> = Vec::new();
    if item_indices.is_empty() && index.scanning {
        let spin = SPINNER_FRAMES[spin_tick % SPINNER_FRAMES.len()];
        rows.push(Line::from(Span::styled(
            format!("  {spin} scanning Morpheus tabs & foreign sessions..."),
            Style::default().fg(p.accent).bg(p.surface),
        )));
    } else if item_indices.is_empty() && deep_running {
        let spin = SPINNER_FRAMES[spin_tick % SPINNER_FRAMES.len()];
        rows.push(Line::from(Span::styled(
            format!("  {spin} reading conversation contents..."),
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
            let source_color = if item.is_child {
                p.muted
            } else {
                match item.source {
                    SessionSource::MorpheusTab => p.accent,
                    SessionSource::Agy => p.accent,
                    SessionSource::Claude => p.warning,
                    SessionSource::Pi => p.success,
                    SessionSource::Codex => p.accent_alt,
                    SessionSource::Reasonix => p.code_fg,
                    SessionSource::Qwen => p.code_fg,
                }
            };
            let label = if item.is_child {
                format!("[sub] {}", item.full_label())
            } else {
                item.full_label()
            };
            let short_label = if label.chars().count() > 28 {
                let mut s: String = label.chars().take(27).collect();
                s.push('…');
                s
            } else {
                label
            };
            let title_budget = (inner.width as usize).saturating_sub(36);
            let mut title_clean = item.title.replace(['\n', '\r'], " ");
            if let Some(lineage) = item.lineage.as_deref() {
                title_clean = format!("{} · {title_clean}", commands::lineage_label(lineage));
            }
            let short_title = elide_middle(&title_clean, title_budget);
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
                        .add_modifier(if is_sel {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
                Span::styled(
                    format!(" {}", short_title),
                    Style::default()
                        .fg(if is_sel {
                            p.text
                        } else if item.is_child {
                            p.muted
                        } else {
                            p.text_dim
                        })
                        .bg(row_bg),
                ),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(rows), chunks[3]);

    let safe_cursor = picker.cursor.min(picker.query.len());
    let cursor_cols = str_display_width(&picker.query[..safe_cursor]) as u16;
    let cx = chunks[1].x.saturating_add(2).saturating_add(cursor_cols);
    frame.set_cursor_position((
        cx.min(chunks[1].x + chunks[1].width.saturating_sub(1)),
        chunks[1].y,
    ));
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
            state.persist_team();
            state.save_prefs();
            if let Some(m) = state.team_modal.as_mut() {
                m.status_line = Some((format!("{} -> {label} (current)", slot.name()), true));
            }
        }
        TeamAction::ClearSlot => {
            state.orchestrator_team.set(slot, None);
            state.persist_team();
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
                truncate_single_line(
                    &format!("{}/{}", state.harness, state.model),
                    per_slot_budget,
                ),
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
                .add_modifier(if is_set {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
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

fn draw_team_modal(frame: &mut Frame, area: Rect, state: &mut TuiState, p: &TuiPalette) {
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
                    .fg(if state.role == "orchestrator" {
                        p.bg
                    } else {
                        p.text_dim
                    })
                    .bg(if state.role == "orchestrator" {
                        role_badge.1
                    } else {
                        p.surface_alt
                    })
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
            None => (
                "(unset · click or press Enter to pick)".to_string(),
                p.muted,
            ),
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
                    .add_modifier(if is_sel {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(
                truncate_single_line(&val_text, chunks[3].width.saturating_sub(17) as usize),
                Style::default()
                    .fg(val_color)
                    .bg(row_bg)
                    .add_modifier(if binding.is_some() {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
        ]));
        rows.push(Line::from(vec![
            Span::styled("  ", Style::default().bg(row_bg)),
            Span::styled(
                truncate_single_line(
                    slot.description(),
                    chunks[3].width.saturating_sub(3) as usize,
                ),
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
        (
            " [Enter] Pick Model ",
            TeamAction::PickModel,
            true,
            p.accent,
        ),
        (
            " [c] Use Current ",
            TeamAction::UseCurrent,
            true,
            p.accent_alt,
        ),
        (" [x] Clear ", TeamAction::ClearSlot, can_clear, p.warning),
        (
            activate_label,
            TeamAction::ActivateOrchestrator,
            true,
            p.success,
        ),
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
                    base_url: m.base_url.clone(),
                    api_key_env: m.api_key_env.clone(),
                    is_default: m.is_default,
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

fn plan_focus_style(focused: bool, p: &TuiPalette) -> Style {
    if focused {
        Style::default()
            .fg(p.text)
            .bg(p.surface_alt)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(p.text_dim).bg(p.surface)
    }
}

fn plan_field_line(label: &str, value: &str, focused: bool, p: &TuiPalette) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            if focused { "▸ " } else { "  " },
            Style::default()
                .fg(if focused { p.accent } else { p.muted })
                .bg(if focused { p.surface_alt } else { p.surface }),
        ),
        Span::styled(
            format!("{label:<13}"),
            plan_focus_style(focused, p).fg(if focused { p.accent } else { p.muted }),
        ),
        Span::styled(value.to_string(), plan_focus_style(focused, p)),
    ])
}

/// Render a multiline inline editor with a cursor that follows the text.
fn render_inline_editor(
    frame: &mut Frame,
    area: Rect,
    editor: &InlineEditor,
    label: &str,
    p: &TuiPalette,
) {
    if area.height == 0 || area.width < 4 {
        return;
    }
    let header = Line::from(vec![
        Span::styled("▏ ", Style::default().fg(p.accent).bg(p.surface)),
        Span::styled(
            format!("editing {label}"),
            Style::default()
                .fg(p.accent)
                .bg(p.surface)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            " · Enter save · Alt+Enter newline · Esc cancel",
            Style::default().fg(p.muted).bg(p.surface),
        ),
    ]);
    frame.render_widget(Paragraph::new(header), Rect { height: 1, ..area });

    let text = editor.text();
    let text_area = Rect {
        y: area.y.saturating_add(1),
        height: area.height.saturating_sub(1),
        ..area
    };
    if text_area.height == 0 {
        return;
    }
    let width = text_area.width.saturating_sub(2).max(1) as usize;
    let visual = layout_input(&text, width);
    let (cursor_row, cursor_col) = cursor_to_visual(&visual, &text, editor.cursor_byte());
    let visible = text_area.height as usize;
    let scroll = cursor_row.saturating_sub(visible.saturating_sub(1));
    let lines: Vec<Line<'static>> = visual
        .iter()
        .skip(scroll)
        .take(visible)
        .map(|line| {
            Line::from(vec![
                Span::styled("▎ ", Style::default().fg(p.accent).bg(p.surface)),
                Span::styled(line.text.clone(), Style::default().fg(p.text).bg(p.surface)),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), text_area);
    let cx = text_area
        .x
        .saturating_add(2)
        .saturating_add(cursor_col as u16)
        .min(text_area.x + text_area.width.saturating_sub(1));
    let cy = text_area
        .y
        .saturating_add(cursor_row.saturating_sub(scroll) as u16)
        .min(text_area.y + text_area.height.saturating_sub(1));
    frame.set_cursor_position((cx, cy));
}

fn draw_report_pane(frame: &mut Frame, area: Rect, state: &mut TuiState, p: &TuiPalette) {
    let modal_w = area.width.saturating_sub(6).clamp(72, 144).min(area.width);
    let modal_h = area.height.saturating_sub(4).clamp(18, 42).min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(modal_w) / 2,
        y: area.y + area.height.saturating_sub(modal_h) / 2,
        width: modal_w,
        height: modal_h,
    };
    state.hit_map.modal_rect = Some(rect);
    let Some(pane) = state.report_pane.as_ref() else {
        return;
    };
    frame.render_widget(Clear, rect);
    frame.render_widget(Block::default().style(Style::default().bg(p.surface)), rect);
    let inner = Rect {
        x: rect.x.saturating_add(2),
        y: rect.y.saturating_add(1),
        width: rect.width.saturating_sub(4),
        height: rect.height.saturating_sub(2),
    };
    if inner.width < 40 || inner.height < 10 {
        return;
    }

    let duplicate_rows = pane.duplicates.len().min(3) as u16;
    let confirm_rows =
        u16::from(pane.confirm_digest.is_some() || pane.comment_confirm.is_some()) * 2;
    let editor_rows = if pane.editor.is_some() { 5 } else { 0 };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // header
            Constraint::Length(1), // target + visibility
            Constraint::Length(1), // auth
            Constraint::Length(1), // title
            Constraint::Min(4),    // body
            Constraint::Length(duplicate_rows),
            Constraint::Length(editor_rows),
            Constraint::Length(confirm_rows),
            Constraint::Length(1), // status
            Constraint::Length(1), // footer
        ])
        .split(inner);

    let header = Line::from(vec![
        Span::styled(
            "◆ report issue ",
            Style::default()
                .fg(p.accent)
                .bg(p.surface)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "/{} · fingerprint sha256:{} ",
                pane.kind.as_str(),
                pane.fingerprint.get(..12).unwrap_or(&pane.fingerprint)
            ),
            Style::default().fg(p.muted).bg(p.surface),
        ),
        Span::styled(
            "· nothing is sent until you confirm",
            Style::default().fg(p.warning).bg(p.surface),
        ),
    ]);
    frame.render_widget(Paragraph::new(header), chunks[0]);

    let visibility = pane.target.visibility;
    let vis_color = if visibility.is_public_warning() {
        p.warning
    } else {
        p.success
    };
    let visibility_line = Line::from(vec![
        Span::styled("target  ", Style::default().fg(p.muted).bg(p.surface)),
        Span::styled(
            pane.target.repo.clone(),
            Style::default()
                .fg(p.text)
                .bg(p.surface)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("  ·  ", Style::default().fg(p.muted).bg(p.surface)),
        Span::styled(
            visibility.label().to_ascii_uppercase(),
            Style::default()
                .fg(vis_color)
                .bg(p.surface)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            if visibility == issues::RepoVisibility::Private {
                "  private repository"
            } else if visibility == issues::RepoVisibility::Unknown {
                "  unverified; treat as public"
            } else {
                "  ⚠ anyone can read this report"
            },
            Style::default().fg(vis_color).bg(p.surface),
        ),
    ]);
    frame.render_widget(Paragraph::new(visibility_line), chunks[1]);

    let auth_text = if pane.auth.available {
        format!("auth    {} · ready", pane.auth.display())
    } else {
        format!("auth    {} · export offline with [w]", pane.auth.display())
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            truncate_single_line(&auth_text, chunks[2].width as usize),
            Style::default()
                .fg(if pane.auth.available {
                    p.text_dim
                } else {
                    p.warning
                })
                .bg(p.surface),
        ))),
        chunks[2],
    );

    let title_focused = pane.focus == ReportFocus::Title && pane.editor.is_none();
    let title_line = Line::from(vec![
        Span::styled("title   ", Style::default().fg(p.muted).bg(p.surface)),
        Span::styled(
            truncate_single_line(&pane.title, chunks[3].width.saturating_sub(10) as usize),
            Style::default()
                .fg(if title_focused { p.accent } else { p.text })
                .bg(if title_focused {
                    p.surface_alt
                } else {
                    p.surface
                })
                .add_modifier(if title_focused {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        ),
        Span::styled(
            if title_focused { "  ‹editing›" } else { "" },
            Style::default().fg(p.accent).bg(p.surface),
        ),
    ]);
    frame.render_widget(Paragraph::new(title_line), chunks[3]);

    // The body is shown exactly as it will be submitted. Remote/duplicate
    // content never enters this area; it is the locally rendered report.
    let body_lines: Vec<Line<'static>> = pane
        .body
        .lines()
        .map(|line| {
            Line::from(Span::styled(
                line.to_string(),
                Style::default().fg(p.text).bg(p.surface),
            ))
        })
        .collect();
    let body_focused = pane.focus == ReportFocus::Body && pane.editor.is_none();
    let body_area = chunks[4];
    let scroll = pane.scroll.min(u16::MAX as usize) as u16;
    frame.render_widget(
        Paragraph::new(body_lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0))
            .style(if body_focused {
                Style::default().bg(p.surface_alt)
            } else {
                Style::default().bg(p.surface)
            }),
        body_area,
    );

    let mut duplicate_lines: Vec<Line<'static>> = Vec::new();
    for (index, duplicate) in pane.duplicates.iter().take(3).enumerate() {
        let selected = index == pane.duplicate_selection.min(pane.duplicates.len() - 1);
        // Remote issue content is untrusted data: collapse it to one sanitized
        // line and never interpret Markdown or commands inside it.
        let title = truncate_single_line(
            &diagnostics::sanitize_text(&duplicate.title),
            chunks[5].width.saturating_sub(24) as usize,
        );
        let state_label = diagnostics::sanitize_text(&duplicate.state);
        duplicate_lines.push(Line::from(vec![
            Span::styled(
                if selected { "▸ " } else { "  " },
                Style::default().fg(p.accent).bg(p.surface),
            ),
            Span::styled(
                format!("#{} [{}] ", duplicate.number, state_label),
                Style::default().fg(p.muted).bg(p.surface),
            ),
            Span::styled(title, Style::default().fg(p.text_dim).bg(p.surface)),
        ]));
    }
    frame.render_widget(Paragraph::new(duplicate_lines), chunks[5]);

    if let Some((focus, editor)) = pane.editor.as_ref() {
        render_inline_editor(frame, chunks[6], editor, focus.label(), p);
    }

    if let Some(approved) = pane.confirm_digest.as_ref() {
        let short = approved.get(..12).unwrap_or(approved);
        let lines = vec![
            Line::from(vec![
                Span::styled(
                    "⚠ SUBMIT  ",
                    Style::default()
                        .fg(p.bg)
                        .bg(p.warning)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(
                        "{} ({}) · exact payload sha256:{short}",
                        pane.target.repo,
                        visibility.label()
                    ),
                    Style::default().fg(p.text).bg(p.surface_alt),
                ),
            ]),
            Line::from(Span::styled(
                "Press y to create this issue · n or Esc returns without sending",
                Style::default()
                    .fg(p.warning)
                    .bg(p.surface_alt)
                    .add_modifier(Modifier::BOLD),
            )),
        ];
        frame.render_widget(Paragraph::new(lines), chunks[7]);
    } else if let Some(number) = pane.comment_confirm {
        let lines = vec![
            Line::from(vec![
                Span::styled(
                    "⚠ COMMENT ",
                    Style::default()
                        .fg(p.bg)
                        .bg(p.warning)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("issue #{number} · the exact body above will be posted"),
                    Style::default().fg(p.text).bg(p.surface_alt),
                ),
            ]),
            Line::from(Span::styled(
                "Press y to comment · n or Esc cancels",
                Style::default()
                    .fg(p.warning)
                    .bg(p.surface_alt)
                    .add_modifier(Modifier::BOLD),
            )),
        ];
        frame.render_widget(Paragraph::new(lines), chunks[7]);
    }

    if let Some((message, ok)) = pane.status.as_ref() {
        let line = Line::from(vec![
            Span::styled(
                if *ok { "✓ " } else { "⚠ " },
                Style::default()
                    .fg(if *ok { p.success } else { p.warning })
                    .bg(p.surface),
            ),
            Span::styled(
                truncate_single_line(message, chunks[8].width.saturating_sub(3) as usize),
                Style::default().fg(p.text).bg(p.surface),
            ),
        ]);
        frame.render_widget(Paragraph::new(line), chunks[8]);
    } else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "no diagnostic data leaves this machine until you confirm",
                Style::default().fg(p.muted).bg(p.surface),
            ))),
            chunks[8],
        );
    }

    let footer = if pane.task.is_some() {
        " waiting for GitHub · Esc dismisses the notice (request continues)"
    } else if pane.duplicates.is_empty() {
        " [e/Enter] edit  Tab field  ↑/↓ scroll  [d] duplicates  [w] export  Ctrl+S submit  Esc cancel"
    } else {
        " [l] link existing  [c] comment  [ / ] select  [e] edit  [w] export  Ctrl+S submit  Esc cancel"
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            footer,
            Style::default().fg(p.muted).bg(p.surface),
        ))),
        chunks[9],
    );
}

fn draw_plan_pane(frame: &mut Frame, area: Rect, state: &mut TuiState, p: &TuiPalette) {
    let modal_w = area.width.saturating_sub(6).clamp(64, 112).min(area.width);
    let modal_h = area.height.saturating_sub(4).clamp(16, 36).min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(modal_w) / 2,
        y: area.y + area.height.saturating_sub(modal_h) / 2,
        width: modal_w,
        height: modal_h,
    };
    state.hit_map.modal_rect = Some(rect);
    let Some(pending) = state.pending_plan.as_ref() else {
        return;
    };
    let Some(pane) = state.plan_pane.as_ref() else {
        return;
    };
    let plan = &pending.plan;
    frame.render_widget(Clear, rect);
    frame.render_widget(Block::default().style(Style::default().bg(p.surface)), rect);

    let inner = Rect {
        x: rect.x.saturating_add(2),
        y: rect.y.saturating_add(1),
        width: rect.width.saturating_sub(4),
        height: rect.height.saturating_sub(2),
    };
    if inner.width < 40 || inner.height < 10 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // header
            Constraint::Min(6),    // body
            Constraint::Length(1), // status
            Constraint::Length(1), // footer
        ])
        .split(inner);

    let header = Line::from(vec![
        Span::styled(
            "◆ plan review ",
            Style::default()
                .fg(p.accent)
                .bg(p.surface)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "{} steps · rounds {} · parallel {} ",
                plan.steps.len(),
                plan.max_rounds,
                plan.max_parallel
            ),
            Style::default().fg(p.muted).bg(p.surface),
        ),
        Span::styled(
            "· nothing runs until you accept",
            Style::default().fg(p.warning).bg(p.surface),
        ),
    ]);
    frame.render_widget(Paragraph::new(header), chunks[0]);

    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(38), Constraint::Percentage(62)])
        .split(chunks[1]);

    // Left: the ordered step list.
    let mut left_rows: Vec<Line<'static>> = Vec::new();
    for (index, step) in plan.steps.iter().enumerate() {
        let selected = index == pane.selected;
        let row_bg = if selected { p.surface_alt } else { p.surface };
        let flags = if step.read_only {
            " · read-only"
        } else if step.role == "reviewer" && step.repair {
            " · repairs"
        } else {
            ""
        };
        left_rows.push(Line::from(vec![
            Span::styled(
                if selected { "▸ " } else { "  " },
                Style::default().fg(p.accent).bg(row_bg),
            ),
            Span::styled(
                format!("{}. ", index + 1),
                Style::default().fg(p.muted).bg(row_bg),
            ),
            Span::styled(
                truncate_single_line(&step.id, columns[0].width.saturating_sub(18) as usize),
                Style::default()
                    .fg(if selected { p.text } else { p.text_dim })
                    .bg(row_bg)
                    .add_modifier(if selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(
                format!(" · {}{flags}", step.role),
                Style::default().fg(p.accent_alt).bg(row_bg),
            ),
        ]));
        let task = step.task.lines().next().unwrap_or("").trim();
        if !task.is_empty() {
            left_rows.push(Line::from(vec![
                Span::styled("    ", Style::default().bg(row_bg)),
                Span::styled(
                    truncate_single_line(task, columns[0].width.saturating_sub(6) as usize),
                    Style::default().fg(p.muted).bg(row_bg),
                ),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(left_rows), columns[0]);

    // Right: plan-level fields, then the selected step. An active editor gets
    // its own band at the bottom so a long task still has room to breathe.
    let step = plan.steps.get(pane.selected);
    let mut right_rows: Vec<Line<'static>> = Vec::new();
    right_rows.push(Line::from(Span::styled(
        "plan",
        Style::default()
            .fg(p.accent)
            .bg(p.surface)
            .add_modifier(Modifier::BOLD),
    )));
    right_rows.push(plan_field_line(
        "goal",
        &truncate_single_line(&plan.goal, columns[1].width.saturating_sub(18) as usize),
        pane.focus == PlanFocus::Goal,
        p,
    ));
    right_rows.push(plan_field_line(
        "max rounds",
        &plan.max_rounds.to_string(),
        pane.focus == PlanFocus::MaxRounds,
        p,
    ));
    right_rows.push(plan_field_line(
        "max parallel",
        &plan.max_parallel.to_string(),
        pane.focus == PlanFocus::MaxParallel,
        p,
    ));
    right_rows.push(Line::from(""));
    right_rows.push(Line::from(vec![
        Span::styled(
            format!("step {} ", pane.selected + 1),
            Style::default()
                .fg(p.accent_alt)
                .bg(p.surface)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            step.map(|step| step.id.clone()).unwrap_or_default(),
            Style::default().fg(p.text).bg(p.surface),
        ),
    ]));
    if let Some(step) = step {
        right_rows.push(plan_field_line(
            "role",
            &step.role,
            pane.focus == PlanFocus::StepRole,
            p,
        ));
        right_rows.push(plan_field_line(
            "step id",
            &step.id,
            pane.focus == PlanFocus::StepId,
            p,
        ));
        let task_lines: Vec<&str> = step.task.lines().take(5).collect();
        let task_value = task_lines
            .first()
            .map(|line| truncate_single_line(line, columns[1].width.saturating_sub(20) as usize))
            .unwrap_or_else(|| "(empty)".to_string());
        right_rows.push(plan_field_line(
            "task",
            &task_value,
            pane.focus == PlanFocus::StepTask,
            p,
        ));
        for line in task_lines.iter().skip(1) {
            right_rows.push(Line::from(vec![
                Span::styled("               ", Style::default().bg(p.surface)),
                Span::styled(
                    truncate_single_line(line, columns[1].width.saturating_sub(18) as usize),
                    Style::default().fg(p.text_dim).bg(p.surface),
                ),
            ]));
        }
        let timeout_label = match step.timeout_ms {
            Some(ms) => format!("{}s", ms / 1_000),
            None => "none (unbounded)".to_string(),
        };
        right_rows.push(plan_field_line(
            "max (s)",
            &timeout_label,
            pane.focus == PlanFocus::StepTimeout,
            p,
        ));
        right_rows.push(plan_field_line(
            "depends on",
            &if step.depends_on.is_empty() {
                "(none)".to_string()
            } else {
                step.depends_on.join(", ")
            },
            pane.focus == PlanFocus::StepDepends,
            p,
        ));
        right_rows.push(plan_field_line(
            "read-only",
            if step.read_only { "yes" } else { "no" },
            pane.focus == PlanFocus::StepReadOnly,
            p,
        ));
        right_rows.push(plan_field_line(
            "repair",
            if step.repair { "yes" } else { "no" },
            pane.focus == PlanFocus::StepRepair,
            p,
        ));
        right_rows.push(plan_field_line(
            "repairs",
            step.repairs.as_deref().unwrap_or("(none)"),
            pane.focus == PlanFocus::StepRepairs,
            p,
        ));
    }

    let editor = pane.editor.as_ref();
    if let Some((focus, editor)) = editor {
        let width = columns[1].width.saturating_sub(4).max(1) as usize;
        let rows = layout_input(&editor.text(), width).len().clamp(1, 6) as u16;
        let bands = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(rows + 1)])
            .split(columns[1]);
        frame.render_widget(Paragraph::new(right_rows), bands[0]);
        render_inline_editor(frame, bands[1], editor, focus.label(), p);
    } else {
        frame.render_widget(Paragraph::new(right_rows), columns[1]);
    }

    if let Some((message, ok)) = pane.status.as_ref() {
        let line = Line::from(vec![
            Span::styled(
                if *ok { "✓ " } else { "⚠ " },
                Style::default()
                    .fg(if *ok { p.success } else { p.warning })
                    .bg(p.surface),
            ),
            Span::styled(
                truncate_single_line(message, chunks[2].width.saturating_sub(3) as usize),
                Style::default().fg(p.text).bg(p.surface),
            ),
        ]);
        frame.render_widget(Paragraph::new(line), chunks[2]);
    } else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "edit any field in place · invalid edits are rejected and the previous plan stays",
                Style::default().fg(p.muted).bg(p.surface),
            ))),
            chunks[2],
        );
    }
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            if state.decisions.active { "[a] once  [u] allow up to 4 actions incl. writes  [r] refuse  [e] edit  Esc close" }else{"[a] accept  [r] refuse  [e] $EDITOR  [n] add step  [d] delete  [g] goal  Tab field  ↑/↓ step  Esc close"},
            Style::default().fg(p.muted).bg(p.surface),
        ))),
        chunks[3],
    );
}

fn agent_state_color(state: &AgentRunState, p: &TuiPalette) -> ratatui::style::Color {
    match state {
        AgentRunState::Running { .. } => p.accent,
        AgentRunState::Starting { .. } => p.warning,
        AgentRunState::Done {
            is_error: false, ..
        } => p.success,
        AgentRunState::Done { is_error: true, .. } => p.error,
        AgentRunState::Skipped { .. } => p.muted,
        AgentRunState::Pending => p.text_dim,
    }
}

fn agent_elapsed(agent: &AgentView) -> String {
    match &agent.state {
        AgentRunState::Starting { started } | AgentRunState::Running { started } => {
            format!("{}s", started.elapsed().as_secs())
        }
        AgentRunState::Done { duration_ms, .. } => {
            if *duration_ms >= 1_000 {
                format!("{:.1}s", *duration_ms as f64 / 1000.0)
            } else {
                format!("{duration_ms}ms")
            }
        }
        AgentRunState::Skipped { .. } | AgentRunState::Pending => "—".to_string(),
    }
}

fn agent_tool_duration(tool: &AgentTool) -> String {
    let millis = if tool.running {
        tool.started_at
            .map(|started| started.elapsed().as_millis() as u64)
    } else {
        tool.duration_ms
    };
    match millis {
        Some(ms) if ms >= 1_000 => format!("{:.1}s", ms as f64 / 1000.0),
        Some(ms) => format!("{ms}ms"),
        None => "—".to_string(),
    }
}

/// Compact tab/roster bar used when the shell is too narrow for a side-by-side
/// roster. The existing windowing logic keeps the selected tab visible.
fn agents_tab_line(pane: &AgentsPane, width: u16, p: &TuiPalette) -> Line<'static> {
    if pane.agents.is_empty() {
        return Line::from(Span::styled(
            "no sub-agents yet · run an orchestrator plan or dispatch a child",
            Style::default().fg(p.muted).bg(p.surface),
        ));
    }
    let labels: Vec<String> = pane
        .agents
        .iter()
        .enumerate()
        .map(|(index, agent)| {
            format!(
                " {}{} {} ",
                index + 1,
                agent.state.glyph(),
                truncate_single_line(&agent.id, 14)
            )
        })
        .collect();
    let widths: Vec<usize> = labels
        .iter()
        .map(|label| str_display_width(label))
        .collect();
    let available = width as usize;
    let mut start = pane.selected;
    let mut used = widths.get(start).copied().unwrap_or(0);
    while start > 0 && used + widths[start - 1] < available {
        start -= 1;
        used += widths[start] + 1;
    }
    let mut end = (start + 1).min(labels.len());
    while end < labels.len() && used + widths[end] < available {
        used += widths[end] + 1;
        end += 1;
    }
    if end <= pane.selected && pane.selected < labels.len() {
        end = pane.selected + 1;
    }
    let mut spans: Vec<Span<'static>> = Vec::new();
    if start > 0 {
        spans.push(Span::styled(
            "‹",
            Style::default().fg(p.muted).bg(p.surface),
        ));
    }
    for (offset, index) in (start..end).enumerate() {
        if offset > 0 {
            spans.push(Span::styled(" ", Style::default().bg(p.surface)));
        }
        let selected = index == pane.selected;
        let agent = &pane.agents[index];
        let color = agent_state_color(&agent.state, p);
        spans.push(Span::styled(
            labels[index].clone(),
            if selected {
                Style::default()
                    .fg(p.bg)
                    .bg(color)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(color).bg(p.surface)
            },
        ));
    }
    if end < labels.len() {
        spans.push(Span::styled(
            "›",
            Style::default().fg(p.muted).bg(p.surface),
        ));
    }
    Line::from(spans)
}

/// Left-hand roster for wide shells: one selection/status row plus an activity
/// hint per agent, windowed so the selected row stays visible.
fn draw_agents_roster(frame: &mut Frame, area: Rect, pane: &AgentsPane, p: &TuiPalette) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let roster_w = area.width as usize;
    let capacity = (area.height as usize / 2).max(1);
    let first = pane.selected.saturating_add(1).saturating_sub(capacity);
    let mut rows: Vec<Line<'static>> = Vec::new();
    for (index, agent) in pane.agents.iter().enumerate().skip(first).take(capacity) {
        let selected = index == pane.selected;
        let row_bg = if selected { p.surface_alt } else { p.surface };
        let elapsed = agent_elapsed(agent);
        let name_w = roster_w
            .saturating_sub(6 + str_display_width(&elapsed))
            .max(4);
        let name_raw = if agent.role.is_empty() {
            agent.id.as_str()
        } else {
            agent.role.as_str()
        };
        let name = truncate_single_line(name_raw, name_w);
        rows.push(Line::from(vec![
            Span::styled(
                if selected { "▸ " } else { "  " },
                Style::default()
                    .fg(if selected { p.accent } else { p.muted })
                    .bg(row_bg),
            ),
            Span::styled(
                format!("{} ", index + 1),
                Style::default().fg(p.muted).bg(row_bg),
            ),
            Span::styled(
                format!("{} ", agent.state.glyph()),
                Style::default()
                    .fg(agent_state_color(&agent.state, p))
                    .bg(row_bg),
            ),
            Span::styled(
                format!("{name:<name_w$}"),
                Style::default()
                    .fg(if selected { p.text } else { p.text_dim })
                    .bg(row_bg)
                    .add_modifier(if selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
            Span::styled(
                elapsed,
                Style::default()
                    .fg(if selected { p.text_dim } else { p.muted })
                    .bg(row_bg),
            ),
        ]));
        rows.push(Line::from(vec![
            Span::styled("      ", Style::default().bg(row_bg)),
            Span::styled(
                truncate_single_line(&agent.activity(), roster_w.saturating_sub(6)),
                Style::default()
                    .fg(if selected { p.text_dim } else { p.muted })
                    .bg(row_bg),
            ),
        ]));
    }
    frame.render_widget(Paragraph::new(rows), area);
}

fn draw_agents_divider(frame: &mut Frame, area: Rect, p: &TuiPalette) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let rows: Vec<Line<'static>> = (0..area.height)
        .map(|_| {
            Line::from(Span::styled(
                "│",
                Style::default().fg(p.muted).bg(p.surface),
            ))
        })
        .collect();
    frame.render_widget(Paragraph::new(rows), area);
}

/// Render (or reuse) one agent's Markdown body at the current inspector width.
///
/// The cache key is `output_version` + width. Every Text event, a finished
/// output replacement, a drain, and a restart bumps the version, while an idle
/// frame keeps the parsed lines. A palette swap clears the cache explicitly so
/// palette-derived spans cannot go stale.
fn render_agent_output<'a>(
    agent: &'a mut AgentView,
    width: u16,
    p: &TuiPalette,
) -> &'a RenderedAgentOutput {
    let fresh = agent
        .render_cache
        .as_ref()
        .is_some_and(|cache| cache.output_version == agent.output_version && cache.width == width);
    if !fresh {
        agent.render_cache = None;
        #[cfg(test)]
        {
            agent.render_builds = agent.render_builds.saturating_add(1);
        }
    }
    let output_version = agent.output_version;
    let raw_output = &agent.output;
    agent.render_cache.get_or_insert_with(|| {
        let mut lines: Vec<Line<'static>> = Vec::new();
        Markdown {
            palette: p,
            width,
            details: false,
        }
        .render(&mut lines, raw_output);

        // Bound the retained render to the wrapped equivalent of the raw
        // output cap. A pathological stream of one-word lines can therefore
        // never pin an unbounded number of `Line`s in memory; the oldest
        // rows fall out of the cache, exactly like the raw cap drops the
        // oldest bytes. The newest line is never dropped: one line taller
        // than the whole row budget must still show its tail instead of
        // blanking the stream. The retained cache is therefore bounded by
        // the row budget plus at most one line's wrapped height.
        let heights: Vec<usize> = lines
            .iter()
            .map(|line| wrapped_single_line_count(line, width))
            .collect();
        let mut total_rows: usize = heights.iter().sum();
        let max_rows = (AGENT_OUTPUT_MAX_BYTES / usize::from(width).max(1)).max(1);
        let mut drop_to = 0usize;
        while total_rows > max_rows && drop_to + 1 < heights.len() {
            total_rows -= heights[drop_to];
            drop_to += 1;
        }
        if drop_to > 0 {
            lines.drain(..drop_to);
        }
        RenderedAgentOutput {
            output_version,
            width,
            total_rows,
            lines,
        }
    })
}

fn draw_agents_inspector(frame: &mut Frame, area: Rect, agent: &mut AgentView, p: &TuiPalette) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let tool_count = agent.tools.len().min(3);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(tool_count as u16)])
        .split(area);
    let header_h = 1u16.min(chunks[0].height);
    let header_area = Rect {
        height: header_h,
        ..chunks[0]
    };
    let body_area = Rect {
        y: chunks[0].y.saturating_add(header_h),
        height: chunks[0].height.saturating_sub(header_h),
        ..chunks[0]
    };
    draw_agents_tools(frame, chunks[1], agent, p);

    // Wrapped-row geometry drives both the viewport and the indicator.
    let total_rows = render_agent_output(agent, body_area.width, p).total_rows;
    let output_rows = body_area.height as usize;
    let max_scroll = total_rows.saturating_sub(output_rows);
    let scroll = if agent.follow {
        max_scroll
    } else {
        agent.scroll.min(max_scroll)
    };
    // Keep the stored offset in sync with the viewport. While following this
    // parks it at the bottom, so the first Up/wheel step pauses from the tail
    // rather than from a stale pre-follow position.
    agent.scroll = scroll;
    let top_line = if total_rows == 0 {
        0
    } else {
        (scroll + 1).min(total_rows)
    };

    if header_h > 0 {
        let indicator = if agent.follow {
            "following".to_string()
        } else {
            format!("line {top_line}/{total_rows} · paused")
        };
        let width = header_area.width as usize;
        let indicator_w = str_display_width(&indicator);
        let left_budget = width.saturating_sub(indicator_w.saturating_add(1));
        let activity = truncate_single_line(&agent.activity(), left_budget.saturating_sub(9));
        let left = format!("output · {activity}");
        let gap = width.saturating_sub(str_display_width(&left) + indicator_w);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(
                    "output",
                    Style::default()
                        .fg(p.accent)
                        .bg(p.surface)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" · {activity}"),
                    Style::default().fg(p.text_dim).bg(p.surface),
                ),
                Span::styled(" ".repeat(gap), Style::default().bg(p.surface)),
                Span::styled(
                    indicator,
                    Style::default()
                        .fg(if agent.follow { p.success } else { p.warning })
                        .bg(p.surface),
                ),
            ]))
            .style(Style::default().bg(p.surface)),
            header_area,
        );
    }

    if body_area.height == 0 {
        return;
    }
    if total_rows == 0 {
        let hint = match agent.state {
            AgentRunState::Pending => "Waiting for dispatch.",
            AgentRunState::Starting { .. } => "Dispatch requested. Worker startup unconfirmed.",
            AgentRunState::Running { .. } if agent.connected => {
                "No assistant text yet. The harness may be buffering output."
            }
            AgentRunState::Running { .. } => "Dispatch requested. Worker startup unconfirmed.",
            _ => "No assistant text recorded.",
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                hint,
                Style::default().fg(p.text_dim).bg(p.surface),
            )))
            .style(Style::default().bg(p.surface)),
            body_area,
        );
        return;
    }

    // Borrow the cached lines instead of cloning their span strings, then let
    // `Paragraph` soft-wrap at the inspector width. `scroll` is already in
    // wrapped visual rows, matching the indicator above.
    let Some(cached) = agent.render_cache.as_ref() else {
        return;
    };
    let borrowed: Vec<Line<'_>> = cached.lines.iter().map(borrow_line).collect();
    frame.render_widget(
        Paragraph::new(borrowed)
            .style(Style::default().bg(p.surface))
            .wrap(Wrap { trim: false })
            .scroll((scroll.min(u16::MAX as usize) as u16, 0)),
        body_area,
    );
}

fn draw_agents_tools(frame: &mut Frame, area: Rect, agent: &AgentView, p: &TuiPalette) {
    let tools: Vec<&AgentTool> = agent
        .tools
        .iter()
        .rev()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if tools.is_empty() || area.height == 0 || area.width == 0 {
        return;
    }
    // Up to three recent tools, aligned: glyph · name · summary · duration.
    let width = area.width as usize;
    let name_w = 10usize;
    let duration_w = 7usize;
    let summary_w = width.saturating_sub(2 + name_w + 1 + duration_w);
    let mut tool_rows: Vec<Line<'static>> = Vec::new();
    for tool in tools {
        let (glyph, color) = if tool.running {
            ("●", p.accent)
        } else if tool.is_error {
            ("✗", p.error)
        } else {
            ("✓", p.success)
        };
        let duration = agent_tool_duration(tool);
        // Long summaries (a full shell command, say) do not fit the aligned
        // name/summary/duration columns. Rather than truncate away the tail of
        // a command, fall back to a compact glyph+summary row that uses the
        // whole width; the aligned form is kept for ordinary summaries.
        let aligned_w = 2 + name_w + 1 + str_display_width(&tool.summary) + 1 + duration_w;
        if aligned_w <= width {
            tool_rows.push(Line::from(vec![
                Span::styled(
                    format!("{glyph} "),
                    Style::default().fg(color).bg(p.surface),
                ),
                Span::styled(
                    format!("{:<name_w$}", truncate_single_line(&tool.tool, name_w)),
                    Style::default().fg(p.text).bg(p.surface),
                ),
                Span::styled(" ", Style::default().bg(p.surface)),
                Span::styled(
                    format!(
                        "{:<summary_w$}",
                        truncate_single_line(&tool.summary, summary_w)
                    ),
                    Style::default().fg(p.muted).bg(p.surface),
                ),
                Span::styled(
                    format!("{duration:>duration_w$}"),
                    Style::default()
                        .fg(if tool.running { p.accent } else { p.muted })
                        .bg(p.surface),
                ),
            ]));
        } else {
            tool_rows.push(Line::from(vec![
                Span::styled(
                    format!("{glyph} "),
                    Style::default().fg(color).bg(p.surface),
                ),
                Span::styled(
                    tool.summary.clone(),
                    Style::default().fg(p.muted).bg(p.surface),
                ),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(tool_rows), area);
}

fn draw_agents_pane(frame: &mut Frame, area: Rect, state: &mut TuiState, p: &TuiPalette) {
    // Shell: most of the terminal, clamped and centered, with the plain border
    // used by the rest of the control pane. Steering lights the border.
    let modal_w = ((area.width as u32 * 9 / 10) as u16)
        .clamp(48, 156)
        .min(area.width);
    let modal_h = ((area.height as u32 * 9 / 10) as u16)
        .clamp(10, 48)
        .min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(modal_w) / 2,
        y: area.y + area.height.saturating_sub(modal_h) / 2,
        width: modal_w,
        height: modal_h,
    };
    state.hit_map.modal_rect = Some(rect);
    frame.render_widget(Clear, rect);

    let border_color = if state.agents_pane.steering.is_some() {
        p.accent
    } else {
        p.muted
    };
    frame.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Plain)
            .border_style(Style::default().fg(border_color))
            .style(Style::default().bg(p.surface)),
        rect,
    );

    let inner = Rect {
        x: rect.x.saturating_add(1),
        y: rect.y.saturating_add(1),
        width: rect.width.saturating_sub(2),
        height: rect.height.saturating_sub(2),
    };
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    // One cell of breathing room inside the border, like the rest of the chrome.
    let content = Rect {
        x: inner.x.saturating_add(1),
        width: inner.width.saturating_sub(2),
        ..inner
    };
    if content.width == 0 {
        return;
    }
    // Tiny terminals get one honest line instead of a blank slab.
    if content.width < 24 || content.height < 5 {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                truncate_single_line("◆ sub-agents · resize for detail", content.width as usize),
                Style::default().fg(p.muted).bg(p.surface),
            ))),
            Rect {
                height: 1,
                ..content
            },
        );
        return;
    }

    let inspector_area = {
        let pane = &state.agents_pane;
        let running = pane
            .agents
            .iter()
            .filter(|agent| agent.state.is_running())
            .count();
        let agent = pane.agents.get(pane.selected);

        // Header: marker + counts on one line, then metadata and task (at most two
        // lines), then a muted rule. No blank padding rows.
        let mut header_lines: Vec<Line<'static>> = Vec::new();
        let mut title = vec![
            Span::styled(
                "◆ sub-agents ",
                Style::default()
                    .fg(p.accent)
                    .bg(p.surface)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("{} total · {running} running", pane.agents.len()),
                Style::default().fg(p.muted).bg(p.surface),
            ),
        ];
        if let Some(agent) = agent {
            title.push(Span::styled(
                if agent.follow {
                    " · following output"
                } else {
                    " · scroll paused"
                },
                Style::default()
                    .fg(if agent.follow { p.success } else { p.warning })
                    .bg(p.surface),
            ));
            if agent.tools.is_empty() {
                title.push(Span::styled(
                    " no tool events ",
                    Style::default().fg(p.muted).bg(p.surface_alt),
                ));
            }
        }
        header_lines.push(Line::from(title));

        if let Some(agent) = agent {
            let role = if agent.role.is_empty() {
                agent.id.as_str()
            } else {
                agent.role.as_str()
            };
            header_lines.push(Line::from(vec![
                Span::styled("role ", Style::default().fg(p.muted).bg(p.surface)),
                Span::styled(
                    role.to_string(),
                    Style::default()
                        .fg(p.accent_alt)
                        .bg(p.surface)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(
                        " · {}{}{} · run {} · ",
                        if agent.harness.is_empty() {
                            "unknown".to_string()
                        } else {
                            agent.harness.clone()
                        },
                        if agent.model.is_empty() { "" } else { "/" },
                        agent.model,
                        agent.runs.max(1)
                    ),
                    Style::default().fg(p.muted).bg(p.surface),
                ),
                Span::styled(
                    agent.state.label(),
                    Style::default()
                        .fg(agent_state_color(&agent.state, p))
                        .bg(p.surface),
                ),
            ]));
            let task = agent.task.replace('\n', " ⏎ ");
            let task = task.trim();
            if !task.is_empty() {
                header_lines.push(Line::from(vec![
                    Span::styled("task ", Style::default().fg(p.muted).bg(p.surface)),
                    Span::styled(
                        truncate_single_line(task, content.width.saturating_sub(6) as usize),
                        Style::default().fg(p.text).bg(p.surface),
                    ),
                ]));
            }
        }

        // The steer editor gets its own band; a queued steer gets one highlighted
        // row. With neither, the footer carries the hint and no row is wasted.
        let steer_h = if let Some(editor) = pane.steering.as_ref() {
            let width = content.width.saturating_sub(2).max(1) as usize;
            layout_input(&editor.text(), width)
                .len()
                .clamp(1, 4)
                .saturating_add(1) as u16
        } else if agent.map(|agent| !agent.steers.is_empty()).unwrap_or(false) {
            1
        } else {
            0
        };
        let footer_h = 1u16;
        // Drop the least important header rows first so a short terminal still
        // shows live output instead of collapsing into a blank slab.
        while header_lines.len() as u16 + 1 + 1 + steer_h + footer_h > content.height
            && header_lines.len() > 1
        {
            header_lines.pop();
        }
        if header_lines.len() as u16 + 1 + 1 + steer_h + footer_h > content.height {
            if let Some(title) = header_lines.into_iter().next() {
                frame.render_widget(
                    Paragraph::new(title),
                    Rect {
                        height: 1,
                        ..content
                    },
                );
            }
            return;
        }

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(header_lines.len() as u16),
                Constraint::Length(1), // muted rule
                Constraint::Min(1),    // roster / inspector
                Constraint::Length(steer_h),
                Constraint::Length(footer_h),
            ])
            .split(content);
        frame.render_widget(Paragraph::new(header_lines), chunks[0]);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "─".repeat(chunks[1].width as usize),
                Style::default().fg(p.muted).bg(p.surface),
            ))),
            chunks[1],
        );

        let body_area = chunks[2];
        let mut inspector_area = None;
        if pane.agents.is_empty() {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "no sub-agents yet · run an orchestrator plan or dispatch a child",
                    Style::default().fg(p.muted).bg(p.surface),
                ))),
                body_area,
            );
        } else {
            // Wide shells: persistent roster column, thin divider, inspector.
            // Narrow shells: the compact tab bar above the inspector.
            let area = if inner.width >= 100 {
                let columns = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([
                        Constraint::Length(30),
                        Constraint::Length(1),
                        Constraint::Min(1),
                    ])
                    .split(body_area);
                draw_agents_roster(frame, columns[0], pane, p);
                draw_agents_divider(frame, columns[1], p);
                columns[2]
            } else {
                let rows = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([Constraint::Length(1), Constraint::Min(1)])
                    .split(body_area);
                frame.render_widget(
                    Paragraph::new(agents_tab_line(pane, rows[0].width, p)),
                    rows[0],
                );
                rows[1]
            };
            inspector_area = Some(area);
        }

        if let Some(editor) = pane.steering.as_ref() {
            render_inline_editor(frame, chunks[3], editor, "steer", p);
        } else if let Some(last) = agent.and_then(|agent| agent.steers.last()) {
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(
                        "↳ steer ",
                        Style::default()
                            .fg(p.accent_alt)
                            .bg(p.surface_alt)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        truncate_single_line(last, chunks[3].width.saturating_sub(10) as usize),
                        Style::default().fg(p.text).bg(p.surface_alt),
                    ),
                ]))
                .style(Style::default().bg(p.surface_alt)),
                chunks[3],
            );
        }

        let mut footer: Vec<Span<'static>> = Vec::new();
        let pairs: [(&str, &str); 6] = [
            ("Tab", "switch"),
            ("↑/↓", "scroll"),
            ("f", "follow"),
            ("i", "steer"),
            ("Ctrl+C", "cancel"),
            ("Esc", "close"),
        ];
        for (index, (key, label)) in pairs.iter().enumerate() {
            if index > 0 {
                footer.push(Span::styled(
                    if content.width < 74 { "·" } else { " · " },
                    Style::default().fg(p.muted).bg(p.surface),
                ));
            }
            footer.push(Span::styled(
                *key,
                Style::default()
                    .fg(p.accent)
                    .bg(p.surface)
                    .add_modifier(Modifier::BOLD),
            ));
            footer.push(Span::styled(
                format!(" {label}"),
                Style::default().fg(p.muted).bg(p.surface),
            ));
        }
        if let Some(agent) = agent {
            if !agent.harness.is_empty() && !is_builtin_harness(&agent.harness) {
                footer.push(Span::styled(
                    " · i queue for next dispatch only · cannot interrupt this external run",
                    Style::default().fg(p.warning).bg(p.surface),
                ));
            }
        }
        frame.render_widget(Paragraph::new(Line::from(footer)), chunks[4]);
        inspector_area
    };

    // The inspector mutates only this agent's render cache, so take the
    // mutable borrow after every immutable pane use has ended.
    if let Some(area) = inspector_area {
        let pane = &mut state.agents_pane;
        let selected = pane.selected;
        if let Some(agent) = pane.agents.get_mut(selected) {
            draw_agents_inspector(frame, area, agent, p);
        }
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
    frame.render_widget(
        Block::default().style(Style::default().bg(p.surface)),
        modal,
    );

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
        "type to fuzzy-find · Tab filters · local Ollama/LM Studio/vLLM/llama.cpp auto-detected"
    } else {
        "type to fuzzy-find (e.g. opus, ollama, lmstudio, pi/) · Tab/click filters harness"
    };
    let search_line = Line::from(vec![
        Span::styled("▎ ", Style::default().fg(p.accent).bg(p.surface_alt)),
        if picker.query.is_empty() {
            Span::styled(placeholder, Style::default().fg(p.muted).bg(p.surface_alt))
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
                        .add_modifier(if is_sel {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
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
    frame.set_cursor_position((
        cx.min(chunks[1].x + chunks[1].width.saturating_sub(1)),
        chunks[1].y,
    ));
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
    fuzzy_score_lowercase(&query.to_ascii_lowercase(), &candidate.to_ascii_lowercase())
}

fn fuzzy_score_lowercase(query: &str, cand_lower: &str) -> Option<i32> {
    let mut total_score = 0i32;
    for token in query.split_whitespace() {
        if let Some(pos) = cand_lower.find(token) {
            // Contiguous substring match gets a strong bonus, especially at start or after '/'.
            let boundary_bonus =
                if pos == 0 || cand_lower[..pos].ends_with('/') || cand_lower[..pos].ends_with('-')
                {
                    40
                } else {
                    0
                };
            total_score += 100 + boundary_bonus - (pos as i32);
            continue;
        }

        // Track the preceding separator while scanning. A miss can stop
        // without materializing every character in a long session excerpt.
        let mut chars = cand_lower.chars().enumerate();
        let mut boundary = true;
        let mut prev_match = None;
        let mut sub_score = 0i32;
        for qch in token.chars() {
            loop {
                let (idx, ch) = chars.next()?;
                let at_boundary = boundary;
                boundary = matches!(ch, '/' | '-' | '_' | ':');
                if ch == qch {
                    sub_score += 10;
                    if prev_match == Some(idx.saturating_sub(1)) {
                        sub_score += 8;
                    }
                    if at_boundary {
                        sub_score += 12;
                    }
                    prev_match = Some(idx);
                    break;
                }
            }
        }
        total_score += sub_score;
    }

    Some(total_score)
}
