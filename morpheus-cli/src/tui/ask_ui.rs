//! Ephemeral, strictly read-only `/ask` side-thread overlay and opt-in
//! background bug-fix worktree handoff.
//!
//! Design invariants:
//! - Zero startup cost: `TuiState` stores `Option<AskOverlay>` and
//!   `Option<AskFixJob>`, both `None` until explicitly invoked.
//! - Complete session isolation: `/ask` workers never mutate main `entries`,
//!   `warm_acp`, `warm_codex`, `cli_session`, `last_prompt`, or the main tab's
//!   ledger (they open `MorpheusEngine` on a separate `"ask-ephemeral"` tab).
//! - Strict read-only enforcement across every harness tier:
//!   - Built-in `morpheus`: synthetic read-only `RoleProfile` (`file`,
//!     `search`, `skills`; workspace `repo_read` only; zero write/edit/bash/
//!     dispatch) + `read_only_grant` + `BuiltinLoopRequest::with_read_only(true)`
//!     + `PermissionPosture::Reject`.
//!   - ACP harnesses: isolated one-shot `AcpSession::spawn` with
//!     `PermissionPosture::Reject` and auto-cancelled permission requests.
//!   - Native CLI harnesses: isolated `run_native_cli_streaming_cancellable`
//!     with `PermissionPosture::Reject`, `read_only_planner = true`,
//!     `allowed_tools = read_only_native_tools(spec.name)`, and
//!     `existing_session_id = None`.
//! - Immediate cancellation and process cleanup on `Esc` or `Drop`.
//! - Background bug fixes run ONLY after an explicit confirmation sub-view,
//!   in an isolated Morpheus worktree, and never push or open PRs automatically.

use super::clipboard::copy_to_clipboard;
use super::layout::str_display_width;
use super::markdown::Markdown;
use super::{
    acp_launch, format_compact_chars, new_req_id, truncate_single_line, wrap_thought_tail,
    wrapped_single_line_count, EntryKind, TuiPalette, TuiState, SLASH_COMMANDS, SPINNER_FRAMES,
};
use crate::theme;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use morpheus_core::{
    AdapterTier, BudgetMeterMode, DefaultGrantPolicy, EdgMode, FreehandMode, GrantPolicy,
    ModelTier, ReceiptsMode,
};
use morpheus_runtime::ask::{
    build_ask_prompt, build_fix_worker_prompt_with_sim, ensure_morpheus_git_checkout,
    ensure_morpheus_source_checkout, format_keybindings_summary, gather_ask_source_excerpts,
    parse_bug_proposal, prepare_fix_worktree, record_ask_fix_to_sim, resolve_morpheus_source,
    run_ask_fix_worker, AskFixWorkerConfig, AskFixWorkerResult, AskPromptInput, AskRuntimeMeta,
    AskSessionSnapshot, AskTurnExcerpt, BugFixProposal, BuildInfo, MorpheusSource,
    MorpheusSourceKind, SelfKnowledge, MAX_PROPOSAL_AREA_CHARS, MAX_PROPOSAL_REPRO_CHARS,
    MAX_PROPOSAL_SUMMARY_CHARS, MAX_PROPOSAL_TITLE_CHARS,
};
use morpheus_runtime::builtin_loop::{
    run_builtin_loop, BuiltinEvent, BuiltinLoopRequest, EventSink,
};
use morpheus_runtime::diagnostics::sanitize_text;
use morpheus_runtime::profiles::{
    workspace_mask, BudgetMeterCfg, EdgCfg, FreehandCfg, PolicyConfig, ProfileAdapterTier,
    ProfileModelTier, ReceiptsCfg, RoleProfile,
};
use morpheus_runtime::providers::{provider_for, ProviderConfig};
use morpheus_runtime::tools::read_only_grant;
use morpheus_runtime::SandboxMode;
use morpheus_runtime::{
    adapter_for, cli_permission_args_for, is_acp_harness, read_only_native_tools,
    resolve_unenforced_axes, sha256_hex, supports_native_read_only, AcpCancelHandle, AcpEvent,
    AcpSession, CallContext, HarnessSpec, MorpheusEngine, PermissionPosture, RuntimeError,
    ShapeAccounting, ACP_READ_ONLY_DENIAL_RECOVERY_PROMPT,
};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const ASK_EPHEMERAL_TAB: &str = "ask-ephemeral";
const MAX_ASK_TURNS_KEPT: usize = 32;
const MAX_ASK_LIVE_TEXT_BYTES: usize = 128 * 1024;
const MAX_ASK_LIVE_THOUGHT_BYTES: usize = 16 * 1024;
const MAX_ASK_TURN_QUESTION_BYTES: usize = 8 * 1024;
const MAX_ASK_TURN_ANSWER_BYTES: usize = 64 * 1024;
const ASK_TRUNCATED_MARKER: &str = "\n... [truncated]";
const DROP_JOIN_BUDGET: Duration = Duration::from_millis(400);

// ---------------------------------------------------------------------------
// Immutable Snapshot & Config Built from TuiState
// ---------------------------------------------------------------------------

/// Immutable snapshot of active TUI configuration passed into `AskOverlay` and
/// its isolated worker threads. Holds zero mutable handles into `TuiState`.
#[derive(Debug, Clone)]
pub(super) struct AskRunConfig {
    pub dir: PathBuf,
    pub state_dir: PathBuf,
    pub memory_profile: String,
    pub host: String,
    pub harness: String,
    pub model: String,
    pub model_tier: ModelTier,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    pub thinking_level: Option<String>,
    pub slash_commands_table: String,
    pub keybindings_summary: String,
    pub snapshot: AskSessionSnapshot,
}

/// Capture a bounded, strictly read-only [`AskSessionSnapshot`] from `TuiState`.
pub(super) fn build_ask_snapshot(state: &TuiState) -> AskSessionSnapshot {
    let mut meta = AskRuntimeMeta::current();
    meta.role = Some(state.role.clone());
    meta.harness = Some(state.harness.clone());
    meta.model = Some(state.model.clone());
    meta.provider = state.provider.clone();
    meta.permission = Some(state.permission.label().to_string());
    meta.freehand = state.effective_freehand() == FreehandMode::On;
    meta.naked = state.naked_mode;
    meta.thinking = state.thinking_level.clone();
    meta.workspace_path = Some(state.dir.display().to_string());
    meta.busy = state.is_busy();

    let turns = state.entries.iter().filter_map(|entry| match entry {
        EntryKind::User { text, .. } | EntryKind::ReplayedUser { text, .. } => {
            Some(AskTurnExcerpt::new("user", text.clone()))
        }
        EntryKind::Assistant { text, .. } | EntryKind::ReplayedAssistant { text, .. } => {
            Some(AskTurnExcerpt::new("assistant", text.clone()))
        }
        EntryKind::Refusal { reason, detail, .. } => Some(AskTurnExcerpt::new(
            "refusal",
            format!("{reason}: {detail}"),
        )),
        EntryKind::System { title, body, .. } => {
            Some(AskTurnExcerpt::new("system", format!("{title}: {body}")))
        }
        EntryKind::Plan { .. } | EntryKind::ContextBoundary { .. } => None,
    });

    AskSessionSnapshot::capture(meta, turns)
}

/// Build an immutable [`AskRunConfig`] snapshot from `TuiState` without
/// touching any session state, warm sessions, or ledger.
pub(super) fn build_ask_run_config(state: &TuiState) -> AskRunConfig {
    let slash_commands_table = SLASH_COMMANDS
        .iter()
        .map(|(cmd, desc)| format!("- `{cmd}`  {desc}"))
        .collect::<Vec<_>>()
        .join("\n");
    let keybindings_summary = format_keybindings_summary(&state.keymap);
    AskRunConfig {
        dir: state.dir.clone(),
        state_dir: state.state_dir.clone(),
        memory_profile: state.memory_profile.clone(),
        host: state.host.clone(),
        harness: state.harness.clone(),
        model: state.model.clone(),
        model_tier: state.model_tier,
        provider: state.provider.clone(),
        base_url: state.base_url.clone(),
        api_key_env: state.api_key_env.clone(),
        thinking_level: state.thinking_level.clone(),
        slash_commands_table,
        keybindings_summary,
        snapshot: build_ask_snapshot(state),
    }
}

// ---------------------------------------------------------------------------
// Background Bug-Fix Worktree Job (Lives on TuiState)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(super) struct AskFixLaunchConfig {
    pub workspace_dir: PathBuf,
    pub state_dir: PathBuf,
    pub proposal: BugFixProposal,
    pub diagnostic_summary: String,
    pub harness: String,
    pub model: String,
    pub provider: Option<String>,
    pub sandbox_mode: SandboxMode,
}

fn build_fix_worker_config(launch: &AskFixLaunchConfig) -> AskFixWorkerConfig {
    AskFixWorkerConfig {
        harness: (!launch.harness.trim().is_empty()).then_some(launch.harness.clone()),
        model: (!launch.model.trim().is_empty()).then_some(launch.model.clone()),
        provider: launch
            .provider
            .as_ref()
            .filter(|p| !p.trim().is_empty())
            .cloned(),
        sandbox_mode: launch.sandbox_mode,
        ..AskFixWorkerConfig::default()
    }
}

#[derive(Debug, Clone)]
pub(super) enum AskFixPhase {
    Preparing,
    Running {
        worktree_path: PathBuf,
        branch: String,
    },
    Done(Box<AskFixWorkerResult>),
    Failed(String),
    Cancelled,
}

enum AskFixJobMsg {
    Status(String),
    WorktreeReady {
        worktree_path: PathBuf,
        branch: String,
    },
    Finished(Box<AskFixWorkerResult>),
    Failed(String),
    Cancelled,
}

#[derive(Debug, Default)]
pub(super) struct AskFixPoll {
    pub changed: bool,
    pub toast: Option<String>,
    pub notify: Option<String>,
}

/// Background isolated-worktree bug-fix job owned by `TuiState` so it continues
/// running even if the operator closes the `/ask` overlay.
pub(super) struct AskFixJob {
    pub proposal: BugFixProposal,
    pub phase: AskFixPhase,
    pub started_at: Instant,
    pub status_line: String,
    rx: Option<Receiver<AskFixJobMsg>>,
    cancel_flag: Arc<AtomicBool>,
    worker_thread: Option<JoinHandle<()>>,
}

impl AskFixJob {
    pub(super) fn spawn(launch: AskFixLaunchConfig) -> Self {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel_flag);
        let (tx, rx) = mpsc::channel();
        let proposal = launch.proposal.clone();

        let worker_thread = std::thread::Builder::new()
            .name("morpheus-ask-fix".into())
            .spawn(move || {
                run_fix_job_thread(launch, worker_cancel, tx);
            })
            .ok();

        Self {
            proposal,
            phase: AskFixPhase::Preparing,
            started_at: Instant::now(),
            status_line: "resolving Morpheus source checkout…".to_string(),
            rx: Some(rx),
            cancel_flag,
            worker_thread,
        }
    }

    pub(super) fn is_running(&self) -> bool {
        self.rx.is_some()
            && matches!(
                self.phase,
                AskFixPhase::Preparing | AskFixPhase::Running { .. }
            )
    }

    pub(super) fn cancel(&mut self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        if self.is_running() {
            self.status_line = "cancelling background fix worker…".to_string();
        }
    }

    pub(super) fn poll(&mut self) -> AskFixPoll {
        let mut out = AskFixPoll::default();
        let Some(rx) = self.rx.as_ref() else {
            return out;
        };
        let mut finished = false;
        loop {
            match rx.try_recv() {
                Ok(AskFixJobMsg::Status(status)) => {
                    self.status_line = status;
                    out.changed = true;
                }
                Ok(AskFixJobMsg::WorktreeReady {
                    worktree_path,
                    branch,
                }) => {
                    self.status_line = format!("running fixer on branch {branch}…");
                    self.phase = AskFixPhase::Running {
                        worktree_path,
                        branch: branch.clone(),
                    };
                    out.toast = Some(format!("ask fix: working in {branch}"));
                    out.changed = true;
                }
                Ok(AskFixJobMsg::Finished(result)) => {
                    let msg = if result.cancelled {
                        self.status_line = "background fix cancelled".to_string();
                        self.phase = AskFixPhase::Cancelled;
                        out.toast = Some("ask fix: cancelled".to_string());
                        None
                    } else if result.success {
                        let branch = result.branch.clone();
                        self.status_line = format!("fix ready on {branch}");
                        self.phase = AskFixPhase::Done(result);
                        out.toast =
                            Some(format!("ask fix ready on {branch} · open /ask to inspect"));
                        Some(format!("Fix ready on branch {branch}"))
                    } else {
                        let summary = result.reply_summary.clone();
                        self.status_line = if result.timed_out {
                            "background fix timed out".to_string()
                        } else {
                            format!("fix worker exited with error: {summary}")
                        };
                        self.phase = AskFixPhase::Done(result);
                        out.toast = Some(format!("ask fix finished with errors: {summary}"));
                        Some(format!("Fix worker failed: {summary}"))
                    };
                    out.notify = msg;
                    out.changed = true;
                    finished = true;
                    break;
                }
                Ok(AskFixJobMsg::Failed(err)) => {
                    self.status_line = format!("failed: {err}");
                    self.phase = AskFixPhase::Failed(err.clone());
                    out.toast = Some(format!("ask fix failed: {err}"));
                    out.notify = Some(format!("Fix failed: {err}"));
                    out.changed = true;
                    finished = true;
                    break;
                }
                Ok(AskFixJobMsg::Cancelled) => {
                    self.status_line = "background fix cancelled".to_string();
                    self.phase = AskFixPhase::Cancelled;
                    out.toast = Some("ask fix: cancelled".to_string());
                    out.changed = true;
                    finished = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if self.is_running() {
                        self.phase =
                            AskFixPhase::Failed("fix worker thread exited unexpectedly".into());
                        self.status_line = "fix worker stopped unexpectedly".to_string();
                        out.changed = true;
                    }
                    finished = true;
                    break;
                }
            }
        }
        if finished {
            self.rx = None;
            if self.worker_thread.as_ref().is_some_and(|h| h.is_finished()) {
                if let Some(handle) = self.worker_thread.take() {
                    let _ = handle.join();
                }
            }
        }
        out
    }
}

impl Drop for AskFixJob {
    fn drop(&mut self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.rx = None;
        if let Some(handle) = self.worker_thread.take() {
            let mut handles = vec![handle];
            join_threads_bounded(&mut handles, DROP_JOIN_BUDGET);
        }
    }
}

fn run_fix_job_thread(
    launch: AskFixLaunchConfig,
    cancel: Arc<AtomicBool>,
    tx: Sender<AskFixJobMsg>,
) {
    let _ = tx.send(AskFixJobMsg::Status(
        "resolving Morpheus source checkout…".into(),
    ));
    let source = match ensure_morpheus_git_checkout(Some(&launch.workspace_dir), &cancel) {
        Ok(src) => src,
        Err(RuntimeError::Cancelled) => {
            let _ = tx.send(AskFixJobMsg::Cancelled);
            return;
        }
        Err(err) => {
            let _ = tx.send(AskFixJobMsg::Failed(err.to_string()));
            return;
        }
    };

    if cancel.load(Ordering::Relaxed) {
        let _ = tx.send(AskFixJobMsg::Cancelled);
        return;
    }

    let _ = tx.send(AskFixJobMsg::Status(
        "creating isolated fix worktree…".into(),
    ));
    let prep = match prepare_fix_worktree(&source.root, &launch.state_dir, &launch.proposal) {
        Ok(p) => p,
        Err(err) => {
            let _ = tx.send(AskFixJobMsg::Failed(err.to_string()));
            return;
        }
    };

    let _ = tx.send(AskFixJobMsg::WorktreeReady {
        worktree_path: prep.worktree_path.clone(),
        branch: prep.branch.clone(),
    });

    let sim_store = morpheus_runtime::SimStore::new(&launch.state_dir);
    let sim_doc = if sim_store.exists() {
        sim_store.load().ok()
    } else {
        None
    };
    let prompt = build_fix_worker_prompt_with_sim(
        &prep.worktree_path,
        &launch.proposal,
        &launch.diagnostic_summary,
        sim_doc.as_ref(),
    );
    let worker_cfg = build_fix_worker_config(&launch);

    match run_ask_fix_worker(&prep, &launch.proposal, &prompt, &worker_cfg, &cancel) {
        Ok(res) => {
            let mem = morpheus_runtime::MemoryStore::open(&launch.state_dir).ok();
            let policy_label = format!("{}/{}", launch.harness, launch.model);
            if let Err(err) = record_ask_fix_to_sim(
                &sim_store,
                mem.as_ref(),
                &launch.proposal,
                &res,
                &policy_label,
            ) {
                morpheus_runtime::record_runtime_error(Some("ask fix SIM backfill"), &err);
            }
            let _ = tx.send(AskFixJobMsg::Finished(Box::new(res)));
        }
        Err(RuntimeError::Cancelled) => {
            let _ = tx.send(AskFixJobMsg::Cancelled);
        }
        Err(err) => {
            let _ = tx.send(AskFixJobMsg::Failed(err.to_string()));
        }
    }
}

// ---------------------------------------------------------------------------
// Ephemeral Read-Only `/ask` Overlay State
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(super) struct AskTurn {
    pub question: String,
    pub answer: String,
    pub note: Option<String>,
    pub is_error: bool,
    pub proposal: Option<BugFixProposal>,
}

#[derive(Debug, Clone)]
pub(super) struct FixConfirmState {
    pub proposal: BugFixProposal,
    pub target_repo_label: String,
    pub branch_preview: String,
    pub drafted_from_qa: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AskOverlayAction {
    None,
    Close,
    LaunchFix(BugFixProposal),
    CancelFixJob,
    HandoffBug(String),
    Toast(String),
}

enum AskWorkerMsg {
    Status(String),
    ResetStream,
    ThoughtChunk(String),
    ToolStart { name: String, detail: String },
    ToolEnd { name: String, ok: bool },
    TextChunk(String),
    SourceResolved(MorpheusSource),
    Done { answer: String, note: String },
    Error(String),
    Cancelled,
}

pub(super) struct AskOverlay {
    pub(super) config: AskRunConfig,
    pub(super) build_info: BuildInfo,
    pub(super) morpheus_source: Option<MorpheusSource>,
    pub(super) turns: Vec<AskTurn>,
    pub(super) in_flight_question: Option<String>,
    pub(super) live_text: String,
    live_text_truncated: bool,
    pub(super) live_thought: String,
    live_thought_chars: usize,
    live_tool_calls: usize,
    active_tool_calls: usize,
    last_tool_label: Option<String>,
    pub(super) live_status: Option<String>,
    pub(super) busy_since: Option<Instant>,
    worker_rx: Option<Receiver<AskWorkerMsg>>,
    worker_thread: Option<JoinHandle<()>>,
    pub(super) cancel_flag: Arc<AtomicBool>,
    acp_cancel: Arc<Mutex<Option<AcpCancelHandle>>>,
    source_fetch_rx: Option<Receiver<Result<MorpheusSource, String>>>,
    source_fetch_thread: Option<JoinHandle<()>>,
    source_fetch_cancel: Arc<AtomicBool>,
    source_probe_rx: Option<Receiver<Option<MorpheusSource>>>,
    source_probe_thread: Option<JoinHandle<()>>,
    retired_threads: Vec<JoinHandle<()>>,
    pub(super) latest_proposal: Option<BugFixProposal>,
    pub(super) confirm_fix: Option<FixConfirmState>,
    pub(super) input: String,
    pub(super) cursor: usize,
    pub(super) scroll: usize,
    pub(super) auto_scroll: bool,
    pub(super) last_max_scroll: usize,
    pub(super) last_viewport_height: usize,
    pub(super) notice: Option<(String, bool)>,
    composer_focused: bool,
}

impl AskOverlay {
    pub(super) fn open(config: AskRunConfig) -> Self {
        let (probe_tx, probe_rx) = mpsc::channel();
        let probe_dir = config.dir.clone();
        let source_probe_thread = std::thread::Builder::new()
            .name("morpheus-ask-probe".into())
            .spawn(move || {
                let _ = probe_tx.send(resolve_morpheus_source(Some(&probe_dir)));
            })
            .ok();
        let source_probe_rx = source_probe_thread.as_ref().map(|_| probe_rx);
        Self {
            config,
            build_info: BuildInfo::current(),
            morpheus_source: None,
            turns: Vec::new(),
            in_flight_question: None,
            live_text: String::new(),
            live_text_truncated: false,
            live_thought: String::new(),
            live_thought_chars: 0,
            live_tool_calls: 0,
            active_tool_calls: 0,
            last_tool_label: None,
            live_status: None,
            busy_since: None,
            worker_rx: None,
            worker_thread: None,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            acp_cancel: Arc::new(Mutex::new(None)),
            source_fetch_rx: None,
            source_fetch_thread: None,
            source_fetch_cancel: Arc::new(AtomicBool::new(false)),
            source_probe_rx,
            source_probe_thread,
            retired_threads: Vec::new(),
            latest_proposal: None,
            confirm_fix: None,
            input: String::new(),
            cursor: 0,
            scroll: 0,
            auto_scroll: true,
            last_max_scroll: 0,
            last_viewport_height: 12,
            notice: None,
            composer_focused: true,
        }
    }

    fn reap_finished_threads(&mut self) {
        if self.worker_thread.as_ref().is_some_and(|h| h.is_finished()) {
            if let Some(h) = self.worker_thread.take() {
                let _ = h.join();
            }
        }
        if self
            .source_fetch_thread
            .as_ref()
            .is_some_and(|h| h.is_finished())
        {
            if let Some(h) = self.source_fetch_thread.take() {
                let _ = h.join();
            }
        }
        if self
            .source_probe_thread
            .as_ref()
            .is_some_and(|h| h.is_finished())
        {
            if let Some(h) = self.source_probe_thread.take() {
                let _ = h.join();
            }
        }
        let mut remaining = Vec::new();
        for h in self.retired_threads.drain(..) {
            if h.is_finished() {
                let _ = h.join();
            } else {
                remaining.push(h);
            }
        }
        self.retired_threads = remaining;
    }

    fn append_live_chunk(
        live_text: &mut String,
        live_text_truncated: &mut bool,
        chunk: &str,
    ) -> bool {
        if *live_text_truncated || chunk.is_empty() {
            return false;
        }
        let content_cap = MAX_ASK_LIVE_TEXT_BYTES.saturating_sub(ASK_TRUNCATED_MARKER.len());
        if live_text.len() + chunk.len() <= content_cap {
            live_text.push_str(chunk);
            return true;
        }
        let remaining = content_cap.saturating_sub(live_text.len());
        if remaining > 0 {
            live_text.push_str(truncate_utf8_prefix(chunk, remaining));
        }
        live_text.push_str(ASK_TRUNCATED_MARKER);
        *live_text_truncated = true;
        true
    }

    fn append_live_thought(
        live_thought: &mut String,
        live_thought_chars: &mut usize,
        chunk: &str,
    ) -> bool {
        if chunk.is_empty() {
            return false;
        }
        *live_thought_chars = live_thought_chars.saturating_add(chunk.chars().count());
        live_thought.push_str(chunk);
        if live_thought.len() > MAX_ASK_LIVE_THOUGHT_BYTES {
            let mut drop_to = live_thought.len() - MAX_ASK_LIVE_THOUGHT_BYTES;
            while drop_to < live_thought.len() && !live_thought.is_char_boundary(drop_to) {
                drop_to += 1;
            }
            live_thought.drain(0..drop_to);
        }
        true
    }

    fn reset_live_progress(&mut self) {
        self.live_thought.clear();
        self.live_thought_chars = 0;
        self.live_tool_calls = 0;
        self.active_tool_calls = 0;
        self.last_tool_label = None;
    }

    fn format_thinking_status(&self) -> String {
        let chars_badge = format_compact_chars(self.live_thought_chars);
        if self.live_tool_calls > 0 {
            let calls_word = if self.live_tool_calls == 1 {
                "read"
            } else {
                "reads"
            };
            if let Some(last) = self.last_tool_label.as_deref() {
                format!(
                    "read-only · thinking ({} {calls_word} · {chars_badge}) · last: {last}",
                    self.live_tool_calls
                )
            } else {
                format!(
                    "read-only · thinking ({} {calls_word} · {chars_badge})",
                    self.live_tool_calls
                )
            }
        } else {
            format!("read-only · thinking ({chars_badge})")
        }
    }

    pub(super) fn is_busy(&self) -> bool {
        self.worker_rx.is_some() || self.source_fetch_rx.is_some()
    }

    pub(super) fn source_badge(&self) -> &'static str {
        if self.source_fetch_rx.is_some() {
            return "source: fetching…";
        }
        match self.morpheus_source.as_ref().map(|s| s.kind) {
            Some(MorpheusSourceKind::EnvOverride) => "source: env",
            Some(MorpheusSourceKind::Workspace) => "source: workspace",
            Some(MorpheusSourceKind::Cache) => "source: cache",
            Some(MorpheusSourceKind::BuildWorkspaceRoot) => "source: build",
            None => "tier1-only",
        }
    }

    /// Submit a question to the isolated read-only `/ask` worker thread.
    pub(super) fn submit_question(&mut self, question: String) {
        let trimmed = question.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        if self.worker_rx.is_some() {
            self.notice = Some((
                "wait for the current reply or press Esc to cancel".to_string(),
                false,
            ));
            return;
        }

        self.reap_finished_threads();
        if let Some(prev) = self.worker_thread.take() {
            self.retired_threads.push(prev);
        }

        // Fresh cancellation handles for this turn.
        self.cancel_flag = Arc::new(AtomicBool::new(false));
        self.acp_cancel = Arc::new(Mutex::new(None));
        self.in_flight_question = Some(trimmed.clone());
        self.live_text.clear();
        self.live_text_truncated = false;
        self.reset_live_progress();
        self.live_status = Some("thinking (read-only)…".to_string());
        self.busy_since = Some(Instant::now());
        self.auto_scroll = true;
        self.notice = None;
        self.confirm_fix = None;
        self.composer_focused = true;

        let history: Vec<AskTurnExcerpt> = self
            .turns
            .iter()
            .flat_map(|t| {
                [
                    AskTurnExcerpt::new("user", t.question.clone()),
                    AskTurnExcerpt::new("assistant", t.answer.clone()),
                ]
            })
            .collect();

        let (tx, rx) = mpsc::channel();
        self.worker_rx = Some(rx);

        let config = self.config.clone();
        let build_info = self.build_info;
        let known_source = self.morpheus_source.clone();
        let cancel_flag = Arc::clone(&self.cancel_flag);
        let acp_cancel = Arc::clone(&self.acp_cancel);

        self.worker_thread = std::thread::Builder::new()
            .name("morpheus-ask-worker".into())
            .spawn(move || {
                run_ask_worker_thread(
                    config,
                    build_info,
                    known_source,
                    history,
                    trimmed,
                    cancel_flag,
                    acp_cancel,
                    tx,
                );
            })
            .ok();
    }

    /// Trigger lazy Morpheus source checkout (`ensure_morpheus_source_checkout`)
    /// strictly off the UI thread.
    pub(super) fn trigger_source_fetch(&mut self) {
        if self.source_fetch_rx.is_some() {
            self.notice = Some(("source checkout already in progress…".into(), true));
            return;
        }
        if let Some(src) = self.morpheus_source.as_ref() {
            self.notice = Some((
                format!(
                    "Morpheus source ready ({}): {}",
                    self.source_badge(),
                    src.root.display()
                ),
                true,
            ));
            return;
        }
        self.reap_finished_threads();
        if let Some(prev) = self.source_fetch_thread.take() {
            self.retired_threads.push(prev);
        }
        self.source_fetch_cancel = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&self.source_fetch_cancel);
        let workspace_dir = self.config.dir.clone();
        let (tx, rx) = mpsc::channel();
        self.source_fetch_rx = Some(rx);
        self.notice = Some((
            "fetching Morpheus source checkout in background…".into(),
            true,
        ));

        self.source_fetch_thread = std::thread::Builder::new()
            .name("morpheus-ask-source".into())
            .spawn(move || {
                let res = ensure_morpheus_source_checkout(Some(&workspace_dir), &cancel)
                    .map_err(|e| e.to_string());
                let _ = tx.send(res);
            })
            .ok();
    }

    /// Cancel any in-flight `/ask` turn or source fetch immediately without
    /// blocking the interactive UI thread, signalling cooperative flags and
    /// terminating any isolated ACP subprocess off-thread.
    pub(super) fn cancel_in_flight(&mut self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.source_fetch_cancel.store(true, Ordering::SeqCst);
        self.reap_finished_threads();

        if let Ok(mut guard) = self.acp_cancel.lock() {
            if let Some(handle) = guard.take() {
                // Terminate off the UI thread so interactive Esc never blocks a frame.
                if let Ok(cancel_thread) = std::thread::Builder::new()
                    .name("morpheus-ask-cancel".into())
                    .spawn(move || {
                        let _ = handle.cancel();
                        handle.terminate();
                    })
                {
                    self.retired_threads.push(cancel_thread);
                }
            }
        }

        if let Some(h) = self.worker_thread.take() {
            self.retired_threads.push(h);
        }
        if let Some(h) = self.source_fetch_thread.take() {
            self.retired_threads.push(h);
        }

        if let Some(question) = self.in_flight_question.take() {
            let partial = std::mem::take(&mut self.live_text);
            self.live_text_truncated = false;
            let answer = if partial.trim().is_empty() {
                "_cancelled_".to_string()
            } else {
                format!("{}\n\n_(cancelled)_", partial.trim_end())
            };
            self.push_turn(AskTurn {
                question,
                answer,
                note: Some("cancelled".to_string()),
                is_error: false,
                proposal: None,
            });
            self.notice = Some(("cancelled in-flight /ask turn".to_string(), false));
        } else if self.source_fetch_rx.is_some() {
            self.notice = Some(("cancelled source fetch".to_string(), false));
        }

        self.worker_rx = None;
        self.source_fetch_rx = None;
        self.live_text_truncated = false;
        self.reset_live_progress();
        self.live_status = None;
        self.busy_since = None;
    }

    /// Apply a completed reply, stripping and parsing any fenced
    /// `morpheus-bug-proposal` JSON block.
    pub(super) fn apply_completed_reply(
        &mut self,
        question: String,
        raw_reply: String,
        note: Option<String>,
        is_error: bool,
    ) {
        let (clean_answer, proposal) = if is_error {
            (raw_reply, None)
        } else {
            parse_bug_proposal(&raw_reply)
        };
        let display_answer = if clean_answer.trim().is_empty() {
            "(no output)".to_string()
        } else {
            clean_answer
        };
        if let Some(prop) = proposal.clone() {
            self.latest_proposal = Some(prop);
            // Put action bar one keypress away while input is empty.
            if self.input.is_empty() {
                self.composer_focused = false;
            }
        }
        self.push_turn(AskTurn {
            question,
            answer: display_answer,
            note,
            is_error,
            proposal,
        });
    }

    fn push_turn(&mut self, mut turn: AskTurn) {
        turn.question = truncate_utf8_with_marker(&turn.question, MAX_ASK_TURN_QUESTION_BYTES);
        turn.answer = truncate_utf8_with_marker(&turn.answer, MAX_ASK_TURN_ANSWER_BYTES);
        self.turns.push(turn);
        if self.turns.len() > MAX_ASK_TURNS_KEPT {
            let overflow = self.turns.len() - MAX_ASK_TURNS_KEPT;
            self.turns.drain(0..overflow);
        }
    }

    /// Non-blocking poll of `/ask` worker, source-probe, and source-fetch channels.
    pub(super) fn poll(&mut self) -> bool {
        let mut changed = false;

        if let Some(rx) = self.source_probe_rx.as_ref() {
            match rx.try_recv() {
                Ok(Some(src)) => {
                    if self.morpheus_source.is_none() {
                        self.morpheus_source = Some(src);
                        changed = true;
                    }
                    self.source_probe_rx = None;
                }
                Ok(None) | Err(TryRecvError::Disconnected) => {
                    self.source_probe_rx = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        if self.worker_rx.is_some() {
            let mut done = false;
            while let Some(recv) = self.worker_rx.as_ref().map(|rx| rx.try_recv()) {
                match recv {
                    Ok(AskWorkerMsg::Status(status)) => {
                        self.live_status = Some(status);
                        changed = true;
                    }
                    Ok(AskWorkerMsg::ResetStream) => {
                        self.live_text.clear();
                        self.live_text_truncated = false;
                        self.reset_live_progress();
                        self.live_status = None;
                        changed = true;
                    }
                    Ok(AskWorkerMsg::ThoughtChunk(chunk)) => {
                        if Self::append_live_thought(
                            &mut self.live_thought,
                            &mut self.live_thought_chars,
                            &chunk,
                        ) {
                            if self.active_tool_calls == 0 {
                                self.live_status = Some(self.format_thinking_status());
                            }
                            changed = true;
                        }
                    }
                    Ok(AskWorkerMsg::ToolStart { name, detail }) => {
                        self.live_tool_calls = self.live_tool_calls.saturating_add(1);
                        self.active_tool_calls = self.active_tool_calls.saturating_add(1);
                        let label = format_ask_tool_label(&name, &detail);
                        self.last_tool_label = Some(label.clone());
                        self.live_status = Some(format!(
                            "read-only · step {} · {label}",
                            self.live_tool_calls
                        ));
                        changed = true;
                    }
                    Ok(AskWorkerMsg::ToolEnd { name, ok }) => {
                        self.active_tool_calls = self.active_tool_calls.saturating_sub(1);
                        if self.active_tool_calls == 0 {
                            let target = self.last_tool_label.as_deref().unwrap_or(name.as_str());
                            let calls_word = if self.live_tool_calls == 1 {
                                "read"
                            } else {
                                "reads"
                            };
                            let phase = if ok {
                                "synthesizing after"
                            } else {
                                "continuing after"
                            };
                            self.live_status = Some(format!(
                                "read-only · {phase} {} {calls_word} (last: {target})…",
                                self.live_tool_calls
                            ));
                        }
                        changed = true;
                    }
                    Ok(AskWorkerMsg::TextChunk(chunk)) => {
                        if Self::append_live_chunk(
                            &mut self.live_text,
                            &mut self.live_text_truncated,
                            &chunk,
                        ) {
                            changed = true;
                        }
                    }
                    Ok(AskWorkerMsg::SourceResolved(src)) => {
                        self.morpheus_source = Some(src);
                        changed = true;
                    }
                    Ok(AskWorkerMsg::Done { answer, note }) => {
                        let question = self.in_flight_question.take().unwrap_or_default();
                        self.live_text.clear();
                        self.live_text_truncated = false;
                        self.reset_live_progress();
                        self.live_status = None;
                        self.busy_since = None;
                        self.apply_completed_reply(question, answer, Some(note), false);
                        done = true;
                        changed = true;
                        break;
                    }
                    Ok(AskWorkerMsg::Error(err)) => {
                        let question = self.in_flight_question.take().unwrap_or_default();
                        self.live_text.clear();
                        self.live_text_truncated = false;
                        self.reset_live_progress();
                        self.live_status = None;
                        self.busy_since = None;
                        self.apply_completed_reply(
                            question,
                            format!("Error: {err}"),
                            Some("error".to_string()),
                            true,
                        );
                        done = true;
                        changed = true;
                        break;
                    }
                    Ok(AskWorkerMsg::Cancelled) => {
                        if let Some(question) = self.in_flight_question.take() {
                            let partial = std::mem::take(&mut self.live_text);
                            self.live_text_truncated = false;
                            let answer = if partial.trim().is_empty() {
                                "_cancelled_".to_string()
                            } else {
                                format!("{}\n\n_(cancelled)_", partial.trim_end())
                            };
                            self.push_turn(AskTurn {
                                question,
                                answer,
                                note: Some("cancelled".to_string()),
                                is_error: false,
                                proposal: None,
                            });
                        }
                        self.live_text_truncated = false;
                        self.reset_live_progress();
                        self.live_status = None;
                        self.busy_since = None;
                        done = true;
                        changed = true;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        if let Some(question) = self.in_flight_question.take() {
                            let partial = std::mem::take(&mut self.live_text);
                            self.live_text_truncated = false;
                            let answer = if partial.trim().is_empty() {
                                "Error: /ask worker terminated unexpectedly".to_string()
                            } else {
                                partial
                            };
                            self.apply_completed_reply(
                                question,
                                answer,
                                Some("disconnected".to_string()),
                                true,
                            );
                        }
                        self.live_text_truncated = false;
                        self.reset_live_progress();
                        self.live_status = None;
                        self.busy_since = None;
                        done = true;
                        changed = true;
                        break;
                    }
                }
            }
            if done {
                self.worker_rx = None;
            }
        }

        if let Some(rx) = self.source_fetch_rx.as_ref() {
            match rx.try_recv() {
                Ok(Ok(src)) => {
                    let path_str = src.root.display().to_string();
                    self.morpheus_source = Some(src);
                    self.source_fetch_rx = None;
                    self.notice = Some((format!("Morpheus source ready: {path_str}"), true));
                    changed = true;
                }
                Ok(Err(err)) => {
                    self.source_fetch_rx = None;
                    self.notice = Some((format!("source fetch failed: {err}"), false));
                    changed = true;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.source_fetch_rx = None;
                    changed = true;
                }
            }
        }

        self.reap_finished_threads();
        changed
    }

    /// Open the explicit opt-in confirmation sub-view for a background worktree fix.
    pub(super) fn open_fix_confirm(&mut self) {
        let (proposal, drafted_from_qa) = if let Some(prop) = self.latest_proposal.clone() {
            (prop, false)
        } else if let Some(last) = self.turns.last() {
            (draft_sanitized_proposal_from_turn(last), true)
        } else {
            self.notice = Some((
                "ask a question first before launching a background fix".to_string(),
                false,
            ));
            return;
        };

        let target_repo_label = match self.morpheus_source.as_ref() {
            Some(src) => format!("{} ({})", src.root.display(), self.source_badge()),
            None => "lazy cache clone (will shallow-clone Morpheus on confirm)".to_string(),
        };
        let slug = preview_slug(&proposal.title);
        self.confirm_fix = Some(FixConfirmState {
            proposal,
            target_repo_label,
            branch_preview: format!("morpheus/ask-fix-{slug}"),
            drafted_from_qa,
        });
        self.notice = None;
    }

    /// Build a sanitized description string for handing off to `/bug` (`ReportPane`).
    pub(super) fn bug_handoff_description(&self) -> String {
        if let Some(prop) = self.latest_proposal.as_ref() {
            let mut desc = format!("{} - {}", prop.title, prop.summary);
            if !prop.repro.is_empty() {
                desc.push_str("\n\nRepro: ");
                desc.push_str(&prop.repro);
            }
            if !prop.files.is_empty() {
                desc.push_str("\n\nCandidate files: ");
                desc.push_str(&prop.files.join(", "));
            }
            return sanitize_text(&desc);
        }
        if let Some(last) = self.turns.last() {
            let q = sanitize_text(last.question.trim());
            let a = sanitize_text(last.answer.trim());
            let a_short: String = a.chars().take(400).collect();
            return format!("{q}\n\n/ask summary: {a_short}");
        }
        "Morpheus issue raised from /ask".to_string()
    }

    pub(super) fn scroll_lines(&mut self, delta: isize) {
        if delta < 0 {
            self.auto_scroll = false;
            self.scroll = self.scroll.saturating_sub(delta.unsigned_abs());
        } else if delta > 0 {
            let next = self
                .scroll
                .saturating_add(delta as usize)
                .min(self.last_max_scroll);
            self.scroll = next;
            if next >= self.last_max_scroll {
                self.auto_scroll = true;
            }
        }
    }

    /// UTF-8-safe paste insertion into the `/ask` inline composer.
    pub(super) fn handle_paste(&mut self, text: &str) {
        if self.confirm_fix.is_some() {
            return;
        }
        let cleaned: String = text
            .chars()
            .map(|ch| match ch {
                '\r' | '\n' | '\t' => ' ',
                c if c.is_control() => ' ',
                c => c,
            })
            .collect();
        if cleaned.is_empty() {
            return;
        }
        self.composer_focused = true;
        self.clamp_cursor();
        self.input.insert_str(self.cursor, &cleaned);
        self.cursor += cleaned.len();
    }

    pub(super) fn handle_key(&mut self, key: KeyEvent, fix_job_running: bool) -> AskOverlayAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        // Explicit opt-in confirmation gate owns all keys while open.
        if self.confirm_fix.is_some() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    if let Some(confirm) = self.confirm_fix.take() {
                        return AskOverlayAction::LaunchFix(confirm.proposal);
                    }
                    return AskOverlayAction::None;
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.confirm_fix = None;
                    self.notice = Some((
                        "background fix cancelled (no worktree created)".into(),
                        true,
                    ));
                    return AskOverlayAction::None;
                }
                _ => return AskOverlayAction::None,
            }
        }

        // Control shortcuts work regardless of composer text.
        if ctrl {
            match key.code {
                KeyCode::Char('f') | KeyCode::Char('F') => {
                    self.open_fix_confirm();
                    return AskOverlayAction::None;
                }
                KeyCode::Char('b') | KeyCode::Char('B') => {
                    return AskOverlayAction::HandoffBug(self.bug_handoff_description());
                }
                KeyCode::Char('s') | KeyCode::Char('S') => {
                    self.trigger_source_fetch();
                    return AskOverlayAction::None;
                }
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    return self.copy_last_answer();
                }
                KeyCode::Char('l') | KeyCode::Char('L') => {
                    self.clear_thread();
                    return AskOverlayAction::None;
                }
                KeyCode::Char('x') | KeyCode::Char('X') if fix_job_running => {
                    return AskOverlayAction::CancelFixJob;
                }
                KeyCode::Char('u') | KeyCode::Char('U') => {
                    if self.input.is_empty() {
                        let half = (self.last_viewport_height / 2).max(4) as isize;
                        self.scroll_lines(-half);
                    } else {
                        self.kill_to_start();
                    }
                    return AskOverlayAction::None;
                }
                KeyCode::Char('d') | KeyCode::Char('D') => {
                    let half = (self.last_viewport_height / 2).max(4) as isize;
                    self.scroll_lines(half);
                    return AskOverlayAction::None;
                }
                KeyCode::Char('w') | KeyCode::Char('W') | KeyCode::Backspace => {
                    self.delete_word_back();
                    return AskOverlayAction::None;
                }
                KeyCode::Char('a') | KeyCode::Char('A') => {
                    self.cursor = 0;
                    return AskOverlayAction::None;
                }
                KeyCode::Char('e') | KeyCode::Char('E') => {
                    self.cursor = self.input.len();
                    return AskOverlayAction::None;
                }
                KeyCode::Char('k') | KeyCode::Char('K') => {
                    self.clamp_cursor();
                    self.input.truncate(self.cursor);
                    return AskOverlayAction::None;
                }
                KeyCode::Char('c') => {
                    if self.is_busy() {
                        self.cancel_in_flight();
                        return AskOverlayAction::None;
                    }
                    return AskOverlayAction::Close;
                }
                _ => {}
            }
        }

        if alt {
            match key.code {
                KeyCode::Left | KeyCode::Char('b') => {
                    self.move_word_left();
                    return AskOverlayAction::None;
                }
                KeyCode::Right | KeyCode::Char('f') => {
                    self.move_word_right();
                    return AskOverlayAction::None;
                }
                KeyCode::Backspace => {
                    self.delete_word_back();
                    return AskOverlayAction::None;
                }
                _ => {}
            }
        }

        match key.code {
            KeyCode::Esc => {
                if self.is_busy() {
                    self.cancel_in_flight();
                    AskOverlayAction::None
                } else {
                    AskOverlayAction::Close
                }
            }
            KeyCode::PageUp => {
                let page = self.last_viewport_height.saturating_sub(2).max(4) as isize;
                self.scroll_lines(-page);
                AskOverlayAction::None
            }
            KeyCode::PageDown => {
                let page = self.last_viewport_height.saturating_sub(2).max(4) as isize;
                self.scroll_lines(page);
                AskOverlayAction::None
            }
            KeyCode::Up if self.input.is_empty() => {
                self.scroll_lines(-2);
                AskOverlayAction::None
            }
            KeyCode::Down if self.input.is_empty() => {
                self.scroll_lines(2);
                AskOverlayAction::None
            }
            KeyCode::Tab => {
                self.composer_focused = !self.composer_focused;
                AskOverlayAction::None
            }
            KeyCode::Enter => {
                let q = self.input.trim().to_string();
                if !q.is_empty() {
                    self.input.clear();
                    self.cursor = 0;
                    self.submit_question(q);
                }
                AskOverlayAction::None
            }
            KeyCode::Backspace => {
                self.backspace();
                AskOverlayAction::None
            }
            KeyCode::Delete => {
                self.delete_forward();
                AskOverlayAction::None
            }
            KeyCode::Left => {
                self.move_left();
                AskOverlayAction::None
            }
            KeyCode::Right => {
                self.move_right();
                AskOverlayAction::None
            }
            KeyCode::Home => {
                self.cursor = 0;
                AskOverlayAction::None
            }
            KeyCode::End => {
                self.cursor = self.input.len();
                AskOverlayAction::None
            }
            KeyCode::Char(ch) if !ctrl && !alt => {
                // Single-letter action bar shortcuts when input is empty:
                // - When a proposal is active (and composer is not explicitly focused),
                //   f/b/s/c/n trigger the proposal card actions directly.
                // - When a background fix job is running and input is empty, x cancels it.
                if self.input.is_empty() {
                    if fix_job_running && matches!(ch, 'x' | 'X') && !self.composer_focused {
                        return AskOverlayAction::CancelFixJob;
                    }
                    if self.latest_proposal.is_some() && !self.composer_focused {
                        match ch {
                            'f' | 'F' => {
                                self.open_fix_confirm();
                                return AskOverlayAction::None;
                            }
                            'b' | 'B' => {
                                return AskOverlayAction::HandoffBug(
                                    self.bug_handoff_description(),
                                );
                            }
                            's' | 'S' => {
                                self.trigger_source_fetch();
                                return AskOverlayAction::None;
                            }
                            'c' | 'C' => {
                                return self.copy_last_answer();
                            }
                            'n' | 'N' => {
                                self.clear_thread();
                                return AskOverlayAction::None;
                            }
                            _ => {}
                        }
                    }
                }
                if !ch.is_control() {
                    self.composer_focused = true;
                    self.clamp_cursor();
                    self.input.insert(self.cursor, ch);
                    self.cursor += ch.len_utf8();
                }
                AskOverlayAction::None
            }
            _ => AskOverlayAction::None,
        }
    }

    fn copy_last_answer(&mut self) -> AskOverlayAction {
        let Some(last) = self.turns.last() else {
            self.notice = Some(("no /ask answer to copy yet".into(), false));
            return AskOverlayAction::None;
        };
        match copy_to_clipboard(&last.answer) {
            Ok(method) => {
                let msg = format!("copied last /ask answer via {method}");
                self.notice = Some((msg.clone(), true));
                AskOverlayAction::Toast(msg)
            }
            Err(err) => {
                let msg = format!("copy failed: {err}");
                self.notice = Some((msg, false));
                AskOverlayAction::None
            }
        }
    }

    fn clear_thread(&mut self) {
        if self.is_busy() {
            self.cancel_in_flight();
        }
        self.turns.clear();
        self.latest_proposal = None;
        self.confirm_fix = None;
        self.scroll = 0;
        self.auto_scroll = true;
        self.composer_focused = true;
        self.notice = Some(("cleared /ask side-thread".into(), true));
    }

    fn clamp_cursor(&mut self) {
        self.cursor = self.cursor.min(self.input.len());
        while self.cursor > 0 && !self.input.is_char_boundary(self.cursor) {
            self.cursor -= 1;
        }
    }

    fn move_left(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        if let Some((idx, _)) = self.input[..self.cursor].char_indices().next_back() {
            self.cursor = idx;
        }
    }

    fn move_right(&mut self) {
        self.clamp_cursor();
        if self.cursor >= self.input.len() {
            return;
        }
        if let Some(ch) = self.input[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    fn move_word_left(&mut self) {
        self.clamp_cursor();
        let before = &self.input[..self.cursor];
        let trimmed = before.trim_end_matches(char::is_whitespace);
        let next = trimmed
            .char_indices()
            .rev()
            .find(|(_, ch)| ch.is_whitespace())
            .map(|(i, ch)| i + ch.len_utf8())
            .unwrap_or(0);
        self.cursor = next;
    }

    fn move_word_right(&mut self) {
        self.clamp_cursor();
        let after = &self.input[self.cursor..];
        let mut iter = after.char_indices().peekable();
        while let Some(&(_, ch)) = iter.peek() {
            if !ch.is_whitespace() {
                break;
            }
            iter.next();
        }
        while let Some(&(idx, ch)) = iter.peek() {
            if ch.is_whitespace() {
                self.cursor += idx;
                return;
            }
            iter.next();
        }
        self.cursor = self.input.len();
    }

    fn backspace(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        if let Some((idx, _)) = self.input[..self.cursor].char_indices().next_back() {
            self.input.drain(idx..self.cursor);
            self.cursor = idx;
        }
    }

    fn delete_forward(&mut self) {
        self.clamp_cursor();
        if self.cursor >= self.input.len() {
            return;
        }
        if let Some(ch) = self.input[self.cursor..].chars().next() {
            self.input.drain(self.cursor..self.cursor + ch.len_utf8());
        }
    }

    fn delete_word_back(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        let end = self.cursor;
        self.move_word_left();
        let start = self.cursor;
        self.input.drain(start..end);
    }

    fn kill_to_start(&mut self) {
        self.clamp_cursor();
        if self.cursor == 0 {
            return;
        }
        self.input.drain(0..self.cursor);
        self.cursor = 0;
    }
}

impl Drop for AskOverlay {
    fn drop(&mut self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
        self.source_fetch_cancel.store(true, Ordering::SeqCst);

        if let Ok(mut guard) = self.acp_cancel.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.cancel();
                handle.terminate();
            }
        }

        self.worker_rx = None;
        self.source_fetch_rx = None;
        self.source_probe_rx = None;

        let mut handles: Vec<JoinHandle<()>> = Vec::new();
        if let Some(h) = self.worker_thread.take() {
            handles.push(h);
        }
        if let Some(h) = self.source_fetch_thread.take() {
            handles.push(h);
        }
        if let Some(h) = self.source_probe_thread.take() {
            handles.push(h);
        }
        handles.append(&mut self.retired_threads);
        join_threads_bounded(&mut handles, DROP_JOIN_BUDGET);
    }
}

fn join_threads_bounded(handles: &mut Vec<JoinHandle<()>>, budget: Duration) {
    let deadline = Instant::now() + budget;
    while !handles.is_empty() {
        let mut still_running = Vec::new();
        for handle in handles.drain(..) {
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                still_running.push(handle);
            }
        }
        *handles = still_running;
        if handles.is_empty() || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn truncate_utf8_with_marker(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes <= ASK_TRUNCATED_MARKER.len() {
        return truncate_utf8_prefix(text, max_bytes).to_string();
    }
    let body_cap = max_bytes - ASK_TRUNCATED_MARKER.len();
    let prefix = truncate_utf8_prefix(text, body_cap);
    let mut out = String::with_capacity(prefix.len() + ASK_TRUNCATED_MARKER.len());
    out.push_str(prefix);
    out.push_str(ASK_TRUNCATED_MARKER);
    out
}

/// Fail-closed read-only check for external native CLI harnesses invoked by `/ask`.
///
/// Accepts a harness only if it has at least one enforceable read-only control:
/// 1. `supports_native_read_only(spec.name)` (documented read-only mode flag), OR
/// 2. non-empty `allowed_tools` paired with a documented `allowed_tools_flag`, OR
/// 3. non-empty `cli_permission_args_for(spec.name, PermissionPosture::Reject)`.
fn ensure_native_cli_ask_read_only_enforceable(
    spec: &HarnessSpec,
    allowed_tools: &[String],
) -> Result<(), String> {
    let has_native_ro = supports_native_read_only(spec.name);
    let has_tool_allowlist =
        !allowed_tools.is_empty() && spec.cli.is_some_and(|cli| cli.allowed_tools_flag.is_some());
    let has_reject_flags =
        !cli_permission_args_for(spec.name, PermissionPosture::Reject).is_empty();
    if has_native_ro || has_tool_allowlist || has_reject_flags {
        Ok(())
    } else {
        Err(format!(
            "refusing /ask on harness '{}': no enforceable read-only mode, tool allowlist, or reject permission flags configured",
            spec.name
        ))
    }
}

// ---------------------------------------------------------------------------
// Isolated Read-Only Worker Execution (Off UI Thread)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn run_ask_worker_thread(
    config: AskRunConfig,
    build_info: BuildInfo,
    mut morpheus_source: Option<MorpheusSource>,
    history: Vec<AskTurnExcerpt>,
    question: String,
    cancel_flag: Arc<AtomicBool>,
    acp_cancel: Arc<Mutex<Option<AcpCancelHandle>>>,
    tx: Sender<AskWorkerMsg>,
) {
    if cancel_flag.load(Ordering::Relaxed) {
        let _ = tx.send(AskWorkerMsg::Cancelled);
        return;
    }

    // Tier 2 lazy source excerpts: strictly off UI thread, bounded, symlink-safe.
    if morpheus_source.is_none() {
        if let Some(resolved) = resolve_morpheus_source(Some(&config.dir)) {
            let _ = tx.send(AskWorkerMsg::SourceResolved(resolved.clone()));
            morpheus_source = Some(resolved);
        }
    }
    let self_knowledge = SelfKnowledge::embedded();
    let source_excerpts = if let Some(src) = morpheus_source.as_ref() {
        if src.kind == MorpheusSourceKind::Workspace
            || looks_morpheus_related(&question, &config.snapshot)
        {
            let _ = tx.send(AskWorkerMsg::Status(
                "searching local Morpheus source (read-only)…".into(),
            ));
            gather_ask_source_excerpts(src, &question, !self_knowledge.is_empty(), &cancel_flag)
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    if cancel_flag.load(Ordering::Relaxed) {
        let _ = tx.send(AskWorkerMsg::Cancelled);
        return;
    }

    let prompt = build_ask_prompt(&AskPromptInput {
        build_info,
        self_knowledge,
        slash_commands_table: &config.slash_commands_table,
        keybindings_summary: &config.keybindings_summary,
        snapshot: &config.snapshot,
        morpheus_source: morpheus_source.as_ref(),
        source_excerpts: &source_excerpts,
        ask_history: &history,
        question: &question,
    });

    // Open a separate ephemeral tab so the main tab's Sight ledger is never mutated.
    let engine = match MorpheusEngine::open_with_profile(
        &config.dir,
        &config.state_dir,
        &config.memory_profile,
        &config.host,
        ASK_EPHEMERAL_TAB,
    ) {
        Ok(e) => e,
        Err(e) => {
            let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
            return;
        }
    };

    let spec = match adapter_for(&config.harness) {
        Ok(s) => s,
        Err(e) => {
            let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
            return;
        }
    };

    let started = Instant::now();

    // 1. Built-in `morpheus`: strictly read-only synthetic RoleProfile + read_only_grant + read_only loop.
    if spec.name == "morpheus" {
        let provider_name = config
            .provider
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("openai");
        let profile = build_read_only_ask_profile(provider_name, &config.model, config.model_tier);
        let policy_axes = match profile.policy_axes() {
            Ok(axes) => axes,
            Err(e) => {
                let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
                return;
            }
        };
        let mut ctx = CallContext::new(
            new_req_id(),
            "morpheus",
            provider_name,
            &config.model,
            config.model_tier,
            policy_axes,
        );
        ctx.policy_epoch = engine.policy_epoch();
        ctx.permission = PermissionPosture::Reject;
        ctx.read_only_planner = true;
        ctx.thinking_effort = config.thinking_level.clone();
        ctx.input_prefix_tokens = ((prompt.len() as u64).saturating_add(3)) / 4;

        let declaration = match profile.declaration_grant(engine.policy_epoch()) {
            Ok(g) => g,
            Err(e) => {
                let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
                return;
            }
        };
        let ws_mask = match workspace_mask(&profile.workspaces) {
            Ok(m) => m,
            Err(e) => {
                let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
                return;
            }
        };
        let grant = read_only_grant(DefaultGrantPolicy::narrow_grant(
            engine.operator_grant(),
            declaration,
            config.model_tier,
            ws_mask,
        ));

        let mut prov_cfg = match ProviderConfig::resolve(&ctx.provider, config.base_url.as_deref())
        {
            Ok(c) => c,
            Err(e) => {
                let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
                return;
            }
        };
        if let Some(env) = config
            .api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            prov_cfg.api_key_env = env.to_string();
        }
        let provider = match provider_for(&prov_cfg) {
            Ok(p) => p,
            Err(e) => {
                let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
                return;
            }
        };

        let _ = tx.send(AskWorkerMsg::Status(
            "morpheus thinking (read-only)…".into(),
        ));
        let req = BuiltinLoopRequest::new(&profile, ctx, grant, &prompt)
            .with_read_only(true)
            .with_dispatch(None)
            .with_cancel(Arc::clone(&cancel_flag));

        let mut sink = AskBuiltinSink { tx: tx.clone() };
        match run_builtin_loop(&engine, req, provider.as_ref(), &mut sink) {
            Ok(res) => {
                let note = format!(
                    "morpheus · read-only · {:.1}s · {} in / {} out",
                    started.elapsed().as_secs_f64(),
                    res.total_input_tokens,
                    res.total_output_tokens
                );
                let _ = tx.send(AskWorkerMsg::Done {
                    answer: res.final_text,
                    note,
                });
            }
            Err(RuntimeError::Cancelled) => {
                let _ = tx.send(AskWorkerMsg::Cancelled);
            }
            Err(e) => {
                let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
            }
        }
        return;
    }

    // 2. ACP harnesses: sight-gated, isolated one-shot AcpSession::spawn with PermissionPosture::Reject.
    if is_acp_harness(spec.name) {
        let provider_name = config
            .provider
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("native");
        let profile = build_read_only_ask_profile(provider_name, &config.model, config.model_tier);
        let raw_axes = match profile.policy_axes() {
            Ok(axes) => axes,
            Err(e) => {
                let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
                return;
            }
        };
        let resolved = resolve_unenforced_axes(spec.capabilities, raw_axes);
        let mut ctx = CallContext::new(
            new_req_id(),
            spec.name,
            provider_name,
            &config.model,
            config.model_tier,
            resolved.policy,
        );
        ctx.policy_epoch = engine.policy_epoch();
        ctx.permission = PermissionPosture::Reject;
        ctx.read_only_planner = true;
        ctx.thinking_effort = config.thinking_level.clone();
        ctx.input_prefix_tokens = ((prompt.len() as u64).saturating_add(3)) / 4;
        ctx.relaxed_axes = resolved.relaxed;

        let declaration = match profile.declaration_grant(engine.policy_epoch()) {
            Ok(g) => g,
            Err(e) => {
                let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
                return;
            }
        };
        let ws_mask = match workspace_mask(&profile.workspaces) {
            Ok(m) => m,
            Err(e) => {
                let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
                return;
            }
        };
        let grant = read_only_grant(DefaultGrantPolicy::narrow_grant(
            engine.operator_grant(),
            declaration,
            config.model_tier,
            ws_mask,
        ));
        let shape = ShapeAccounting {
            prefix_bytes: prompt.len() as u64,
            prefix_tokens: ctx.input_prefix_tokens,
            tools_count: 0,
            tools_bytes: 0,
            request_sha256: sha256_hex(prompt.as_bytes()),
        };
        if let Err(e) = engine.gate_sight(&ctx, grant, spec.name, shape, Vec::new()) {
            let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
            return;
        }

        let _ = tx.send(AskWorkerMsg::Status(format!(
            "starting isolated {} (read-only)…",
            spec.name
        )));
        let (program, args) = acp_launch(spec.name, PermissionPosture::Reject, &config.model);
        let mut session = match AcpSession::spawn(program, &args, &config.dir) {
            Ok(s) => s,
            Err(e) => {
                let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
                return;
            }
        };

        let handle = session.cancel_handle();
        if let Ok(mut guard) = acp_cancel.lock() {
            *guard = Some(handle.clone());
        }
        if cancel_flag.load(Ordering::Relaxed) {
            let _ = handle.cancel();
            handle.terminate();
            let _ = tx.send(AskWorkerMsg::Cancelled);
            return;
        }

        if spec.name == "agy" && !config.model.is_empty() {
            let _ = tx.send(AskWorkerMsg::Status(format!(
                "setting {} model…",
                spec.name
            )));
            if let Some(lvl) = config.thinking_level.as_deref() {
                let suffix = format!("-{lvl}");
                if config.model.ends_with(&suffix) {
                    let _ = session.set_model(&config.model);
                } else {
                    let with_effort = format!("{}{suffix}", config.model);
                    let _ = session.set_model(&with_effort) || session.set_model(&config.model);
                }
            } else {
                let _ = session.set_model(&config.model);
            }
        }

        let _ = tx.send(AskWorkerMsg::Status(format!(
            "{} thinking (read-only)…",
            spec.name
        )));
        let mut denied_tools: Vec<String> = Vec::new();
        let stream_tx = tx.clone();
        let mut res = session.prompt_events_with_images_answering(
            &prompt,
            &[],
            |ev| match ev {
                AcpEvent::Text(chunk) => {
                    let _ = stream_tx.send(AskWorkerMsg::TextChunk(chunk));
                }
                AcpEvent::Thought(chunk) => {
                    let _ = stream_tx.send(AskWorkerMsg::ThoughtChunk(chunk));
                }
                AcpEvent::ToolStart {
                    call_id: _,
                    name,
                    title,
                } => {
                    let _ = stream_tx.send(AskWorkerMsg::ToolStart {
                        name,
                        detail: title,
                    });
                }
                AcpEvent::ToolEnd {
                    call_id: _,
                    name,
                    ok,
                } => {
                    let _ = stream_tx.send(AskWorkerMsg::ToolEnd { name, ok });
                }
                AcpEvent::ResetStream => {
                    let _ = stream_tx.send(AskWorkerMsg::ResetStream);
                }
                AcpEvent::ToolUpdate { .. } | AcpEvent::Commands(_) | AcpEvent::Usage(_) => {}
            },
            // Strictly read-only: explicitly reject every permission request.
            |request| {
                let label = request
                    .tool_name
                    .clone()
                    .unwrap_or_else(|| request.title.clone());
                if !denied_tools.contains(&label) {
                    denied_tools.push(label);
                }
                request.first_reject_answer()
            },
        );

        // Some ACP agents (such as `agy acp`) end the prompt turn with zero
        // assistant output immediately after a tool permission is denied. When
        // that happens and `/ask` was not cancelled, issue a single follow-up
        // on the live session so the model answers without shell/mutating tools.
        if let Ok(ref text) = res {
            if text.trim().is_empty()
                && !denied_tools.is_empty()
                && !cancel_flag.load(Ordering::Relaxed)
                && session.is_alive()
            {
                let _ = tx.send(AskWorkerMsg::Status(format!(
                    "{} answering without shell tools (read-only)…",
                    spec.name
                )));
                let stream_tx_retry = tx.clone();
                match session.prompt_events_with_images_answering(
                    ACP_READ_ONLY_DENIAL_RECOVERY_PROMPT,
                    &[],
                    |ev| match ev {
                        AcpEvent::Text(chunk) => {
                            let _ = stream_tx_retry.send(AskWorkerMsg::TextChunk(chunk));
                        }
                        AcpEvent::Thought(chunk) => {
                            let _ = stream_tx_retry.send(AskWorkerMsg::ThoughtChunk(chunk));
                        }
                        AcpEvent::ToolStart {
                            call_id: _,
                            name,
                            title,
                        } => {
                            let _ = stream_tx_retry.send(AskWorkerMsg::ToolStart {
                                name,
                                detail: title,
                            });
                        }
                        AcpEvent::ToolEnd {
                            call_id: _,
                            name,
                            ok,
                        } => {
                            let _ = stream_tx_retry.send(AskWorkerMsg::ToolEnd { name, ok });
                        }
                        AcpEvent::ResetStream => {
                            let _ = stream_tx_retry.send(AskWorkerMsg::ResetStream);
                        }
                        AcpEvent::ToolUpdate { .. }
                        | AcpEvent::Commands(_)
                        | AcpEvent::Usage(_) => {}
                    },
                    |request| {
                        let label = request
                            .tool_name
                            .clone()
                            .unwrap_or_else(|| request.title.clone());
                        if !denied_tools.contains(&label) {
                            denied_tools.push(label);
                        }
                        request.first_reject_answer()
                    },
                ) {
                    Ok(recovered) => res = Ok(recovered),
                    Err(e) if cancel_flag.load(Ordering::Relaxed) => res = Err(e),
                    Err(_) => {}
                }
            }
        }

        if let Ok(mut guard) = acp_cancel.lock() {
            *guard = None;
        }

        match res {
            Ok(text) => {
                if cancel_flag.load(Ordering::Relaxed) {
                    let _ = tx.send(AskWorkerMsg::Cancelled);
                } else {
                    let _ = engine.record_response_observed(&ctx.request_id, spec.name, 1);
                    let answer = if text.trim().is_empty() && !denied_tools.is_empty() {
                        format!(
                            "_(read-only `/ask` denied tool permission for `{}` and `{}` emitted no reply; ask again without shell commands)_",
                            denied_tools.join("`, `"),
                            spec.name
                        )
                    } else {
                        text
                    };
                    let note = format!(
                        "{} · read-only · {:.1}s",
                        spec.name,
                        started.elapsed().as_secs_f64()
                    );
                    let _ = tx.send(AskWorkerMsg::Done { answer, note });
                }
            }
            Err(_) if cancel_flag.load(Ordering::Relaxed) => {
                let _ = tx.send(AskWorkerMsg::Cancelled);
            }
            Err(e) => {
                let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
            }
        }
        // `session` drops here and reaps the one-shot isolated ACP child.
        return;
    }

    // 3. Native CLI harnesses (`claude`, `codex`, `opencode`, `pi`, etc.):
    //    isolated cancellable streaming run with PermissionPosture::Reject,
    //    read_only_planner = true, read_only_native_tools, and existing_session_id = None.
    let provider_name = config
        .provider
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("native");
    let profile = build_read_only_ask_profile(provider_name, &config.model, config.model_tier);
    let mut policy_axes = match profile.policy_axes() {
        Ok(axes) => axes,
        Err(e) => {
            let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
            return;
        }
    };
    let is_native_cli_path = spec.name != "morpheus" && spec.cli.is_some();
    if spec.tier == AdapterTier::NativeCli || is_native_cli_path {
        policy_axes.receipts = ReceiptsMode::Full;
        policy_axes.edg = EdgMode::Off;
        policy_axes.budget_meter = BudgetMeterMode::Off;
        policy_axes.toolsets = 0;
        policy_axes.prompt_sections = 0;
        policy_axes.freehand = FreehandMode::Off;
    }

    let mut ctx = CallContext::new(
        new_req_id(),
        spec.name,
        provider_name,
        &config.model,
        config.model_tier,
        policy_axes,
    );
    ctx.policy_epoch = engine.policy_epoch();
    ctx.permission = PermissionPosture::Reject;
    ctx.read_only_planner = true;
    ctx.thinking_effort = config.thinking_level.clone();
    ctx.input_prefix_tokens = ((prompt.len() as u64).saturating_add(3)) / 4;

    let declaration = match profile.declaration_grant(engine.policy_epoch()) {
        Ok(g) => g,
        Err(e) => {
            let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
            return;
        }
    };
    let ws_mask = match workspace_mask(&profile.workspaces) {
        Ok(m) => m,
        Err(e) => {
            let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
            return;
        }
    };
    let grant = read_only_grant(DefaultGrantPolicy::narrow_grant(
        engine.operator_grant(),
        declaration,
        config.model_tier,
        ws_mask,
    ));

    let allowed_tools: Vec<String> = if spec.cli.is_some_and(|cli| cli.allowed_tools_flag.is_some())
    {
        read_only_native_tools(spec.name)
            .iter()
            .map(|t| (*t).to_string())
            .collect()
    } else {
        Vec::new()
    };

    if let Err(msg) = ensure_native_cli_ask_read_only_enforceable(spec, &allowed_tools) {
        let _ = tx.send(AskWorkerMsg::Error(msg));
        return;
    }

    let _ = tx.send(AskWorkerMsg::Status(format!(
        "running {} (read-only)…",
        spec.name
    )));
    let stream_tx = tx.clone();
    let mut stream_norm = theme::StreamNormalizer::new();

    match engine.run_native_cli_streaming_cancellable(
        &ctx,
        grant,
        spec.name,
        &prompt,
        &allowed_tools,
        &config.dir,
        None,
        &cancel_flag,
        |line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return;
            }
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                    for ev in super::cli_events::extract_cli_live_events_val(&val) {
                        match ev {
                            super::WorkerMsg::ThoughtChunk(chunk) => {
                                let _ = stream_tx.send(AskWorkerMsg::ThoughtChunk(chunk));
                            }
                            super::WorkerMsg::ToolStart { tool, summary, .. } => {
                                let _ = stream_tx.send(AskWorkerMsg::ToolStart {
                                    name: tool,
                                    detail: summary,
                                });
                            }
                            super::WorkerMsg::ToolEnd { tool, is_error, .. } => {
                                let _ = stream_tx.send(AskWorkerMsg::ToolEnd {
                                    name: tool,
                                    ok: !is_error,
                                });
                            }
                            _ => {}
                        }
                    }
                    if let Some(piece) = stream_norm.push_value(&val) {
                        let _ = stream_tx.send(AskWorkerMsg::TextChunk(piece));
                    }
                    return;
                }
            }
            if let Some(piece) = stream_norm.push_plain_line(line) {
                let _ = stream_tx.send(AskWorkerMsg::TextChunk(piece));
            }
        },
    ) {
        Ok(res) => {
            let _ = tx.send(finalize_ask_cli_result(spec.name, &res, started.elapsed()));
        }
        Err(RuntimeError::Cancelled) => {
            let _ = tx.send(AskWorkerMsg::Cancelled);
        }
        Err(e) => {
            let _ = tx.send(AskWorkerMsg::Error(e.to_string()));
        }
    }
}

fn finalize_ask_cli_result(
    harness: &str,
    res: &morpheus_runtime::NativeCliResult,
    elapsed: std::time::Duration,
) -> AskWorkerMsg {
    let normalized = theme::normalize_harness_prose(harness, &res.stdout);
    let structured_error = theme::extract_structured_error(&res.stdout);
    let stripped_stderr = morpheus_runtime::advisor::strip_ansi_sequences(res.stderr.trim());
    let stderr_clean = stripped_stderr.trim();
    let failed = structured_error.is_some() || res.status_code != Some(0) || res.has_turn_error();
    if failed {
        let err_detail = structured_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| (!stderr_clean.is_empty()).then_some(stderr_clean))
            .map(str::to_string)
            .unwrap_or_else(|| match res.status_code {
                Some(code) => format!("{harness} exited with status {code}"),
                None => format!("{harness} failed"),
            });
        let msg = if normalized.trim().is_empty() {
            err_detail
        } else if normalized.contains(&err_detail) {
            normalized
        } else {
            format!("{normalized}\n\n⚠ {err_detail}")
        };
        return AskWorkerMsg::Error(msg);
    }
    let answer = if normalized.trim().is_empty() && !stderr_clean.is_empty() {
        stderr_clean.to_string()
    } else {
        normalized
    };
    let note = format!("{harness} · read-only · {:.1}s", elapsed.as_secs_f64());
    AskWorkerMsg::Done { answer, note }
}

struct AskBuiltinSink {
    tx: Sender<AskWorkerMsg>,
}

impl EventSink for AskBuiltinSink {
    fn emit(&mut self, event: &BuiltinEvent) {
        match event {
            BuiltinEvent::AssistantDelta { text, .. } => {
                let _ = self.tx.send(AskWorkerMsg::TextChunk(text.clone()));
            }
            BuiltinEvent::ThinkingDelta { text, .. } => {
                let _ = self.tx.send(AskWorkerMsg::ThoughtChunk(text.clone()));
            }
            BuiltinEvent::ToolCall {
                tool, arguments, ..
            } => {
                let detail = extract_builtin_tool_detail(arguments);
                let _ = self.tx.send(AskWorkerMsg::ToolStart {
                    name: tool.clone(),
                    detail,
                });
            }
            BuiltinEvent::ToolResult { tool, is_error, .. } => {
                let _ = self.tx.send(AskWorkerMsg::ToolEnd {
                    name: tool.clone(),
                    ok: !is_error,
                });
            }
            _ => {}
        }
    }
}

fn extract_builtin_tool_detail(args: &serde_json::Value) -> String {
    for key in ["path", "Path", "file_path", "pattern", "query"] {
        if let Some(s) = args.get(key).and_then(serde_json::Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return truncate_single_line(trimmed, 72);
            }
        }
    }
    String::new()
}

fn format_ask_tool_label(name: &str, detail: &str) -> String {
    let name_trim = name.trim();
    let detail_trim = detail.trim();
    if detail_trim.is_empty() || detail_trim.eq_ignore_ascii_case(name_trim) {
        truncate_single_line(name_trim, 80)
    } else if detail_trim.starts_with(name_trim) {
        truncate_single_line(detail_trim, 80)
    } else {
        truncate_single_line(&format!("{name_trim} {detail_trim}"), 80)
    }
}

/// Construct a synthetic strictly read-only [`RoleProfile`] for in-process
/// `/ask` execution: `file` + `search` + `skills` with `repo_read` workspace
/// ONLY (zero `repo_write`, zero `terminal`, zero `dispatch`, zero `mcp`).
pub(super) fn build_read_only_ask_profile(
    provider: &str,
    model: &str,
    model_tier: ModelTier,
) -> RoleProfile {
    let toolsets = vec![
        "file".to_string(),
        "search".to_string(),
        "skills".to_string(),
    ];
    let prompt_sections = vec![
        "identity".to_string(),
        "tool_contract".to_string(),
        "safety".to_string(),
        "workspace".to_string(),
    ];
    RoleProfile {
        role: "ask".to_string(),
        harness: "morpheus".to_string(),
        adapter_tier: ProfileAdapterTier::WireOverlay,
        provider: provider.to_string(),
        base_url: None,
        api_key_env: None,
        model: model.to_string(),
        model_tier: match model_tier {
            ModelTier::Lower => ProfileModelTier::Lower,
            ModelTier::Frontier => ProfileModelTier::Frontier,
        },
        toolsets: toolsets.clone(),
        prompt_sections: prompt_sections.clone(),
        workspaces: vec!["repo_read".to_string()],
        allow_freehand: false,
        allow_handle_receipts: false,
        allow_edg: false,
        allow_budget_meter: false,
        max_output_tokens: Some(4_096),
        policy: PolicyConfig {
            freehand: FreehandCfg::Off,
            toolsets,
            prompt_sections,
            receipts: ReceiptsCfg::Full,
            edg: EdgCfg::Off,
            budget_meter: BudgetMeterCfg::Off,
        },
        barricade: false,
        artifact_schema: None,
    }
}

fn looks_morpheus_related(question: &str, snapshot: &AskSessionSnapshot) -> bool {
    let lower = question.to_ascii_lowercase();
    const HINTS: &[&str] = &[
        "morpheus",
        "tui",
        "slash",
        "keybind",
        "shortcut",
        "harness",
        "acp",
        "worktree",
        "ledger",
        "handoff",
        "permission",
        "profile",
        "modal",
        "composer",
        "clipboard",
        "scroll",
        "paste",
        "flicker",
        "crash",
        "panic",
        "freeze",
        "stall",
        "adapter",
        "mcp",
        "skill",
        "theme",
        "gitview",
        "atlas",
        "autocheck",
        "stash",
        "voice",
        "plan",
        "bug",
        "grant",
        "sight",
        "mark",
        "barricade",
        "role",
        "hook",
        "goal",
        "sandbox",
        "compact",
        "tier",
        "freehand",
        "naked",
        "steer",
        "rewind",
        "undo",
        "checkpoint",
        "edelweiss",
        "verus",
        "sim",
        "crsi",
        "failover",
        "byok",
        "provider",
    ];
    if HINTS.iter().any(|h| lower.contains(h)) {
        return true;
    }
    // Any slash command token like `/resume`, `/undo`, `/model`.
    if question.split_whitespace().any(|tok| {
        tok.starts_with('/')
            && tok.len() >= 2
            && tok[1..]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    }) {
        return true;
    }
    // Recent error/refusal diagnostics also warrant checking Morpheus source.
    snapshot
        .recent_diagnostics
        .iter()
        .any(|ev| ev.kind.eq_ignore_ascii_case("error") || ev.kind.eq_ignore_ascii_case("refusal"))
}

fn draft_sanitized_proposal_from_turn(turn: &AskTurn) -> BugFixProposal {
    let raw_title = sanitize_text(turn.question.trim());
    let title: String = raw_title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_PROPOSAL_TITLE_CHARS)
        .collect();
    let title = if title.is_empty() {
        "Fix Morpheus issue from /ask".to_string()
    } else {
        title
    };
    let summary: String = sanitize_text(turn.answer.trim())
        .chars()
        .take(MAX_PROPOSAL_SUMMARY_CHARS)
        .collect();
    let summary = if summary.is_empty() {
        "Issue identified during /ask investigation.".to_string()
    } else {
        summary
    };
    let repro: String = sanitize_text(turn.question.trim())
        .chars()
        .take(MAX_PROPOSAL_REPRO_CHARS)
        .collect();
    BugFixProposal {
        title,
        summary,
        area: "tui".chars().take(MAX_PROPOSAL_AREA_CHARS).collect(),
        repro,
        files: Vec::new(),
    }
}

fn preview_slug(title: &str) -> String {
    let mut out = String::with_capacity(title.len().min(36));
    let mut prev_dash = false;
    for ch in title.chars() {
        if out.len() >= 36 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "fix".to_string()
    } else {
        trimmed.to_string()
    }
}

// ---------------------------------------------------------------------------
// Ratatui Rendering
// ---------------------------------------------------------------------------

pub(super) fn draw_ask_overlay(
    frame: &mut Frame,
    area: Rect,
    overlay: &mut AskOverlay,
    fix_job: Option<&AskFixJob>,
    tick: usize,
    p: &TuiPalette,
) -> Rect {
    if area.width == 0 || area.height == 0 {
        return Rect::default();
    }
    let w = area.width.saturating_sub(6).clamp(56, 148).min(area.width);
    let h = area.height.saturating_sub(4).clamp(16, 46).min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };

    frame.render_widget(Clear, rect);

    let border_color = if overlay.confirm_fix.is_some() {
        p.warning
    } else {
        p.accent
    };
    let title = format!(
        " /ask · morpheus v{} ({}) ",
        overlay.build_info.version, overlay.build_info.git_short_sha
    );
    let block = Block::default()
        .title(Span::styled(
            title,
            Style::default()
                .fg(border_color)
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color))
        .style(Style::default().bg(p.surface));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    if inner.height < 6 || inner.width < 20 {
        return rect;
    }

    // Header strip (1 line): active harness/model, read-only · ephemeral, source badge.
    let model_short = truncate_single_line(&overlay.config.model, 28);
    let source_badge = overlay.source_badge();
    let header_line = Line::from(vec![
        Span::styled(
            format!(" {}/{} ", overlay.config.harness, model_short),
            Style::default()
                .fg(p.bg)
                .bg(p.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("  ", Style::default().bg(p.surface_alt)),
        Span::styled(
            "read-only · ephemeral",
            Style::default().fg(p.success).bg(p.surface_alt),
        ),
        Span::styled("  ·  ", Style::default().fg(p.muted).bg(p.surface_alt)),
        Span::styled(
            source_badge,
            Style::default().fg(p.accent_alt).bg(p.surface_alt),
        ),
        if overlay.is_busy() {
            let spin = SPINNER_FRAMES[tick % SPINNER_FRAMES.len()];
            let elapsed = overlay
                .busy_since
                .map(|t| format!("  {spin} {:.1}s", t.elapsed().as_secs_f64()))
                .unwrap_or_else(|| format!("  {spin}"));
            Span::styled(elapsed, Style::default().fg(p.warning).bg(p.surface_alt))
        } else {
            Span::styled("", Style::default().bg(p.surface_alt))
        },
    ]);

    if let Some(confirm) = overlay.confirm_fix.as_ref() {
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(6),
                Constraint::Length(2),
            ])
            .split(inner);
        frame.render_widget(
            Paragraph::new(header_line).style(Style::default().bg(p.surface_alt)),
            rows[0],
        );
        draw_confirm_subview(frame, rows[1], confirm, p);
        draw_confirm_footer(frame, rows[2], p);
        return rect;
    }

    let fix_card_h = fix_job.map(fix_job_card_height).unwrap_or(0);
    let proposal_h = if overlay.latest_proposal.is_some() {
        5
    } else {
        0
    };
    let notice_h = if overlay.notice.is_some() { 1 } else { 0 };

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),          // header
            Constraint::Length(fix_card_h), // optional background fix job card
            Constraint::Min(4),             // scrollable transcript
            Constraint::Length(proposal_h), // optional proposal card + action bar
            Constraint::Length(notice_h),   // optional inline notice
            Constraint::Length(3),          // inline follow-up composer
            Constraint::Length(1),          // footer key hints
        ])
        .split(inner);

    frame.render_widget(
        Paragraph::new(header_line).style(Style::default().bg(p.surface_alt)),
        rows[0],
    );

    if let Some(job) = fix_job {
        draw_fix_job_card(frame, rows[1], job, tick, p);
    }

    draw_ask_transcript(frame, rows[2], overlay, tick, p);

    if let Some(proposal) = overlay.latest_proposal.as_ref() {
        draw_proposal_card(frame, rows[3], proposal, p);
    }

    if let Some((msg, ok)) = overlay.notice.as_ref() {
        let color = if *ok { p.success } else { p.warning };
        let line = Line::from(vec![
            Span::styled(" ▸ ", Style::default().fg(color).bg(p.surface_alt)),
            Span::styled(
                truncate_single_line(msg, rows[4].width.saturating_sub(4) as usize),
                Style::default().fg(p.text_dim).bg(p.surface_alt),
            ),
        ]);
        frame.render_widget(
            Paragraph::new(line).style(Style::default().bg(p.surface_alt)),
            rows[4],
        );
    }

    draw_ask_composer(frame, rows[5], overlay, p);
    draw_ask_footer(frame, rows[6], overlay, fix_job, p);

    rect
}

fn draw_ask_transcript(
    frame: &mut Frame,
    area: Rect,
    overlay: &mut AskOverlay,
    tick: usize,
    p: &TuiPalette,
) {
    overlay.last_viewport_height = area.height as usize;
    let width = area.width.max(1);
    let md = Markdown {
        palette: p,
        width,
        details: false,
    };

    let mut lines: Vec<Line<'static>> = Vec::new();
    if overlay.turns.is_empty() && overlay.in_flight_question.is_none() {
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::styled(
                "  Ask anything ",
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "about this project or Morpheus itself.",
                Style::default().fg(p.text),
            ),
        ]));
        lines.push(Line::from(vec![Span::styled(
            "  • Strictly read-only & ephemeral: never mutates your workspace, main transcript, or ledger.",
            Style::default().fg(p.text_dim),
        )]));
        lines.push(Line::from(vec![Span::styled(
            "  • Works even while the main agent turn is busy; loaded with Tier 1 build/docs self-knowledge.",
            Style::default().fg(p.text_dim),
        )]));
        lines.push(Line::from(vec![Span::styled(
            "  • Press Ctrl+S to fetch Morpheus source locally, Ctrl+B for /bug, or Ctrl+F for an isolated fix.",
            Style::default().fg(p.muted),
        )]));
    } else {
        for turn in &overlay.turns {
            lines.push(Line::from(vec![
                Span::styled(
                    " you ",
                    Style::default()
                        .fg(p.bg)
                        .bg(p.accent_alt)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(
                    turn.question.clone(),
                    Style::default().fg(p.text).add_modifier(Modifier::BOLD),
                ),
            ]));
            if turn.is_error {
                lines.push(Line::from(vec![
                    Span::styled("  ▎ ", Style::default().fg(p.error)),
                    Span::styled(turn.answer.clone(), Style::default().fg(p.error)),
                ]));
            } else {
                md.render(&mut lines, &turn.answer);
            }
            if turn.note.is_some() || turn.proposal.is_some() {
                let mut footer = String::from("  · ");
                if let Some(note) = turn.note.as_deref() {
                    footer.push_str(note);
                }
                if let Some(prop) = turn.proposal.as_ref() {
                    if turn.note.is_some() {
                        footer.push_str(" · ");
                    }
                    footer.push_str(&format!("proposal: {}", prop.title));
                }
                lines.push(Line::from(vec![Span::styled(
                    footer,
                    Style::default().fg(p.muted),
                )]));
            }
            lines.push(Line::default());
        }

        if let Some(question) = overlay.in_flight_question.as_ref() {
            lines.push(Line::from(vec![
                Span::styled(
                    " you ",
                    Style::default()
                        .fg(p.bg)
                        .bg(p.accent_alt)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(
                    question.clone(),
                    Style::default().fg(p.text).add_modifier(Modifier::BOLD),
                ),
            ]));
            let spin = SPINNER_FRAMES[tick % SPINNER_FRAMES.len()];
            let status = overlay
                .live_status
                .as_deref()
                .unwrap_or("thinking (read-only)…");
            lines.push(Line::from(vec![
                Span::styled(format!("  {spin} "), Style::default().fg(p.accent)),
                Span::styled(status.to_string(), Style::default().fg(p.text_dim)),
            ]));
            if overlay.live_text.is_empty() && !overlay.live_thought.trim().is_empty() {
                let thought_w = (width as usize).saturating_sub(6).max(16);
                let tail = wrap_thought_tail(&overlay.live_thought, thought_w, 3);
                let last_idx = tail.len().saturating_sub(1);
                for (idx, line_text) in tail.into_iter().enumerate() {
                    let fg = if idx == last_idx { p.text_dim } else { p.muted };
                    lines.push(Line::from(vec![
                        Span::styled("  ▎ ", Style::default().fg(p.accent_alt)),
                        Span::styled(
                            line_text,
                            Style::default().fg(fg).add_modifier(Modifier::ITALIC),
                        ),
                    ]));
                }
            }
            if !overlay.live_text.is_empty() {
                md.render(&mut lines, &overlay.live_text);
            }
        }
    }

    let total_rows: usize = lines
        .iter()
        .map(|l| wrapped_single_line_count(l, width))
        .sum();
    let viewport_h = area.height as usize;
    let max_scroll = total_rows.saturating_sub(viewport_h);
    overlay.last_max_scroll = max_scroll;
    if overlay.auto_scroll || overlay.scroll > max_scroll {
        overlay.scroll = max_scroll;
    }

    let scroll_u16 = overlay.scroll.min(u16::MAX as usize) as u16;
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll_u16, 0))
            .style(Style::default().bg(p.surface)),
        area,
    );
}

fn draw_proposal_card(frame: &mut Frame, area: Rect, proposal: &BugFixProposal, p: &TuiPalette) {
    let max_w = area.width.saturating_sub(6) as usize;
    let block = Block::default()
        .title(Span::styled(
            format!(
                " Morpheus Bug / UX Proposal ({}) ",
                if proposal.area.is_empty() {
                    "morpheus"
                } else {
                    &proposal.area
                }
            ),
            Style::default().fg(p.warning).add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(p.warning))
        .style(Style::default().bg(p.surface_alt));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let files_hint = if proposal.files.is_empty() {
        String::new()
    } else {
        format!(" · {}", proposal.files.join(", "))
    };
    let lines = vec![
        Line::from(vec![
            Span::styled(
                truncate_single_line(&proposal.title, max_w),
                Style::default().fg(p.text).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                truncate_single_line(&files_hint, max_w / 2),
                Style::default().fg(p.code_fg),
            ),
        ]),
        Line::from(vec![Span::styled(
            truncate_single_line(&proposal.summary, max_w),
            Style::default().fg(p.text_dim),
        )]),
        Line::from(vec![
            Span::styled(
                "[f]",
                Style::default().fg(p.warning).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" fix in worktree  ", Style::default().fg(p.text)),
            Span::styled(
                "[b]",
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" /bug report  ", Style::default().fg(p.text)),
            Span::styled(
                "[s]",
                Style::default()
                    .fg(p.accent_alt)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" source  ", Style::default().fg(p.text)),
            Span::styled(
                "[c]",
                Style::default().fg(p.success).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" copy  ", Style::default().fg(p.text)),
            Span::styled(
                "[n]",
                Style::default().fg(p.muted).add_modifier(Modifier::BOLD),
            ),
            Span::styled(" clear", Style::default().fg(p.text_dim)),
        ]),
    ];
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(p.surface_alt)),
        inner,
    );
}

fn fix_job_card_height(job: &AskFixJob) -> u16 {
    match &job.phase {
        AskFixPhase::Preparing | AskFixPhase::Running { .. } => 4,
        AskFixPhase::Done(_) => 7,
        AskFixPhase::Failed(_) | AskFixPhase::Cancelled => 4,
    }
}

fn draw_fix_job_card(frame: &mut Frame, area: Rect, job: &AskFixJob, tick: usize, p: &TuiPalette) {
    let max_w = area.width.saturating_sub(6) as usize;
    let (title_text, border_color) = match &job.phase {
        AskFixPhase::Preparing | AskFixPhase::Running { .. } => {
            let spin = SPINNER_FRAMES[tick % SPINNER_FRAMES.len()];
            (
                format!(
                    " {spin} Background Fix Job ({:.0}s) ",
                    job.started_at.elapsed().as_secs_f64()
                ),
                p.accent,
            )
        }
        AskFixPhase::Done(res) if res.success => (" Background Fix Ready ".to_string(), p.success),
        AskFixPhase::Done(_) | AskFixPhase::Failed(_) => {
            (" Background Fix Failed ".to_string(), p.error)
        }
        AskFixPhase::Cancelled => (" Background Fix Cancelled ".to_string(), p.warning),
    };

    let block = Block::default()
        .title(Span::styled(
            title_text,
            Style::default()
                .fg(border_color)
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color))
        .style(Style::default().bg(p.surface_alt));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines = Vec::new();
    match &job.phase {
        AskFixPhase::Preparing => {
            lines.push(Line::from(vec![Span::styled(
                truncate_single_line(&job.proposal.title, max_w),
                Style::default().fg(p.text).add_modifier(Modifier::BOLD),
            )]));
            lines.push(Line::from(vec![
                Span::styled(
                    truncate_single_line(&job.status_line, max_w.saturating_sub(14)),
                    Style::default().fg(p.text_dim),
                ),
                Span::styled("  [x/Ctrl+X cancel]", Style::default().fg(p.warning)),
            ]));
        }
        AskFixPhase::Running {
            worktree_path,
            branch,
        } => {
            lines.push(Line::from(vec![
                Span::styled("branch: ", Style::default().fg(p.muted)),
                Span::styled(branch.clone(), Style::default().fg(p.accent)),
                Span::styled("  ·  wt: ", Style::default().fg(p.muted)),
                Span::styled(
                    truncate_single_line(&worktree_path.display().to_string(), max_w / 2),
                    Style::default().fg(p.code_fg),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled(
                    truncate_single_line(&job.status_line, max_w.saturating_sub(18)),
                    Style::default().fg(p.text_dim),
                ),
                Span::styled("  [x/Ctrl+X cancel]", Style::default().fg(p.warning)),
            ]));
        }
        AskFixPhase::Done(res) => {
            lines.push(Line::from(vec![
                Span::styled("branch: ", Style::default().fg(p.muted)),
                Span::styled(res.branch.clone(), Style::default().fg(p.accent)),
                Span::styled("  ·  wt: ", Style::default().fg(p.muted)),
                Span::styled(
                    truncate_single_line(&res.worktree_path.display().to_string(), max_w / 2),
                    Style::default().fg(p.code_fg),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled("summary: ", Style::default().fg(p.muted)),
                Span::styled(
                    truncate_single_line(&res.reply_summary, max_w.saturating_sub(10)),
                    Style::default().fg(p.text),
                ),
            ]));
            let diff_first = res
                .diff_stat
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(" | ");
            lines.push(Line::from(vec![
                Span::styled("diff: ", Style::default().fg(p.muted)),
                Span::styled(
                    truncate_single_line(
                        if diff_first.is_empty() {
                            "(no working-tree or branch diff detected)"
                        } else {
                            &diff_first
                        },
                        max_w.saturating_sub(8),
                    ),
                    Style::default().fg(p.text_dim),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled("test: ", Style::default().fg(p.success)),
                Span::styled(
                    truncate_single_line(&res.local_update_command, max_w.saturating_sub(8)),
                    Style::default().fg(p.code_fg),
                ),
            ]));
            lines.push(Line::from(vec![
                Span::styled("pr:   ", Style::default().fg(p.accent_alt)),
                Span::styled(
                    truncate_single_line(&res.pr_command, max_w.saturating_sub(8)),
                    Style::default().fg(p.code_fg),
                ),
            ]));
        }
        AskFixPhase::Failed(err) => {
            lines.push(Line::from(vec![Span::styled(
                truncate_single_line(&job.proposal.title, max_w),
                Style::default().fg(p.text).add_modifier(Modifier::BOLD),
            )]));
            lines.push(Line::from(vec![Span::styled(
                truncate_single_line(err, max_w),
                Style::default().fg(p.error),
            )]));
        }
        AskFixPhase::Cancelled => {
            lines.push(Line::from(vec![Span::styled(
                truncate_single_line(&job.proposal.title, max_w),
                Style::default().fg(p.text_dim),
            )]));
            lines.push(Line::from(vec![Span::styled(
                "Background fix worker cancelled.",
                Style::default().fg(p.warning),
            )]));
        }
    }

    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(p.surface_alt)),
        inner,
    );
}

fn draw_confirm_subview(frame: &mut Frame, area: Rect, confirm: &FixConfirmState, p: &TuiPalette) {
    let prop = &confirm.proposal;
    let mut lines = vec![
        Line::default(),
        Line::from(vec![Span::styled(
            if confirm.drafted_from_qa {
                "  Opt-In Background Bug Fix (Drafted from Latest /ask Turn)"
            } else {
                "  Opt-In Background Bug Fix (Isolated Worktree)"
            },
            Style::default().fg(p.warning).add_modifier(Modifier::BOLD),
        )]),
        Line::default(),
        Line::from(vec![
            Span::styled("  Title:   ", Style::default().fg(p.muted)),
            Span::styled(
                prop.title.clone(),
                Style::default().fg(p.text).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("  Area:    ", Style::default().fg(p.muted)),
            Span::styled(
                if prop.area.is_empty() {
                    "morpheus".to_string()
                } else {
                    prop.area.clone()
                },
                Style::default().fg(p.accent),
            ),
        ]),
        Line::from(vec![
            Span::styled("  Repo:    ", Style::default().fg(p.muted)),
            Span::styled(
                confirm.target_repo_label.clone(),
                Style::default().fg(p.code_fg),
            ),
        ]),
        Line::from(vec![
            Span::styled("  Branch:  ", Style::default().fg(p.muted)),
            Span::styled(
                confirm.branch_preview.clone(),
                Style::default().fg(p.accent_alt),
            ),
        ]),
        Line::default(),
        Line::from(vec![
            Span::styled("  Summary: ", Style::default().fg(p.muted)),
            Span::styled(prop.summary.clone(), Style::default().fg(p.text)),
        ]),
    ];
    if !prop.repro.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("  Repro:   ", Style::default().fg(p.muted)),
            Span::styled(prop.repro.clone(), Style::default().fg(p.text_dim)),
        ]));
    }
    if !prop.files.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("  Files:   ", Style::default().fg(p.muted)),
            Span::styled(prop.files.join(", "), Style::default().fg(p.code_fg)),
        ]));
    }
    lines.push(Line::default());
    lines.push(Line::from(vec![
        Span::styled(
            "  PRIVACY & AUTHORITY NOTICE: ",
            Style::default()
                .fg(p.warning)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "Stripped of user repo content & secrets; loaded with CONTRIBUTING.md + AGENTS.md; runs ONLY in an isolated Morpheus worktree with tool execution enabled; never pushes or opens a PR automatically.",
            Style::default().fg(p.text),
        ),
    ]));

    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .style(Style::default().bg(p.surface)),
        area,
    );
}

fn draw_confirm_footer(frame: &mut Frame, area: Rect, p: &TuiPalette) {
    let lines = vec![Line::from(vec![
        Span::styled(
            " [y / Enter] ",
            Style::default()
                .fg(p.bg)
                .bg(p.success)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            " confirm & launch background worktree fixer   ",
            Style::default().fg(p.text).bg(p.surface_alt),
        ),
        Span::styled(
            " [Esc / n] ",
            Style::default()
                .fg(p.bg)
                .bg(p.warning)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            " cancel (no side effects) ",
            Style::default().fg(p.text_dim).bg(p.surface_alt),
        ),
    ])];
    frame.render_widget(
        Paragraph::new(lines).style(Style::default().bg(p.surface_alt)),
        area,
    );
}

fn draw_ask_composer(frame: &mut Frame, area: Rect, overlay: &mut AskOverlay, p: &TuiPalette) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    overlay.clamp_cursor();
    let border_fg = if overlay.composer_focused || !overlay.input.is_empty() {
        p.accent
    } else {
        p.muted
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_fg))
        .style(Style::default().bg(p.surface_alt));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let prompt_prefix = "› ";
    let available = inner.width.saturating_sub(3) as usize;
    let (visible_text, cursor_cols) = if overlay.input.is_empty() {
        let placeholder = if overlay.is_busy() {
            "reply streaming… press Esc to cancel"
        } else if overlay.latest_proposal.is_some() && !overlay.composer_focused {
            "press f/b/s/c/n for proposal actions, or type a follow-up…"
        } else {
            "ask a question or follow-up (Enter to send)…"
        };
        let line = Line::from(vec![
            Span::styled(
                prompt_prefix,
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                truncate_single_line(placeholder, available),
                Style::default().fg(p.muted),
            ),
        ]);
        frame.render_widget(
            Paragraph::new(line).style(Style::default().bg(p.surface_alt)),
            inner,
        );
        (String::new(), 0usize)
    } else {
        // Horizontal slice around cursor so very long single-line follow-ups stay visible.
        let before_cursor = &overlay.input[..overlay.cursor];
        let before_w = str_display_width(before_cursor);
        let scroll_cols = before_w.saturating_sub(available.saturating_sub(2));
        let mut start_byte = 0usize;
        let mut cols_seen = 0usize;
        if scroll_cols > 0 {
            for (idx, ch) in overlay.input.char_indices() {
                if cols_seen >= scroll_cols {
                    start_byte = idx;
                    break;
                }
                let mut buf = [0u8; 4];
                cols_seen += str_display_width(ch.encode_utf8(&mut buf));
                start_byte = idx + ch.len_utf8();
            }
        }
        let slice = &overlay.input[start_byte..];
        let rel_cursor = overlay.cursor.saturating_sub(start_byte).min(slice.len());
        let vis_cursor_cols = str_display_width(&slice[..rel_cursor]);
        let line = Line::from(vec![
            Span::styled(
                prompt_prefix,
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(slice.to_string(), Style::default().fg(p.text)),
        ]);
        frame.render_widget(
            Paragraph::new(line).style(Style::default().bg(p.surface_alt)),
            inner,
        );
        (slice.to_string(), vis_cursor_cols)
    };
    let _ = visible_text;
    let cx = inner
        .x
        .saturating_add(2)
        .saturating_add(cursor_cols.min(available) as u16)
        .min(inner.x.saturating_add(inner.width.saturating_sub(1)));
    frame.set_cursor_position((cx, inner.y));
}

fn draw_ask_footer(
    frame: &mut Frame,
    area: Rect,
    overlay: &AskOverlay,
    fix_job: Option<&AskFixJob>,
    p: &TuiPalette,
) {
    let mut spans = vec![
        Span::styled(
            " Enter",
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" send · ", Style::default().fg(p.muted)),
        Span::styled(
            "Esc",
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            if overlay.is_busy() {
                " cancel · "
            } else {
                " close · "
            },
            Style::default().fg(p.muted),
        ),
        Span::styled(
            "PgUp/Dn",
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" scroll · ", Style::default().fg(p.muted)),
        Span::styled(
            "Ctrl+F",
            Style::default().fg(p.warning).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" fix · ", Style::default().fg(p.muted)),
        Span::styled(
            "Ctrl+B",
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" /bug · ", Style::default().fg(p.muted)),
        Span::styled(
            "Ctrl+S",
            Style::default()
                .fg(p.accent_alt)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" source · ", Style::default().fg(p.muted)),
        Span::styled(
            "Ctrl+L",
            Style::default().fg(p.muted).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" clear", Style::default().fg(p.muted)),
    ];
    if fix_job.is_some_and(AskFixJob::is_running) {
        spans.push(Span::styled(" · ", Style::default().fg(p.muted)));
        spans.push(Span::styled(
            "Ctrl+X",
            Style::default().fg(p.error).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(" stop fix", Style::default().fg(p.muted)));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(p.surface)),
        area,
    );
}

// ---------------------------------------------------------------------------
// Offline Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn sample_config() -> AskRunConfig {
        AskRunConfig {
            dir: std::env::temp_dir(),
            state_dir: std::env::temp_dir(),
            memory_profile: "default".into(),
            host: "testhost".into(),
            harness: "morpheus".into(),
            model: "test-model".into(),
            model_tier: ModelTier::Frontier,
            provider: Some("openai".into()),
            base_url: None,
            api_key_env: None,
            thinking_level: None,
            slash_commands_table: "/ask  ephemeral side-thread".into(),
            keybindings_summary: "- `alt+?` -> `app.ask`".into(),
            snapshot: AskSessionSnapshot::default(),
        }
    }

    #[test]
    fn synthetic_ask_profile_is_strictly_read_only() {
        let profile = build_read_only_ask_profile("openai", "gpt-5", ModelTier::Frontier);
        assert_eq!(profile.workspaces, vec!["repo_read".to_string()]);
        assert!(!profile.workspaces.contains(&"repo_write".to_string()));
        assert!(!profile.toolsets.contains(&"terminal".to_string()));
        assert!(!profile.toolsets.contains(&"dispatch".to_string()));
        assert!(!profile.toolsets.contains(&"mcp".to_string()));
        assert!(!profile.allow_freehand);
        assert!(profile.policy_axes().is_ok());
        assert!(profile.declaration_grant(1).is_ok());
    }

    #[test]
    fn ask_composer_utf8_editing_and_paste_are_safe() {
        let mut overlay = AskOverlay::open(sample_config());
        overlay.handle_paste("hello 🦀\nworld");
        assert_eq!(overlay.input, "hello 🦀 world");
        assert_eq!(overlay.cursor, overlay.input.len());

        // Move left over "world" (5 chars) so cursor is before 'w'; Ctrl+W deletes "🦀 ".
        for _ in 0..5 {
            overlay.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE), false);
        }
        overlay.handle_key(
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
            false,
        );
        assert_eq!(overlay.input, "hello world");

        // Ctrl+U kills to start when input is non-empty.
        overlay.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE), false);
        overlay.handle_key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            false,
        );
        assert!(overlay.input.is_empty());
        assert_eq!(overlay.cursor, 0);
    }

    #[test]
    fn proposal_card_renders_and_gates_fix_behind_explicit_confirmation() {
        let mut overlay = AskOverlay::open(sample_config());
        let raw_reply = "Found a bug in `/ask` rendering.\n\n\
```morpheus-bug-proposal\n\
{\"title\":\"Fix modal border flicker\",\"summary\":\"Border redraws twice\",\"area\":\"tui\",\"repro\":\"Open /ask\",\"files\":[\"morpheus-cli/src/tui/ask_ui.rs\"]}\n\
```\n";
        overlay.apply_completed_reply(
            "why does the border flicker?".into(),
            raw_reply.into(),
            Some("morpheus · read-only · 0.4s".into()),
            false,
        );

        assert!(overlay.latest_proposal.is_some());
        assert_eq!(overlay.turns[0].answer, "Found a bug in `/ask` rendering.");

        // Render into TestBackend and verify header + proposal card text appear.
        let p = TuiPalette::morpheus();
        let mut terminal = Terminal::new(TestBackend::new(110, 32)).unwrap();
        terminal
            .draw(|f| {
                let area = f.area();
                draw_ask_overlay(f, area, &mut overlay, None, 0, &p);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let screen: String = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            screen.contains("read-only"),
            "missing read-only badge:\n{screen}"
        );
        assert!(
            screen.contains("Fix modal border flicker"),
            "missing proposal title:\n{screen}"
        );

        // Pressing `f` opens confirmation gate WITHOUT launching any job yet.
        let act = overlay.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE), false);
        assert_eq!(act, AskOverlayAction::None);
        assert!(overlay.confirm_fix.is_some());

        // Pressing `Esc` cancels confirmation with zero side effects.
        let act_cancel = overlay.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), false);
        assert_eq!(act_cancel, AskOverlayAction::None);
        assert!(overlay.confirm_fix.is_none());

        // Re-open with `f`, then confirm explicitly with `y` -> LaunchFix returned.
        overlay.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE), false);
        assert!(overlay.confirm_fix.is_some());
        let act_launch =
            overlay.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE), false);
        assert!(matches!(act_launch, AskOverlayAction::LaunchFix(_)));
        assert!(overlay.confirm_fix.is_none());

        // Pressing `b` hands off cleanly to `/bug`.
        let act_bug =
            overlay.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE), false);
        match act_bug {
            AskOverlayAction::HandoffBug(desc) => {
                assert!(desc.contains("Fix modal border flicker"));
            }
            other => panic!("expected HandoffBug, got {other:?}"),
        }
    }

    #[test]
    fn drop_and_esc_cancel_in_flight_ask_flag() {
        let mut overlay = AskOverlay::open(sample_config());
        let flag = Arc::clone(&overlay.cancel_flag);
        let (_tx, rx) = mpsc::channel::<AskWorkerMsg>();
        overlay.worker_rx = Some(rx);
        overlay.in_flight_question = Some("still thinking".into());

        // First Esc cancels in-flight turn without closing overlay.
        assert!(!flag.load(Ordering::Relaxed));
        let act1 = overlay.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), false);
        assert_eq!(act1, AskOverlayAction::None);
        assert!(flag.load(Ordering::Relaxed));
        assert!(!overlay.is_busy());

        // Second Esc when idle requests Close.
        let act2 = overlay.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), false);
        assert_eq!(act2, AskOverlayAction::Close);

        // Drop also sets active cancel flag.
        let overlay2 = AskOverlay::open(sample_config());
        let flag2 = Arc::clone(&overlay2.cancel_flag);
        drop(overlay2);
        assert!(flag2.load(Ordering::Relaxed));
    }

    #[test]
    fn drop_fix_job_sets_cancel_flag() {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let job = AskFixJob {
            proposal: BugFixProposal {
                title: "t".into(),
                summary: "s".into(),
                area: "tui".into(),
                repro: String::new(),
                files: vec![],
            },
            phase: AskFixPhase::Preparing,
            started_at: Instant::now(),
            status_line: "prep".into(),
            rx: None,
            cancel_flag: Arc::clone(&cancel_flag),
            worker_thread: None,
        };
        assert!(!cancel_flag.load(Ordering::Relaxed));
        drop(job);
        assert!(cancel_flag.load(Ordering::Relaxed));
    }

    #[test]
    fn move_word_left_and_delete_word_back_handle_multibyte_unicode_whitespace() {
        // U+00A0 (2-byte NBSP)
        let mut overlay = AskOverlay::open(sample_config());
        overlay.input = "alpha\u{00A0}beta".to_string();
        overlay.cursor = overlay.input.len();
        overlay.move_word_left();
        assert_eq!(overlay.cursor, "alpha\u{00A0}".len());
        assert!(overlay.input.is_char_boundary(overlay.cursor));

        overlay.cursor = overlay.input.len();
        overlay.delete_word_back();
        assert_eq!(overlay.input, "alpha\u{00A0}");
        assert_eq!(overlay.cursor, overlay.input.len());

        // U+3000 (3-byte ideographic space)
        overlay.input = "日本\u{3000}語テスト".to_string();
        overlay.cursor = overlay.input.len();
        overlay.move_word_left();
        assert_eq!(overlay.cursor, "日本\u{3000}".len());
        assert!(overlay.input.is_char_boundary(overlay.cursor));

        overlay.cursor = overlay.input.len();
        overlay.delete_word_back();
        assert_eq!(overlay.input, "日本\u{3000}");
        assert_eq!(overlay.cursor, overlay.input.len());

        // Trailing multi-byte whitespace followed by an earlier multi-byte whitespace
        overlay.input = "one\u{3000}two\u{00A0}\u{3000}".to_string();
        overlay.cursor = overlay.input.len();
        overlay.delete_word_back();
        assert_eq!(overlay.input, "one\u{3000}");
        assert_eq!(overlay.cursor, overlay.input.len());
    }

    #[test]
    fn ask_overlay_open_does_not_resolve_source_synchronously_and_polls_probe() {
        let dir = std::env::temp_dir().join(format!("morpheus-ask-probe-{}", new_req_id()));
        std::fs::create_dir_all(dir.join("morpheus-cli")).unwrap();
        std::fs::create_dir_all(dir.join("morpheus-runtime")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::write(
            dir.join("morpheus-cli/Cargo.toml"),
            "[package]\nname=\"morpheus-cli\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("morpheus-runtime/Cargo.toml"),
            "[package]\nname=\"morpheus-runtime\"\n",
        )
        .unwrap();

        let mut cfg = sample_config();
        cfg.dir = dir.clone();
        let mut overlay = AskOverlay::open(cfg);
        assert!(
            overlay.morpheus_source.is_none(),
            "AskOverlay::open must initialize morpheus_source as None without blocking UI thread"
        );
        assert!(
            !overlay.is_busy(),
            "background source probe should not mark overlay busy"
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        while overlay.morpheus_source.is_none() && Instant::now() < deadline {
            overlay.poll();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            overlay.morpheus_source.is_some(),
            "background probe should populate morpheus_source via poll()"
        );

        drop(overlay);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ask_overlay_bounds_multimegabyte_live_chunks_and_stored_turns() {
        let mut overlay = AskOverlay::open(sample_config());
        let (tx, rx) = mpsc::channel::<AskWorkerMsg>();
        overlay.worker_rx = Some(rx);
        overlay.in_flight_question = Some("q".repeat(20 * 1024));

        // Send 3 MiB of multi-byte UTF-8 streaming chunks.
        let chunk = "🦀hello!".repeat(16 * 1024); // ~160 KiB per chunk
        for _ in 0..20 {
            tx.send(AskWorkerMsg::TextChunk(chunk.clone())).unwrap();
        }
        assert!(overlay.poll());
        assert!(
            overlay.live_text.len() <= MAX_ASK_LIVE_TEXT_BYTES,
            "live_text exceeded cap: {} > {MAX_ASK_LIVE_TEXT_BYTES}",
            overlay.live_text.len()
        );
        assert!(overlay.live_text.ends_with(ASK_TRUNCATED_MARKER));
        assert_eq!(
            overlay.live_text.matches(ASK_TRUNCATED_MARKER).count(),
            1,
            "truncation marker must appear exactly once"
        );

        // Further excess chunks are ignored (live_text stays frozen at cap).
        let snapshot_len = overlay.live_text.len();
        overlay.source_probe_rx = None;
        tx.send(AskWorkerMsg::TextChunk("more excess data".into()))
            .unwrap();
        assert!(!overlay.poll());
        assert_eq!(overlay.live_text.len(), snapshot_len);
        assert_eq!(overlay.live_text.matches(ASK_TRUNCATED_MARKER).count(), 1);

        // Multi-megabyte completed question and answer are clamped UTF-8-safely.
        let huge_q = "🚀".repeat(4 * 1024); // 16 KiB > 8 KiB cap
        let huge_a = "語".repeat(512 * 1024); // 1.5 MiB > 64 KiB cap
        overlay.apply_completed_reply(huge_q, huge_a, Some("note".into()), false);
        let turn = overlay.turns.last().unwrap();
        assert!(turn.question.len() <= MAX_ASK_TURN_QUESTION_BYTES);
        assert!(turn.question.ends_with(ASK_TRUNCATED_MARKER));
        assert_eq!(turn.question.matches(ASK_TRUNCATED_MARKER).count(), 1);
        assert!(turn.answer.len() <= MAX_ASK_TURN_ANSWER_BYTES);
        assert!(turn.answer.ends_with(ASK_TRUNCATED_MARKER));
        assert_eq!(turn.answer.matches(ASK_TRUNCATED_MARKER).count(), 1);
    }

    #[test]
    fn ask_overlay_and_fix_job_drop_join_worker_threads() {
        let exited_overlay = Arc::new(AtomicBool::new(false));
        let exited_overlay_bg = Arc::clone(&exited_overlay);
        {
            let mut overlay = AskOverlay::open(sample_config());
            let flag = Arc::clone(&overlay.cancel_flag);
            overlay.worker_thread = Some(std::thread::spawn(move || {
                while !flag.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                exited_overlay_bg.store(true, Ordering::SeqCst);
            }));
        }
        assert!(
            exited_overlay.load(Ordering::SeqCst),
            "AskOverlay::drop should wait for worker thread to observe cancel and exit"
        );

        let exited_fix = Arc::new(AtomicBool::new(false));
        let exited_fix_bg = Arc::clone(&exited_fix);
        {
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let worker_flag = Arc::clone(&cancel_flag);
            let worker_thread = Some(std::thread::spawn(move || {
                while !worker_flag.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                exited_fix_bg.store(true, Ordering::SeqCst);
            }));
            let _job = AskFixJob {
                proposal: BugFixProposal {
                    title: "t".into(),
                    summary: "s".into(),
                    area: "tui".into(),
                    repro: String::new(),
                    files: vec![],
                },
                phase: AskFixPhase::Preparing,
                started_at: Instant::now(),
                status_line: "prep".into(),
                rx: None,
                cancel_flag,
                worker_thread,
            };
        }
        assert!(
            exited_fix.load(Ordering::SeqCst),
            "AskFixJob::drop should wait for worker thread to observe cancel and exit"
        );
    }

    #[test]
    fn synthetic_ask_profile_exposes_zero_mutating_or_dispatch_tools() {
        let profile = build_read_only_ask_profile("openai", "gpt-5", ModelTier::Frontier);
        let policy = profile.policy_axes().expect("policy_axes must succeed");
        let decl = profile
            .declaration_grant(1)
            .expect("declaration_grant must succeed");
        let grant = read_only_grant(decl);

        let tools = morpheus_runtime::tools::active_tools_with_extensions(grant, policy, &[], &[]);
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
        for forbidden in [
            "write",
            "edit",
            "write_file",
            "edit_file",
            "bash",
            "dispatch",
        ] {
            assert!(
                !names.contains(&forbidden),
                "read-only /ask profile must never expose tool '{forbidden}': {names:?}"
            );
        }
        assert!(names.contains(&"read"));
        assert!(names.contains(&"search"));
    }

    #[test]
    fn native_cli_ask_read_only_gate_refuses_unconstrained_custom_harness() {
        let unconstrained = HarnessSpec {
            name: "unconstrained-custom-cli",
            aliases: &[],
            tier: AdapterTier::NativeCli,
            capabilities: morpheus_core::AdapterCapabilities {
                supports_freehand: false,
                supports_handle_receipts: false,
                supports_edg: false,
                supports_budget_meter: false,
                supports_toolset_restriction: false,
                supports_prompt_section_restriction: false,
            },
            cli: Some(morpheus_runtime::NativeCliSpec {
                program: "unconstrained-custom-cli",
                prefix_args: &[],
                prompt_mode: morpheus_runtime::CliPrompt::Positional,
                suffix_args: &[],
                allowed_tools_flag: None,
                model_flag: None,
                thinking_flag: None,
            }),
        };
        let err = ensure_native_cli_ask_read_only_enforceable(&unconstrained, &[]).unwrap_err();
        assert!(
            err.contains("unconstrained-custom-cli"),
            "error should name refused harness: {err}"
        );

        // Known built-in harnesses with native read-only or allowlist pass.
        for name in ["claude", "codex", "opencode", "reasonix", "pi"] {
            let spec = adapter_for(name).unwrap();
            let allowed: Vec<String> = if spec.cli.is_some_and(|c| c.allowed_tools_flag.is_some()) {
                read_only_native_tools(spec.name)
                    .iter()
                    .map(|t| (*t).to_string())
                    .collect()
            } else {
                Vec::new()
            };
            assert!(
                ensure_native_cli_ask_read_only_enforceable(spec, &allowed).is_ok(),
                "expected built-in harness '{name}' to pass read-only gate"
            );
        }
    }

    #[test]
    fn ask_fix_launch_config_propagates_sandbox_mode_to_worker_args() {
        for mode in [SandboxMode::Off, SandboxMode::Auto, SandboxMode::Strict] {
            let launch = AskFixLaunchConfig {
                workspace_dir: PathBuf::from("/tmp/ws"),
                state_dir: PathBuf::from("/tmp/state"),
                proposal: BugFixProposal {
                    title: "Fix bug".into(),
                    area: "runtime".into(),
                    repro: "repro".into(),
                    summary: "summary".into(),
                    files: vec![],
                },
                diagnostic_summary: String::new(),
                harness: "morpheus".into(),
                model: "test-model".into(),
                provider: Some("anthropic".into()),
                sandbox_mode: mode,
            };
            let worker_cfg = build_fix_worker_config(&launch);
            assert_eq!(worker_cfg.sandbox_mode, mode);
            let args = morpheus_runtime::ask::build_fix_worker_args(
                std::path::Path::new("/tmp/wt"),
                "fix it",
                &worker_cfg,
            );
            if mode.is_enabled() {
                let pos = args
                    .iter()
                    .position(|a| a == "--sandbox")
                    .expect("expected --sandbox flag in fix worker args");
                assert_eq!(args.get(pos + 1).map(String::as_str), Some(mode.as_str()));
            } else {
                assert!(!args.iter().any(|a| a == "--sandbox"));
            }
        }
    }

    #[test]
    fn looks_morpheus_related_matches_core_concepts_like_grants_and_marks() {
        let snap = AskSessionSnapshot::default();
        assert!(looks_morpheus_related("what's a sight gate?", &snap));
        assert!(looks_morpheus_related(
            "how do marks and grants work?",
            &snap
        ));
    }

    #[cfg(unix)]
    #[test]
    fn ask_worker_recovers_when_acp_harness_ends_turn_empty_after_permission_denial() {
        use morpheus_runtime::{
            register_custom_harness_manifest, HarnessManifest, HarnessPermissionsManifest,
        };
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("morpheus-ask-acp-rec-{}", new_req_id()));
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).unwrap();

        let script = dir.join("mock_agy_acp.py");
        let reply_log = dir.join("perm_reply.json");
        let script_src = r#"#!/usr/bin/env python3
import json, sys

REPLY_LOG = __REPLY_LOG__
prompt_turn = 0

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        emit({"jsonrpc": "2.0", "id": req_id, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        emit({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": "sess_ask_rec"}})
    elif method == "session/set_model":
        emit({"jsonrpc": "2.0", "id": req_id, "result": {}})
    elif method == "session/prompt":
        prompt_turn += 1
        if prompt_turn == 1:
            emit({
                "jsonrpc": "2.0",
                "id": "perm-1",
                "method": "session/request_permission",
                "params": {
                    "sessionId": "sess_ask_rec",
                    "toolCall": {
                        "toolCallId": "call_1",
                        "name": "run_command",
                        "kind": "execute",
                        "title": "rg -n morpheus",
                    },
                    "options": [
                        {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                        {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
                    ],
                },
            })
            perm_line = sys.stdin.readline().strip()
            with open(REPLY_LOG, "w", encoding="utf-8") as fh:
                fh.write(perm_line)
            # Simulate `agy acp` ending Turn 1 with zero assistant chunks on tool denial.
            emit({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
        else:
            prompt_text = msg["params"]["prompt"][0]["text"]
            assert "[MORPHEUS READ-ONLY]" in prompt_text
            emit({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "sess_ask_rec",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "Morpheus is a fast Rust terminal control plane."},
                    },
                },
            })
            emit({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
"#
        .replace(
            "__REPLY_LOG__",
            &format!("{:?}", reply_log.to_string_lossy().as_ref()),
        );
        std::fs::write(&script, script_src).unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let harness_name = format!("agy-ask-test-{}", new_req_id());
        let manifest_toml = format!(
            "name = {harness_name:?}\n\
             program = {prog:?}\n\
             transport = \"acp\"\n\
             prefix_args = []\n",
            prog = script.to_string_lossy().as_ref()
        );
        let manifest: HarnessManifest = toml::from_str(&manifest_toml).unwrap();
        let _ = HarnessPermissionsManifest::default();
        register_custom_harness_manifest(manifest).unwrap();

        let cfg = AskRunConfig {
            dir: dir.clone(),
            state_dir,
            memory_profile: "default".into(),
            host: "testhost".into(),
            harness: harness_name,
            model: "gemini-4-carbon-high".into(),
            model_tier: ModelTier::Frontier,
            provider: Some("native".into()),
            base_url: None,
            api_key_env: None,
            thinking_level: None,
            slash_commands_table: "- `/learn`  remember a note".into(),
            keybindings_summary: "- `alt+?` -> `app.ask`".into(),
            snapshot: AskSessionSnapshot::default(),
        };

        let (tx, rx) = mpsc::channel();
        run_ask_worker_thread(
            cfg,
            BuildInfo::current(),
            None,
            Vec::new(),
            "what is morpheus?".into(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(None)),
            tx,
        );

        let mut final_answer = None;
        let mut streamed = String::new();
        while let Ok(msg) = rx.recv() {
            match msg {
                AskWorkerMsg::TextChunk(c) => streamed.push_str(&c),
                AskWorkerMsg::Done { answer, .. } => {
                    final_answer = Some(answer);
                    break;
                }
                AskWorkerMsg::Error(e) => panic!("unexpected /ask worker error: {e}"),
                AskWorkerMsg::Cancelled => panic!("unexpected /ask worker cancel"),
                _ => {}
            }
        }

        assert_eq!(
            final_answer.as_deref(),
            Some("Morpheus is a fast Rust terminal control plane.")
        );
        assert_eq!(streamed, "Morpheus is a fast Rust terminal control plane.");

        let perm_reply: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&reply_log).unwrap()).unwrap();
        assert_eq!(perm_reply["result"]["outcome"]["outcome"], "selected");
        assert_eq!(perm_reply["result"]["outcome"]["optionId"], "deny");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ask_overlay_renders_tool_steps_and_streaming_thought_without_stale_done_status() {
        let mut overlay = AskOverlay::open(sample_config());
        let (tx, rx) = mpsc::channel::<AskWorkerMsg>();
        overlay.worker_rx = Some(rx);
        overlay.in_flight_question = Some("what does the sight gate do?".into());

        tx.send(AskWorkerMsg::ToolStart {
            name: "read_file".into(),
            detail: "morpheus-core/src/sight.rs:L180".into(),
        })
        .unwrap();
        assert!(overlay.poll());
        assert_eq!(
            overlay.live_status.as_deref(),
            Some("read-only · step 1 · read_file morpheus-core/src/sight.rs:L180")
        );

        tx.send(AskWorkerMsg::ToolEnd {
            name: "read_file".into(),
            ok: true,
        })
        .unwrap();
        assert!(overlay.poll());
        let post_tool = overlay.live_status.clone().unwrap_or_default();
        assert!(!post_tool.contains("read_file done"), "{post_tool}");
        assert!(post_tool.contains("1 read"), "{post_tool}");
        assert!(post_tool.contains("sight.rs"), "{post_tool}");

        tx.send(AskWorkerMsg::ThoughtChunk(
            "Checking SightPolicy refusal priority and StalePolicy refusal.".into(),
        ))
        .unwrap();
        assert!(overlay.poll());

        let p = TuiPalette::morpheus();
        let mut terminal = Terminal::new(TestBackend::new(110, 28)).unwrap();
        terminal
            .draw(|f| {
                let area = f.area();
                draw_ask_overlay(f, area, &mut overlay, None, 0, &p);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        let screen: String = (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            screen.contains("Checking SightPolicy refusal priority"),
            "thought preview missing:\n{screen}"
        );
        assert!(
            screen.contains("sight.rs"),
            "last tool path missing:\n{screen}"
        );
        assert!(
            !screen.contains("read_file done"),
            "stale read_file done status remained:\n{screen}"
        );
    }

    #[test]
    fn ask_overlay_reset_stream_clears_partial_text_thought_and_tool_state() {
        let mut overlay = AskOverlay::open(sample_config());
        let (tx, rx) = mpsc::channel::<AskWorkerMsg>();
        overlay.worker_rx = Some(rx);
        overlay.in_flight_question = Some("how does reset stream work?".into());

        // Attempt 1 populates tool counts, thought, partial text, and status.
        tx.send(AskWorkerMsg::ToolStart {
            name: "read_file".into(),
            detail: "morpheus-cli/src/tui/ask_ui.rs".into(),
        })
        .unwrap();
        tx.send(AskWorkerMsg::ThoughtChunk(
            "Attempt 1 partial reasoning".into(),
        ))
        .unwrap();
        tx.send(AskWorkerMsg::TextChunk("stale attempt 1 output".into()))
            .unwrap();
        assert!(overlay.poll());
        assert_eq!(overlay.live_text, "stale attempt 1 output");
        assert!(!overlay.live_thought.is_empty());
        assert!(overlay.live_thought_chars > 0);
        assert_eq!(overlay.live_tool_calls, 1);
        assert_eq!(overlay.active_tool_calls, 1);
        assert!(overlay.last_tool_label.is_some());
        assert!(overlay.live_status.is_some());

        // ResetStream clears all Attempt 1 partial state.
        tx.send(AskWorkerMsg::ResetStream).unwrap();
        assert!(overlay.poll());
        assert!(overlay.live_text.is_empty());
        assert!(!overlay.live_text_truncated);
        assert!(overlay.live_thought.is_empty());
        assert_eq!(overlay.live_thought_chars, 0);
        assert_eq!(overlay.live_tool_calls, 0);
        assert_eq!(overlay.active_tool_calls, 0);
        assert!(overlay.last_tool_label.is_none());
        assert!(overlay.live_status.is_none());

        // Attempt 2 streams cleanly without Attempt 1 residue.
        tx.send(AskWorkerMsg::TextChunk("clean attempt 2 output".into()))
            .unwrap();
        assert!(overlay.poll());
        assert_eq!(overlay.live_text, "clean attempt 2 output");
    }

    #[test]
    fn finalize_ask_cli_result_emits_error_on_structured_error_even_with_partial_prose() {
        let zero_metrics = morpheus_core::ShapedMetrics {
            output_prefix_tokens: 0,
            elided_tokens: 0,
        };
        let multistep_err = morpheus_runtime::NativeCliResult {
            request_id: "req-1".into(),
            stdout: [
                r#"{"type":"text","part":{"type":"text","text":"Step 1 partial analysis."}}"#,
                r#"{"type":"error","error":{"message":"429 Rate limit exceeded"}}"#,
            ]
            .join("\n"),
            stderr: String::new(),
            status_code: Some(0),
            metrics: zero_metrics,
        };
        match finalize_ask_cli_result(
            "opencode",
            &multistep_err,
            std::time::Duration::from_millis(500),
        ) {
            AskWorkerMsg::Error(msg) => {
                assert_eq!(msg, "Step 1 partial analysis.\n\n⚠ 429 Rate limit exceeded");
            }
            _ => panic!("expected AskWorkerMsg::Error"),
        }

        // Non-zero exit with stderr also emits AskWorkerMsg::Error, never Done.
        let failed_exit = morpheus_runtime::NativeCliResult {
            request_id: "req-2".into(),
            stdout: String::new(),
            stderr: "invalid API key".into(),
            status_code: Some(1),
            metrics: zero_metrics,
        };
        match finalize_ask_cli_result(
            "claude",
            &failed_exit,
            std::time::Duration::from_millis(200),
        ) {
            AskWorkerMsg::Error(msg) => assert_eq!(msg, "invalid API key"),
            _ => panic!("expected AskWorkerMsg::Error"),
        }

        // Clean success still emits AskWorkerMsg::Done.
        let ok_res = morpheus_runtime::NativeCliResult {
            request_id: "req-3".into(),
            stdout: r#"{"type":"text","part":{"type":"text","text":"Clean answer."}}"#.into(),
            stderr: String::new(),
            status_code: Some(0),
            metrics: zero_metrics,
        };
        match finalize_ask_cli_result("opencode", &ok_res, std::time::Duration::from_secs(1)) {
            AskWorkerMsg::Done { answer, note } => {
                assert_eq!(answer, "Clean answer.");
                assert!(note.contains("opencode · read-only"));
            }
            _ => panic!("expected AskWorkerMsg::Done"),
        }

        // Exit-0 plain Markdown with fenced JSON error example (including list-indented) emits Done.
        let fenced_md_res = morpheus_runtime::NativeCliResult {
            request_id: "req-4".into(),
            stdout: concat!(
                "1. Example:\n",
                "    ```json\n",
                "    {\"type\":\"error\",\"message\":\"example\"}\n",
                "    ```\n",
                "That is the error format."
            )
            .into(),
            stderr: String::new(),
            status_code: Some(0),
            metrics: zero_metrics,
        };
        match finalize_ask_cli_result("codex", &fenced_md_res, std::time::Duration::from_secs(1)) {
            AskWorkerMsg::Done { answer, .. } => {
                assert!(answer.contains("That is the error format."));
            }
            _ => panic!("expected AskWorkerMsg::Done"),
        }

        // Exit-0 recovered transient reconnect notice + agent_message + turn.completed emits Done.
        let recovered_res = morpheus_runtime::NativeCliResult {
            request_id: "req-5".into(),
            stdout: [
                r#"{"type":"error","message":"Reconnecting... 1/5"}"#,
                r#"{"type":"item.completed","item":{"type":"agent_message","text":"Recovered answer."}}"#,
                r#"{"type":"turn.completed","usage":{"input_tokens":12,"output_tokens":4}}"#,
            ]
            .join("\n"),
            stderr: String::new(),
            status_code: Some(0),
            metrics: zero_metrics,
        };
        match finalize_ask_cli_result("codex", &recovered_res, std::time::Duration::from_secs(1)) {
            AskWorkerMsg::Done { answer, .. } => {
                assert_eq!(answer, "Recovered answer.");
            }
            _ => panic!("expected AskWorkerMsg::Done"),
        }

        // Claude multi-step prose + terminal error `result` envelope emits Error with detail.
        let claude_err_res = morpheus_runtime::NativeCliResult {
            request_id: "req-6".into(),
            stdout: [
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Partial analysis."}]}}"#,
                r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"API Error: 529 Overloaded"}"#,
            ]
            .join("\n"),
            stderr: String::new(),
            status_code: Some(0),
            metrics: zero_metrics,
        };
        match finalize_ask_cli_result("claude", &claude_err_res, std::time::Duration::from_secs(1))
        {
            AskWorkerMsg::Error(msg) => {
                assert!(msg.contains("Partial analysis."), "msg={msg:?}");
                assert!(msg.contains("API Error: 529 Overloaded"), "msg={msg:?}");
            }
            _ => panic!("expected AskWorkerMsg::Error"),
        }
    }
}
