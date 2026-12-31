//! Shared plan-turn logic for the TUI and the headless CLI.
//!
//! An external-harness orchestrator has no `dispatch` tool, so it is asked to
//! return one delegation or an explicit plan. Everything in this module is pure or
//! transport-injected: the TUI and `morpheus run --role orchestrator` classify,
//! validate, execute and summarise plans through the same code, so the two
//! front ends cannot drift.
//!
//! Execution deliberately uses one child `morpheus run` per step via
//! [`morpheus_runtime::tools::run_session_dispatch_with_sandbox`], so a
//! cancel flag can kill the running child and stop the plan before the next
//! dispatch. The built-in `dispatch` tool keeps its in-process fast path; plan
//! execution does not borrow it.

pub mod decision;
use crate::commands::CliError;
use morpheus_core::ShapedMetrics;
use morpheus_runtime::plan::{
    execute_plan_with_options, extract_plan, plan_status, render_results_block, validate_plan,
    PlanOutcome, PlanParse, PlanRunOptions, PlanRunner, TeamPlan, WorktreeWaveRecord,
    DEFAULT_PLAN_STEP_TIMEOUT_MS, MAX_PLAN_STEP_TIMEOUT_MS,
};
use morpheus_runtime::team as team_config;
use morpheus_runtime::tools::{delegation_task, run_session_dispatch_with_sandbox, DispatchEvent};
use morpheus_runtime::{
    supports_native_read_only, DispatchConfig, DispatchTarget, InProcessDispatchResult,
    NativeCliResult, PlanJournal, PlanRun, RuntimeError, SandboxMode, SessionLineageRecord,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Where the external-harness orchestrator is in the plan protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlanMode {
    /// No plan turn is active (built-in orchestrator, other roles, or idle).
    #[default]
    Off,
    /// The orchestrator was asked to emit a plan; its reply is classified.
    AwaitingPlan,
    /// An automatic repair turn was dispatched; it classifies like a plan turn
    /// but carries no second preamble (the repair prompt has the instructions).
    Repairing,
    /// The repair budget is exhausted; ask for one direct prose answer. The
    /// reply is a normal assistant answer, never parsed as a plan.
    FinalAnswer,
    /// The plan ran; the reply is a synthesis of the result block.
    Synthesizing,
}

/// What a front end should do with one external orchestrator reply.
#[derive(Debug, Clone, PartialEq)]
pub enum OrchestratorAction {
    None,
    Execute(TeamPlan),
    /// The reply was a plan block that could not be executed. The front end
    /// retries the model automatically, bounded by [`MAX_PLAN_REPAIRS`].
    Repair {
        error: String,
    },
    /// No plan was emitted. That is a valid, non-error answer (or a request
    /// for clarification), so the operator gets a quiet note, not a red schema.
    DirectAnswer,
    SynthesizeOnly,
}

/// How many automatic plan-repair turns are allowed before degrading to the
/// model's last answer.
pub const MAX_PLAN_REPAIRS: u8 = 2;

/// Shown only after a real direct answer arrives following the repair budget.
pub const PLAN_DEGRADED_NOTE: &str = "delegation skipped; answered directly.";

/// Shown when the final direct-answer turn itself produced nothing usable.
pub const PLAN_DEGRADED_FAILED_NOTE: &str =
    "delegated plan skipped; the model did not produce a usable answer";

/// The maximum size of a repair prompt. Matches the core plan task cap.
pub const MAX_PLAN_REPAIR_PROMPT_BYTES: usize = 96 * 1024;

/// Truncate on a UTF-8 boundary without ever exceeding `max_bytes`.
fn truncate_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Build the bounded prompt for one automatic plan repair. It carries the
/// original request, the exact error, and the schema, so the model can fix its
/// own reply without the operator resending anything.
pub fn plan_repair_prompt(original_prompt: &str, error: &str, attempt: u8) -> String {
    let error = truncate_bytes(error, 4 * 1024);
    let header = format!(
        "Your previous reply could not be executed. Return EXACTLY ONE ```morpheus-plan block matching the schema. No prose. This is automatic repair attempt {attempt}/{MAX_PLAN_REPAIRS}; do not ask the user to resend.\n\nError: {error}\n\nSchema:\n{PLAN_SCHEMA_EXAMPLE}\n\nOriginal request:\n"
    );
    let header = truncate_bytes(&header, MAX_PLAN_REPAIR_PROMPT_BYTES);
    let remaining = MAX_PLAN_REPAIR_PROMPT_BYTES.saturating_sub(header.len());
    let original = truncate_bytes(original_prompt, remaining);
    let mut prompt = String::with_capacity(header.len() + original.len());
    prompt.push_str(header);
    prompt.push_str(original);
    prompt
}

/// A final answer is usable only when it is non-empty prose. A plan block is
/// never accepted as the direct answer, even on the final-answer turn.
pub fn final_answer_is_usable(text: &str) -> bool {
    !text.trim().is_empty() && matches!(decision::parse(text), PlanParse::Absent)
}

/// Strip the internal `[config:…]` machine tag before showing a reason to the
/// operator. Matching still uses the tagged string.
pub fn operator_reason(error: &str) -> &str {
    if let Some(rest) = error.strip_prefix("[config:missing-target:implementer] ") {
        rest
    } else if let Some(rest) = error.strip_prefix("[config:missing-target:reviewer] ") {
        rest
    } else {
        error
    }
}

/// Ask for the one prose answer used after the repair budget is exhausted. It
/// must never produce another plan block.
pub fn plan_direct_answer_prompt(original_prompt: &str) -> String {
    let header = "Do not emit a plan block. Answer the user's request directly in prose, or ask one concrete clarifying question. Keep it brief.\n\nOriginal request:\n";
    let remaining = MAX_PLAN_REPAIR_PROMPT_BYTES.saturating_sub(header.len());
    let original = truncate_bytes(original_prompt, remaining);
    format!("{header}{original}")
}

/// The exact `/team` command a configuration error needs. Detects the stable
/// validator tag, not prose. Returns `None` for model-repairable errors.
pub fn plan_missing_target_command(error: &str) -> Option<String> {
    if error.contains("[config:missing-target:implementer]") {
        Some("/team implementer <harness>/<model>".to_string())
    } else if error.contains("[config:missing-target:reviewer]") {
        Some("/team reviewer <harness>/<model>".to_string())
    } else {
        None
    }
}

/// The bounded decision for a plan that failed to parse or validate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanRepairDecision {
    /// Configuration is missing: show the command and stop; never repair-loop.
    Config { command: String },
    /// Dispatch another plan turn with this 1-based attempt number.
    Repair { attempt: u8 },
    /// Budget exhausted: keep the last answer and show one note.
    Degraded,
}

/// Decide whether an unusable plan gets another automatic attempt. Pure so the
/// attempt ladder is tested without a live model or TUI state.
pub fn plan_repair_decision(attempts: u8, error: &str) -> PlanRepairDecision {
    if let Some(command) = plan_missing_target_command(error) {
        return PlanRepairDecision::Config { command };
    }
    if attempts < MAX_PLAN_REPAIRS {
        PlanRepairDecision::Repair {
            attempt: attempts + 1,
        }
    } else {
        PlanRepairDecision::Degraded
    }
}

/// How a finished assistant reply interacts with the plan protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanReplyGate {
    /// This is the reply the plan protocol has been waiting for.
    Classify,
    /// A quota failover already re-dispatched the turn: keep the mode so the
    /// retried reply is classified instead of silently dropping delegation.
    KeepPlanMode,
    /// The turn failed without a retry: end the plan turn without emitting a
    /// misleading "plan blocked" error.
    ClearPlanMode,
    /// Not a plan-protocol turn at all (built-in, other roles, shell, idle).
    Ignore,
}

/// The built-in loop owns a real `dispatch` tool. External harnesses do not.
pub fn is_builtin_harness(harness: &str) -> bool {
    matches!(harness, "morpheus" | "builtin")
}

/// Append bound slots only. The built-in preamble keeps exactly this shape.
fn push_team_roster(lines: &mut Vec<String>, config: &DispatchConfig) {
    if let Some(target) = config.implementer.as_ref() {
        lines.push(format!(
            "- implementer: {} / {}",
            target.harness, target.model
        ));
    }
    if let Some(target) = config.reviewer.as_ref() {
        lines.push(format!("- reviewer: {} / {}", target.harness, target.model));
    }
}

/// External plan-protocol roster. Unlike the built-in preamble, an empty
/// roster gets an actionable hint because the external harness cannot use a
/// `dispatch` tool that does not exist.
fn push_plan_roster(lines: &mut Vec<String>, config: &DispatchConfig) {
    push_team_roster(lines, config);
    if !config.has_any_target() {
        lines.push(
            "- no team targets configured; set /team implementer and /team reviewer first"
                .to_string(),
        );
    }
}

/// The instruction block prepended to an orchestrator turn.
///
/// Non-orchestrators get nothing. A built-in orchestrator gets the historical
/// `dispatch`-tool instructions unchanged. An external harness is told to emit
/// a plan (or, on the second turn, to synthesize the result) because it has no
/// `dispatch` tool and a "switch harness" note would merely block delegation.
pub fn orchestrator_preamble(
    role: &str,
    harness: &str,
    mode: PlanMode,
    config: &DispatchConfig,
) -> Option<String> {
    if role != "orchestrator" {
        return None;
    }
    if is_builtin_harness(harness) {
        let mut team_lines = vec![
            "[MORPHEUS ORCHESTRATOR TEAM]".to_string(),
            "You are the supervisor and you are read-only: do not write files or run shell commands."
                .to_string(),
            "Use the `dispatch` tool to run the implementer, then give the reviewer the implementer result, diff, and test evidence. Compare the reviewer verdict with the implementer report and synthesize from those returned results. If the reviewer returns NEEDS_FIX, dispatch the implementer again with the findings and re-review; if they conflict or the reviewer is blocked, ask the user a concrete question or dispatch a focused follow-up."
                .to_string(),
        ];
        push_team_roster(&mut team_lines, config);
        team_lines.push("---".to_string());
        return Some(team_lines.join("\n"));
    }
    match mode {
        // The shared `synthesis_prompt` already carries the instruction; a
        // second preamble would only drift.
        PlanMode::Synthesizing => None,
        // The repair prompt itself carries the schema and the error.
        PlanMode::Repairing => None,
        // The direct-answer prompt itself carries the instruction.
        PlanMode::FinalAnswer => None,
        PlanMode::Off | PlanMode::AwaitingPlan => {
            let mut lines = vec![
                "[MORPHEUS PLAN PROTOCOL]".to_string(),
                decision::INSTRUCTIONS.to_string(),
            ];
            lines.push("[MORPHEUS TEAM ROSTER]".to_string());
            push_plan_roster(&mut lines, config);
            lines.push(
                "Only for explicitly requested upfront plans, use one ```morpheus-plan block instead: {\"goal\":\"goal\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"task\"}]}"
                    .to_string(),
            );
            lines.push("---".to_string());
            Some(lines.join("\n"))
        }
    }
}

/// Classify an orchestrator reply without touching any front-end state.
///
/// Built-in harnesses get `None` because their `dispatch` tool already did the
/// work. `Off` is also inert so a stale mode can never block a fresh turn.
pub fn classify_orchestrator_reply(
    role: &str,
    harness: &str,
    mode: PlanMode,
    text: &str,
) -> OrchestratorAction {
    if role != "orchestrator" || is_builtin_harness(harness) {
        return OrchestratorAction::None;
    }
    match mode {
        PlanMode::Off => OrchestratorAction::None,
        PlanMode::Synthesizing => OrchestratorAction::SynthesizeOnly,
        // The final answer is a normal assistant reply: never parse it as a
        // plan and never count it as a repair.
        PlanMode::FinalAnswer => OrchestratorAction::DirectAnswer,
        PlanMode::AwaitingPlan | PlanMode::Repairing => match decision::parse(text) {
            PlanParse::Found(plan) => OrchestratorAction::Execute(plan),
            PlanParse::Absent => OrchestratorAction::DirectAnswer,
            PlanParse::Malformed(reason) => OrchestratorAction::Repair { error: reason },
        },
    }
}

/// Decide whether to classify an assistant reply as a plan outcome.
///
/// This is deliberately pure so the failover/failed-turn precedence is unit
/// tested without a live worker.
pub fn plan_reply_gate(
    role: &str,
    harness: &str,
    mode: PlanMode,
    failovered: bool,
    footer_failed: bool,
) -> PlanReplyGate {
    if role != "orchestrator"
        || is_builtin_harness(harness)
        || harness.starts_with("$ ")
        || mode == PlanMode::Off
    {
        return PlanReplyGate::Ignore;
    }
    if failovered {
        // The retry has already been dispatched with the same plan mode.
        return PlanReplyGate::KeepPlanMode;
    }
    if footer_failed {
        return PlanReplyGate::ClearPlanMode;
    }
    PlanReplyGate::Classify
}

/// Presentation tone for a finished plan. Kept independent of the TUI's
/// `SystemTone` so the headless path can share the policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanTone {
    Success,
    Warning,
    Error,
}

/// Tone for the "plan executed" entry: never green for a failed, blocked, or
/// needs-fix plan.
///
/// The mapping goes through [`plan_status`], not the step flags alone: a
/// stopped dispatch with a `failed` status is an error even when no step row
/// itself carries `is_error`.
pub fn plan_outcome_tone(outcome: &PlanOutcome) -> PlanTone {
    match plan_status(outcome) {
        "failed" => PlanTone::Error,
        "blocked" | "needs_fix" | "unverified" => PlanTone::Warning,
        _ => PlanTone::Success,
    }
}

/// Exit code for a finished plan status. Executing every step is success even
/// when no reviewer ran (`unverified`); the distinct status tells a script that
/// the work was not reviewed, while a failed/blocked plan still exits 1.
pub fn plan_exit_code(status: &str) -> i32 {
    if matches!(status, "pass" | "unverified") {
        0
    } else {
        1
    }
}

/// The one synthesis instruction used by both the TUI and the headless CLI.
/// Keeping it here prevents the two front ends from drifting apart.
pub fn synthesis_prompt(block: &str) -> String {
    format!(
        "{block}\n\nSynthesize for the operator: state pass/unverified/needs_fix/blocked/failed plainly, include the reviewer evidence, and do not emit another plan."
    )
}

/// Overlay the `/team` roster on profile-derived fallback targets. A configured
/// slot wins; an empty slot keeps the profile target, exactly like the TUI's
/// `dispatch_config_for_team`.
pub fn team_overrides(fallback: DispatchConfig, team: &team_config::TeamConfig) -> DispatchConfig {
    let target = |member: Option<&team_config::TeamMember>, current: Option<DispatchTarget>| {
        member
            .map(|member| DispatchTarget {
                harness: member.harness.clone(),
                model: member.model.clone(),
                provider: member.provider.clone(),
                base_url: member.base_url.clone(),
                api_key_env: member.api_key_env.clone(),
            })
            .or(current)
    };
    DispatchConfig {
        implementer: target(team.implementer.as_ref(), fallback.implementer),
        reviewer: target(team.reviewer.as_ref(), fallback.reviewer),
        ..fallback
    }
}

/// The exact shape shown back to the operator when a plan is unusable.
const PLAN_SCHEMA_EXAMPLE: &str = r#"```morpheus-plan
{"goal":"what the plan achieves","steps":[{"id":"s1","role":"implementer","task":"self-contained implementation task","depends_on":[]},{"id":"s2","role":"reviewer","task":"audit the implementation and tests","depends_on":["s1"]}],"max_rounds":1}
```"#;

pub fn plan_blocked_message(reason: &str) -> String {
    format!("{reason}\n\nExpected exactly one block:\n{PLAN_SCHEMA_EXAMPLE}")
}

/// One native turn, reduced to what both front ends need. Keeping this type
/// free of engine handles is what makes the orchestration testable with a fake
/// closure and no live model.
#[derive(Debug, Clone)]
pub struct NativeTurn {
    pub request_id: String,
    pub status_code: Option<i32>,
    /// Raw child stdout, exactly as the harness emitted it.
    pub stdout: String,
    /// Assistant text extracted from stdout. Plan blocks are parsed from this,
    /// never from a JSON envelope that merely contains the fence as a string.
    pub text: String,
    pub stderr: String,
    pub metrics: ShapedMetrics,
}

impl NativeTurn {
    /// Marker for a turn that was never dispatched because the plan was
    /// cancelled. Status 1 keeps the overall command non-zero.
    fn cancelled() -> Self {
        Self {
            request_id: String::new(),
            status_code: Some(1),
            stdout: "[cancelled]".to_string(),
            text: "[cancelled]".to_string(),
            stderr: "plan cancelled before synthesis".to_string(),
            metrics: ShapedMetrics {
                output_prefix_tokens: 0,
                elided_tokens: 0,
            },
        }
    }
}

impl From<NativeCliResult> for NativeTurn {
    fn from(result: NativeCliResult) -> Self {
        Self {
            request_id: result.request_id,
            status_code: result.status_code,
            text: result.stdout.clone(),
            stdout: result.stdout,
            stderr: result.stderr,
            metrics: result.metrics,
        }
    }
}

/// The full result of one headless plan round.
#[derive(Debug)]
pub enum OrchestrationResult {
    /// Turn 1 exited non-zero: no plan is classified and no failover exists.
    Failed(NativeTurn),
    /// A turn emitted no plan: the reply is the answer.
    DirectAnswer(NativeTurn),
    /// The repair budget was exhausted and one final direct-answer turn was
    /// attempted. `answered` is false when that turn failed or was empty.
    Skipped {
        last: NativeTurn,
        repairs: u8,
        reason: String,
        answered: bool,
    },
    /// A configuration slot is missing; stop with the exact `/team` command.
    ConfigMissing { last: NativeTurn, reason: String },
    /// The plan ran and a synthesis turn was requested.
    Executed {
        first: NativeTurn,
        outcome: Box<PlanOutcome>,
        synthesis: NativeTurn,
        repairs: u8,
    },
}

impl OrchestrationResult {
    /// Process exit code, following [`plan_exit_code`] for plans.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Failed(_) | Self::ConfigMissing { .. } => 1,
            Self::DirectAnswer(turn) => {
                if turn.status_code == Some(0) {
                    0
                } else {
                    1
                }
            }
            Self::Skipped { last, answered, .. } => {
                if *answered && last.status_code == Some(0) {
                    0
                } else {
                    1
                }
            }
            Self::Executed {
                outcome, synthesis, ..
            } => {
                if plan_exit_code(plan_status(outcome)) == 0 && synthesis.status_code == Some(0) {
                    0
                } else {
                    1
                }
            }
        }
    }
}

/// Shared progress sink. `Arc<Mutex<_>>` keeps it callable from a cloned
/// read-only runner without duplicating the callback.
pub type PlanProgress = Arc<Mutex<Box<dyn FnMut(usize, usize) + Send>>>;

/// Monotonic wave counter so consecutive worktree waves in the same run get
/// distinct directories.
static WORKTREE_WAVE_SEQ: AtomicUsize = AtomicUsize::new(1);

/// Executes plan steps as real, bounded child `morpheus run` processes.
///
/// The plan runner owns no transport and never talks to a model directly; it
/// reuses [`run_dispatch_subprocess`]. Unlike the built-in `dispatch` tool's
/// in-process fast path for native `morpheus` targets, this path intentionally
/// starts a subprocess for every step. That is the correct trade for the
/// headless/TUI orchestrator: a plan must keep running when the supervisor's
/// own CLI has already exited, and per-step isolation keeps child failures
/// attributable.
#[derive(Clone)]
pub struct SubprocessPlanRunner {
    pub workspace: PathBuf,
    pub config: DispatchConfig,
    /// Progress sink; `None` in unit tests and in one-shot headless runs.
    /// Shared behind `Arc<Mutex<_>>` so a parallel read-only wave can clone the
    /// runner without duplicating the sink.
    pub progress: Option<PlanProgress>,
    /// Set by the TUI cancel path (or a test); kills the running child and
    /// stops the plan before the next dispatch.
    pub cancel: Arc<AtomicBool>,
    /// Shared across cloned readers so `r/N` is cumulative, not per-clone.
    pub dispatched: Arc<AtomicUsize>,
    pub total_steps: usize,
    /// Profile store used to create durable runs. `None` in unit tests and
    /// one-shot callers that opt out of persistence.
    pub state_dir: Option<PathBuf>,
    /// Attached durable run. A resumed runner already has this set.
    pub journal: Option<PlanJournal>,
    /// Active isolated worktree wave for opt-in Stage 2 parallel writers.
    pub worktree_wave: Arc<Mutex<Option<morpheus_runtime::WorktreeWave>>>,
    /// Active OS sandbox posture propagated to every dispatched child process.
    pub sandbox_mode: SandboxMode,
}

impl PlanRunner for SubprocessPlanRunner {
    fn dispatch(
        &mut self,
        role: &str,
        task: &str,
        timeout_ms: u64,
    ) -> morpheus_runtime::Result<InProcessDispatchResult> {
        self.dispatch_with_id(None, role, task, timeout_ms)
    }

    fn dispatch_step(
        &mut self,
        step: &morpheus_runtime::plan::PlanStep,
        task: &str,
        timeout_ms: u64,
    ) -> morpheus_runtime::Result<InProcessDispatchResult> {
        self.dispatch_with_id(Some(step), &step.role, task, timeout_ms)
    }

    fn graph_snapshot(
        &mut self,
        revision: usize,
    ) -> morpheus_runtime::Result<Option<morpheus_runtime::GraphSnapshot>> {
        let Some(journal) = &self.journal else {
            return Ok(None);
        };
        let snapshot = journal.graph_snapshot(revision)?;
        if let Some(graph) = &snapshot {
            self.total_steps = graph.plan.steps.len();
        }
        Ok(snapshot)
    }

    fn graph_changed(&self, revision: usize) -> bool {
        self.journal
            .as_ref()
            .is_some_and(|journal| journal.graph_revision() != revision)
    }

    fn completed_step_outcome(
        &self,
        step: &morpheus_runtime::plan::PlanStep,
    ) -> Option<morpheus_runtime::plan::StepOutcome> {
        self.journal
            .as_ref()
            .and_then(|journal| journal.completed_outcome(&step.id))
    }

    fn record_step_completed(
        &mut self,
        step: &morpheus_runtime::plan::PlanStep,
        outcome: &morpheus_runtime::plan::StepOutcome,
    ) {
        if let Some(journal) = self.journal.as_ref() {
            let _ = journal.update(|run| run.record_completed(step, outcome));
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    fn supports_read_only(&self) -> bool {
        // A parallel wave offers a clone-wide guarantee: only a built-in child
        // can enforce `--read-only` by narrowing its own grant for every
        // caller. An external harness serializes instead.
        self.config
            .target("reviewer")
            .is_some_and(|target| matches!(target.harness.as_str(), "morpheus" | "builtin"))
    }

    fn supports_step_read_only(&self) -> bool {
        // One sequential reviewer step may still use an external harness's own
        // native read-only mode (claude/codex/opencode/reasonix). The child is
        // a `morpheus run --read-only` process, which now selects that mode;
        // a target without one (pi, agy, custom) keeps the serialized hint.
        self.config
            .target("reviewer")
            .is_some_and(|target| supports_native_read_only(&target.harness))
    }

    fn supports_worktree_isolation(&self) -> bool {
        self.worktree_isolation_unavailable_reason().is_none()
    }

    fn worktree_isolation_unavailable_reason(&self) -> Option<String> {
        check_worktree_isolation_unavailable(&self.workspace)
    }

    fn begin_worktree_wave(&mut self) -> std::result::Result<(), String> {
        let state_dir = self.worktree_state_dir();
        let seq = WORKTREE_WAVE_SEQ.fetch_add(1, Ordering::Relaxed);
        let now_ms = morpheus_runtime::now_unix_ms();
        let pid = std::process::id();
        let wave_id = match self
            .journal
            .as_ref()
            .map(|journal| journal.run_id())
            .filter(|id| !id.is_empty())
        {
            Some(run_id) => format!("{run_id}-{now_ms}-p{pid}-w{seq}"),
            None => format!("{now_ms}-p{pid}-w{seq}"),
        };
        let wave = morpheus_runtime::WorktreeWave::begin(
            &self.workspace,
            &state_dir,
            &self.config.tab,
            &wave_id,
        )
        .map_err(|err| err.to_string())?;
        let mut guard = self
            .worktree_wave
            .lock()
            .map_err(|_| "worktree wave lock poisoned".to_string())?;
        if let Some(mut previous) = guard.replace(wave) {
            let preserved = previous.preserved_worktrees();
            previous.finish();
            detach_preserved_worktree_links(&self.workspace, &preserved);
        }
        Ok(())
    }

    fn with_worktree(&self, step_id: &str) -> std::result::Result<(Self, Option<String>), String> {
        let (worktree_id, wt_workspace) = {
            let mut guard = self
                .worktree_wave
                .lock()
                .map_err(|_| "worktree wave lock poisoned".to_string())?;
            let wave = guard
                .as_mut()
                .ok_or_else(|| "worktree wave not initialized".to_string())?;
            wave.prepare_step(step_id).map_err(|err| err.to_string())?
        };
        let mut isolated = self.clone();
        isolated.workspace = wt_workspace;
        Ok((isolated, Some(worktree_id)))
    }

    fn integrate_worktree(
        &mut self,
        step_id: &str,
        worktree_id: &str,
    ) -> std::result::Result<(), String> {
        let mut guard = self
            .worktree_wave
            .lock()
            .map_err(|_| "worktree wave lock poisoned".to_string())?;
        let wave = guard
            .as_mut()
            .ok_or_else(|| "worktree wave not initialized".to_string())?;
        wave.integrate(step_id, worktree_id).map(|_| ())
    }

    fn rollback_worktree_wave(&mut self) -> std::result::Result<(), String> {
        let mut guard = self
            .worktree_wave
            .lock()
            .map_err(|_| "worktree wave lock poisoned".to_string())?;
        if let Some(wave) = guard.as_mut() {
            wave.rollback().map_err(|err| err.to_string())?;
        }
        Ok(())
    }

    fn discard_worktree(&mut self, _step_id: &str, worktree_id: &str) {
        if let Ok(mut guard) = self.worktree_wave.lock() {
            if let Some(wave) = guard.as_mut() {
                wave.discard(worktree_id);
            }
        }
    }

    fn finish_worktree_wave(&mut self) {
        if let Ok(mut guard) = self.worktree_wave.lock() {
            if let Some(mut wave) = guard.take() {
                let preserved = wave.preserved_worktrees();
                wave.finish();
                detach_preserved_worktree_links(&self.workspace, &preserved);
            }
        }
    }

    fn record_worktree_wave(&mut self, record: &WorktreeWaveRecord) {
        if let Some(journal) = self.journal.as_ref() {
            let _ = journal.record_worktree_wave(record.clone());
        }
    }

    fn set_read_only(&mut self, read_only: bool) {
        self.config.read_only = read_only;
    }
}

/// Inspect `workspace` and return an explicit human-readable reason when Stage 2
/// isolated git worktrees cannot be safely created, or `None` when ready.
fn check_worktree_isolation_unavailable(workspace: &std::path::Path) -> Option<String> {
    match std::fs::symlink_metadata(workspace) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Some(
                "workspace directory is a symlink; falling back to sequential execution"
                    .to_string(),
            );
        }
        Err(err) => {
            return Some(format!(
                "workspace directory unavailable ({err}); falling back to sequential execution"
            ));
        }
        Ok(_) => {}
    }

    let toplevel = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(workspace)
        .output();
    let repo_root = match toplevel {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if text.is_empty() {
                return Some(
                    "workspace is not a git repository; falling back to sequential execution"
                        .to_string(),
                );
            }
            PathBuf::from(text)
        }
        _ => {
            return Some(
                "workspace is not a git repository; falling back to sequential execution"
                    .to_string(),
            );
        }
    };

    if !morpheus_runtime::has_git_head(&repo_root) {
        return Some(
            "git repository has no HEAD commit; falling back to sequential execution".to_string(),
        );
    }

    if let Ok(out) = std::process::Command::new("git")
        .args(["rev-parse", "--git-dir"])
        .current_dir(&repo_root)
        .output()
    {
        if out.status.success() {
            let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let git_dir = if std::path::Path::new(&raw).is_absolute() {
                PathBuf::from(raw)
            } else {
                repo_root.join(raw)
            };
            const IN_PROGRESS_MARKERS: [&str; 7] = [
                "MERGE_HEAD",
                "REBASE_HEAD",
                "rebase-merge",
                "rebase-apply",
                "CHERRY_PICK_HEAD",
                "REVERT_HEAD",
                "BISECT_LOG",
            ];
            for marker in IN_PROGRESS_MARKERS {
                if git_dir.join(marker).exists() {
                    return Some(format!(
                        "git repository has in-progress operation ({marker}); falling back to sequential execution"
                    ));
                }
            }
        }
    }

    None
}

/// Detach `.git` worktree link files inside preserved conflicted snapshot
/// directories and prune `.git/worktrees/` so `git worktree list` reports zero
/// leaked worktrees while keeping the conflicted snapshot files intact on disk
/// for operator inspection.
fn detach_preserved_worktree_links(workspace: &std::path::Path, preserved: &[PathBuf]) {
    if preserved.is_empty() {
        return;
    }
    let canon_ws = std::fs::canonicalize(workspace).ok();
    for wt_dir in preserved {
        if wt_dir == workspace {
            continue;
        }
        if let (Some(ws), Ok(wt_canon)) = (canon_ws.as_ref(), std::fs::canonicalize(wt_dir)) {
            if &wt_canon == ws {
                continue;
            }
        }
        let dot_git = wt_dir.join(".git");
        let is_worktree_link_file = std::fs::symlink_metadata(&dot_git)
            .is_ok_and(|meta| meta.file_type().is_file())
            && std::fs::read(&dot_git).is_ok_and(|bytes| bytes.starts_with(b"gitdir:"));
        if is_worktree_link_file {
            let _ = std::fs::remove_file(&dot_git);
        }
    }
    let _ = std::process::Command::new("git")
        .args(["worktree", "prune"])
        .current_dir(workspace)
        .output();
}

impl SubprocessPlanRunner {
    fn worktree_state_dir(&self) -> PathBuf {
        if let Some(dir) = self.state_dir.as_ref() {
            return dir.clone();
        }
        if let Some(journal) = self.journal.as_ref() {
            if let Some(profile) = journal.path().parent().and_then(|p| p.parent()) {
                return profile.to_path_buf();
            }
        }
        std::env::temp_dir().join("morpheus-worktrees")
    }

    /// Start a durable run from `state_dir`, when configured. Returns the run id
    /// so the TUI can show it and resume later.
    pub fn begin_run(
        &mut self,
        plan: &TeamPlan,
        original_prompt: &str,
    ) -> morpheus_runtime::Result<Option<String>> {
        let Some(state_dir) = self.state_dir.as_ref() else {
            return Ok(None);
        };
        let run = PlanRun::new(
            &self.workspace,
            &self.config.tab,
            plan,
            original_prompt,
            &self.config,
        )
        .with_sandbox_mode(self.sandbox_mode)
        .with_session_root(
            state_dir,
            &crate::sanitize_segment(&crate::host_name(), "local"),
        );
        let id = run.id.clone();
        self.journal = Some(PlanJournal::create(state_dir, run)?);
        Ok(Some(id))
    }

    /// Attach an existing durable run. Used by `morpheus plan resume` and TUI
    /// reattach; completed steps are skipped by `execute_plan`.
    pub fn attach_journal(&mut self, journal: PlanJournal) -> morpheus_runtime::Result<()> {
        journal.update(|run| run.status = morpheus_runtime::PlanRunStatus::Running)?;
        self.journal = Some(journal);
        Ok(())
    }

    /// Persist the final plan status. Called by the thread/caller that owns the
    /// runner, not by `execute_plan` itself.
    pub fn finish_run(
        &self,
        outcome: &PlanOutcome,
        cancelled: bool,
    ) -> morpheus_runtime::Result<()> {
        let Some(journal) = self.journal.as_ref() else {
            return Ok(());
        };
        journal.update(|run| run.finish(outcome, cancelled))
    }

    /// Dispatch one child under a stable sub-agent id. Plan steps use their
    /// step id; a direct caller uses the role name. Operator steers queued for
    /// this id are folded into the task before it is framed.
    fn dispatch_with_id(
        &mut self,
        step: Option<&morpheus_runtime::PlanStep>,
        role: &str,
        task: &str,
        timeout_ms: u64,
    ) -> morpheus_runtime::Result<InProcessDispatchResult> {
        let id = step.map_or(role, |s| s.id.as_str());
        // Checked before resolving anything else: a cancelled plan must not
        // spawn another child even if execute_plan raced the flag.
        if self.cancel.load(Ordering::SeqCst) {
            return Ok(InProcessDispatchResult {
                status: "cancelled".to_string(),
                output: "[cancelled]".to_string(),
                is_error: true,
            });
        }
        let target = self.config.target(role).ok_or_else(|| {
            RuntimeError::Tool(format!(
                "no {role} target configured; set the /team {role} slot before running a plan"
            ))
        })?;
        if self.config.read_only && !supports_native_read_only(&target.harness) {
            return Err(RuntimeError::Tool(format!(
                "read-only cannot be enforced on harness {}: it has no native read-only mode",
                target.harness
            )));
        }
        // Keep `Instant + Duration` in `run_dispatch_subprocess` panic-free even
        // if a hand-edited roster contains a zero or absurd timeout.
        let mut attempt_timeout_ms = if timeout_ms == 0 {
            0
        } else {
            timeout_ms.min(MAX_PLAN_STEP_TIMEOUT_MS)
        };
        let dispatched = self
            .dispatched
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
        if let Some(progress) = self.progress.as_ref() {
            if let Ok(mut progress) = progress.lock() {
                progress(dispatched, self.total_steps);
            }
        }
        let mut attempt = 0u32;
        let mut previous_timeout_ms = 0u64;
        let lineage = match &self.journal {
            Some(journal) => journal.step_lineage(id, role),
            None => SessionLineageRecord::delegated(&self.config.tab, None, role, Some(id), None),
        };
        let agent_store = match &self.journal {
            Some(journal) => Some(journal.agent_store()?),
            None => self
                .state_dir
                .as_ref()
                .map(morpheus_runtime::AgentStore::new),
        };
        let monitored = self
            .journal
            .as_ref()
            .and(agent_store.as_ref())
            .map(|store| store.monitor(&self.config, &lineage))
            .transpose()?;
        let config = monitored.as_ref().unwrap_or(&self.config);
        loop {
            let steers = self.config.take_steers(id);
            let task_with_steers = if steers.is_empty() {
                task.to_string()
            } else {
                format!(
                    "{task}\n\n[OPERATOR STEER]\n{}",
                    steers
                        .iter()
                        .map(|steer| format!("- {steer}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            };
            // A timed-out implementer leaves real files behind. The retry is a
            // resume, not a fresh start: it gets a doubled budget and the
            // partial tree as its context.
            let mut task_for_attempt = if attempt == 0 {
                task_with_steers
            } else {
                format!(
                    "[PREVIOUS ATTEMPT TIMED OUT AFTER {previous_timeout_ms} ms]\nThe working tree may contain partial work from that attempt. Inspect it, continue from where it stopped, and finish the same task. Do not restart from scratch unless the partial work is unusable.\n\n{task_with_steers}"
                )
            };
            if let Some(journal) = self.journal.as_ref() {
                if let Some(step) = step {
                    journal.start_step(step)?;
                } else {
                    journal.update(|run| run.record_started(id, role))?;
                }
            }
            config.emit(DispatchEvent::Started {
                id: id.to_string(),
                role: role.to_string(),
                harness: target.harness.clone(),
                model: target.model.clone(),
                task: task_for_attempt.clone(),
            });
            // External harnesses do not run the built-in loop, so drain any
            // unread messages queued for this step after `Started` appends
            // `Kind::Spawned` (resetting `log.finished = false` under
            // `worker.lock`) and before launching the subprocess.
            if !is_builtin_harness(&target.harness) {
                if let (Some(store), Some(agent_id)) =
                    (agent_store.as_ref(), lineage.agent_id.as_deref())
                {
                    let mut queued = Vec::new();
                    store.consume_messages(agent_id, |block| queued.push(block.to_owned()))?;
                    if !queued.is_empty() {
                        task_for_attempt.push_str("\n\n[AGENT MESSAGES]\n");
                        task_for_attempt.push_str(&queued.join("\n\n"));
                    }
                }
            }
            let started = Instant::now();
            let started_at_unix_ms = morpheus_runtime::now_unix_ms();
            let result = run_session_dispatch_with_sandbox(
                &self.workspace,
                config,
                &lineage,
                target,
                &delegation_task(role, &task_for_attempt),
                attempt_timeout_ms,
                Some(self.cancel.as_ref()),
                self.sandbox_mode,
            );
            let elapsed_ms = started.elapsed().as_millis() as u64;
            if let Some(journal) = self.journal.as_ref() {
                let (status, output, is_error) = match &result {
                    Ok(res) => (res.status.clone(), res.output.clone(), res.is_error),
                    Err(error) => ("failed".to_string(), error.to_string(), true),
                };
                journal.update(|run| {
                    run.record_finished(
                        id,
                        role,
                        started_at_unix_ms,
                        &status,
                        &output,
                        is_error,
                        elapsed_ms,
                    )
                })?;
            }
            match &result {
                Ok(res) => config.emit(DispatchEvent::Finished {
                    id: id.to_string(),
                    status: res.status.clone(),
                    output: res.output.clone(),
                    is_error: res.is_error,
                    duration_ms: elapsed_ms,
                }),
                Err(error) => config.emit(DispatchEvent::Finished {
                    id: id.to_string(),
                    status: "failed".to_string(),
                    output: error.to_string(),
                    is_error: true,
                    duration_ms: elapsed_ms,
                }),
            }
            let timed_out = result.as_ref().is_ok_and(|res| res.status == "timed_out");
            if timed_out && attempt == 0 && !self.is_cancelled() {
                previous_timeout_ms = attempt_timeout_ms;
                attempt_timeout_ms = attempt_timeout_ms
                    .saturating_mul(2)
                    .min(MAX_PLAN_STEP_TIMEOUT_MS);
                attempt = 1;
                continue;
            }
            if attempt > 0 {
                if let Ok(mut res) = result {
                    res.output = format!(
                        "[retried after a {previous_timeout_ms} ms timeout]\n{}",
                        res.output
                    );
                    return Ok(res);
                }
            }
            return result;
        }
    }
}

/// Issue the one final direct-answer turn and classify it. Factored so both
/// the malformed and invalid-plan exhaustion paths behave identically.
fn final_answer_result<F>(
    original_prompt: &str,
    repairs: u8,
    reason: String,
    run_native: &mut F,
) -> Result<OrchestrationResult, CliError>
where
    F: FnMut(&str) -> Result<NativeTurn, CliError>,
{
    let final_turn = run_native(&plan_direct_answer_prompt(original_prompt))?;
    let answered = final_turn.status_code == Some(0) && final_answer_is_usable(&final_turn.text);
    Ok(OrchestrationResult::Skipped {
        last: final_turn,
        repairs,
        reason,
        answered,
    })
}

/// One full headless plan turn: ask for a plan, parse it, execute it, then ask
/// the same native CLI to synthesize the result.
///
/// The caller builds `prompt` (normally the external-orchestrator preamble plus
/// the operator request) and supplies a native-turn closure. No in-process
/// dispatcher is used; every executed step is a child process.
///
/// A non-zero first turn is a plain failure, not a malformed plan: there is no
/// headless failover to retry the turn, so classification would only mask the
/// harness error.
#[cfg(test)]
pub fn run_plan_round<F>(
    prompt: &str,
    original_prompt: &str,
    config: &DispatchConfig,
    mut run_native: F,
    runner: &mut SubprocessPlanRunner,
) -> Result<OrchestrationResult, CliError>
where
    F: FnMut(&str) -> Result<NativeTurn, CliError>,
{
    run_plan_round_with_schema(
        prompt,
        original_prompt,
        config,
        |turn_prompt, _schema| run_native(turn_prompt),
        runner,
    )
}

/// Like [`run_plan_round`], but supplies an optional JSON Schema to `run_native`
/// for structured turns.
///
/// The initial open-ended orchestrator turn, synthesis turns, and degraded
/// direct-answer turns always pass `None` so direct prose answers continue to
/// work identically. Plan-repair turns that repair a malformed or prose-wrapped
/// `TeamPlan` pass `Some(&plan_tool_schema())` so harnesses with native
/// JSON-schema flags (`claude`, `codex`) constrain the repair natively.
pub fn run_plan_round_with_schema<F>(
    prompt: &str,
    original_prompt: &str,
    config: &DispatchConfig,
    run_native: F,
    runner: &mut SubprocessPlanRunner,
) -> Result<OrchestrationResult, CliError>
where
    F: FnMut(&str, Option<&serde_json::Value>) -> Result<NativeTurn, CliError>,
{
    run_plan_round_with_options(
        prompt,
        original_prompt,
        config,
        run_native,
        runner,
        PlanRunOptions::default(),
    )
}

/// Like [`run_plan_round_with_schema`], with explicit execution-time
/// [`PlanRunOptions`] (for example `--parallel-writers` ->
/// `PlanRunOptions { isolated_worktrees: true }`).
#[allow(dead_code)]
pub fn run_plan_round_with_options<F>(
    prompt: &str,
    original_prompt: &str,
    config: &DispatchConfig,
    mut run_native: F,
    runner: &mut SubprocessPlanRunner,
    options: PlanRunOptions,
) -> Result<OrchestrationResult, CliError>
where
    F: FnMut(&str, Option<&serde_json::Value>) -> Result<NativeTurn, CliError>,
{
    let mut decisions = decision::Decisions::default();
    let mut repairs = 0u8;
    let mut current_prompt = prompt.to_string();
    let mut repair_schema: Option<serde_json::Value> = None;
    let (first, mut plan) = loop {
        let turn = run_native(&current_prompt, repair_schema.as_ref())?;
        if turn.status_code != Some(0) {
            return Ok(OrchestrationResult::Failed(turn));
        }
        decisions.active = decision::is_action(&turn.text);
        let reason = match decision::parse(&turn.text) {
            PlanParse::Found(plan) => {
                match validate_plan(&plan, |role| config.target(role).is_some()) {
                    Ok(()) => break (turn, plan),
                    Err(reason) => reason,
                }
            }
            PlanParse::Absent => return Ok(OrchestrationResult::DirectAnswer(turn)),
            PlanParse::Malformed(reason) => reason,
        };
        match plan_repair_decision(repairs, &reason) {
            PlanRepairDecision::Config { .. } => {
                return Ok(OrchestrationResult::ConfigMissing { last: turn, reason })
            }
            PlanRepairDecision::Repair { attempt } => {
                repairs = attempt;
                current_prompt = decisions.repair(original_prompt, &reason, attempt);
                repair_schema = (!decisions.active).then(morpheus_runtime::plan_tool_schema);
            }
            PlanRepairDecision::Degraded => {
                return final_answer_result(
                    original_prompt,
                    repairs,
                    reason,
                    &mut |direct_prompt| run_native(direct_prompt, None),
                )
            }
        }
    };
    let mut history = Vec::new();
    'dispatch: loop {
        decisions.started(&mut plan);
        if options.isolated_worktrees {
            plan.isolated_worktrees = true;
        }
        if runner.journal.is_none() {
            runner.begin_run(&plan, original_prompt)?;
        }
        let mut outcome =
            execute_plan_with_options(&plan, runner, DEFAULT_PLAN_STEP_TIMEOUT_MS, &options);
        let cancelled = runner.is_cancelled() || outcome.stopped.as_deref() == Some("cancelled");
        runner.finish_run(&outcome, cancelled)?;
        let mut synthesis = if cancelled {
            NativeTurn::cancelled()
        } else {
            let block = render_results_block(&plan, &outcome);
            run_native(&decisions.next(original_prompt, &outcome, &block), None)?
        };
        while decisions.active
            && !cancelled
            && synthesis.status_code == Some(0)
            && !runner.is_cancelled()
        {
            let reason = match decision::parse(&synthesis.text) {
                PlanParse::Found(next) if decision::is_action(&synthesis.text) => {
                    if let Err(reason) = validate_plan(&next, |role| config.target(role).is_some())
                    {
                        reason
                    } else if let Err(reason) = decisions.check(&next) {
                        outcome.stopped = Some(reason);
                        break;
                    } else {
                        history.append(&mut outcome.steps);
                        runner.journal = None;
                        plan = next;
                        continue 'dispatch;
                    }
                }
                PlanParse::Absent if !synthesis.text.trim().is_empty() => break,
                _ => "expected a single action or final answer".into(),
            };
            if let PlanRepairDecision::Repair { attempt } = plan_repair_decision(repairs, &reason) {
                repairs = attempt;
                synthesis = run_native(&decisions.repair(original_prompt, &reason, attempt), None)?;
            } else {
                outcome.stopped = Some(reason);
                break;
            }
        }
        if runner.is_cancelled() {
            synthesis = NativeTurn::cancelled();
        } else if decision::is_action(&synthesis.text) || synthesis.text.trim().is_empty() {
            synthesis.status_code = Some(1);
            synthesis
                .stderr
                .push_str("expected a final answer; no further action dispatched");
        }
        if !history.is_empty() {
            outcome.goal = original_prompt.to_owned();
            history.append(&mut outcome.steps);
            outcome.steps = history;
        }
        return Ok(OrchestrationResult::Executed {
            first,
            outcome: Box::new(outcome),
            synthesis,
            repairs,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use morpheus_runtime::plan::{execute_plan, StepOutcome};
    use morpheus_runtime::{DispatchTarget, PermissionPosture, ReviewerVerdict};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "morpheus-plan-turn-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn plan_test_config(binary: Option<PathBuf>) -> DispatchConfig {
        DispatchConfig {
            implementer: Some(DispatchTarget {
                harness: "codex".into(),
                model: "gpt-5.4".into(),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            reviewer: Some(DispatchTarget {
                harness: "claude".into(),
                model: "opus".into(),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            tab: "main".into(),
            permission: Some(PermissionPosture::Ask),
            timeout_ms: 5_000,
            read_only: false,
            binary,
            ..DispatchConfig::default()
        }
    }

    const PLAN_FENCE: &str = "```morpheus-plan\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"t\"}]}\n```";

    fn turn(status_code: Option<i32>, stdout: &str) -> NativeTurn {
        NativeTurn {
            request_id: "req-test".into(),
            status_code,
            stdout: stdout.into(),
            text: stdout.into(),
            stderr: String::new(),
            metrics: ShapedMetrics {
                output_prefix_tokens: 0,
                elided_tokens: 0,
            },
        }
    }

    #[test]
    fn orchestrator_preamble_matrix_swaps_dispatch_for_the_plan_protocol() {
        let config = plan_test_config(None);

        assert!(
            orchestrator_preamble("free", "codex", PlanMode::Off, &config).is_none(),
            "non-orchestrators never get a team preamble"
        );
        assert!(
            orchestrator_preamble("implementer", "morpheus", PlanMode::Off, &config).is_none(),
            "non-orchestrators never get a team preamble"
        );

        let builtin = orchestrator_preamble("orchestrator", "morpheus", PlanMode::Off, &config)
            .expect("built-in orchestrator keeps the dispatch text");
        assert!(
            builtin.contains("[MORPHEUS ORCHESTRATOR TEAM]"),
            "{builtin}"
        );
        assert!(builtin.contains("Use the `dispatch` tool"), "{builtin}");
        assert!(!builtin.contains("MORPHEUS PLAN PROTOCOL"), "{builtin}");
        assert!(
            !builtin.contains("switch with `/harness morpheus`"),
            "{builtin}"
        );
        assert!(
            builtin.contains("- implementer: codex / gpt-5.4"),
            "{builtin}"
        );

        for mode in [PlanMode::Off, PlanMode::AwaitingPlan] {
            let external = orchestrator_preamble("orchestrator", "codex", mode, &config)
                .expect("external orchestrator gets the plan protocol");
            assert!(
                external.contains(decision::INSTRUCTIONS),
                "external preamble must carry the full protocol prompt: {external}"
            );
            assert!(
                external.contains("read-only file tools (read, grep, glob, ls)"),
                "the plan preamble must promise the read-only fs surface: {external}"
            );
            assert!(
                !external.contains("No tools are available"),
                "the planner is a reader; never claim it has no tools: {external}"
            );
            assert!(
                !external.contains("switch with `/harness morpheus`"),
                "the switch-harness note must disappear: {external}"
            );
            assert!(!external.contains("Use the `dispatch` tool"), "{external}");
            assert!(external.contains("- reviewer: claude / opus"), "{external}");
            // Must agree with PLAN_PROTOCOL_PROMPT rule 1: a plan is optional.
            assert!(
                external.contains(
                    "Only for explicitly requested upfront plans, use one ```morpheus-plan block instead: {\"goal\":\"goal\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"task\"}]}"
                ),
                "{external}"
            );
            assert!(!external.contains("Emit exactly one"), "{external}");
        }

        // The synthesis turn relies on the shared prompt, not a second
        // preamble that could drift.
        assert!(
            orchestrator_preamble("orchestrator", "codex", PlanMode::Synthesizing, &config)
                .is_none()
        );
        assert!(
            orchestrator_preamble("orchestrator", "codex", PlanMode::Repairing, &config).is_none()
        );
        assert!(
            orchestrator_preamble("orchestrator", "codex", PlanMode::FinalAnswer, &config)
                .is_none()
        );
        let synthesized = synthesis_prompt("[MORPHEUS PLAN RESULT status=pass]");
        assert!(synthesized.contains("[MORPHEUS PLAN RESULT status=pass]"));
        assert!(synthesized.contains("Synthesize for the operator"));
        assert!(synthesized.contains("do not emit another plan"));
    }

    #[test]
    fn built_in_preamble_keeps_its_old_text_without_the_external_hint() {
        let config = DispatchConfig::default();
        let builtin = orchestrator_preamble("orchestrator", "morpheus", PlanMode::Off, &config)
            .expect("built-in orchestrator preamble");
        assert!(
            !builtin.contains("no team targets configured"),
            "the built-in preamble must not gain the external roster hint: {builtin}"
        );
        // Its historical shape still ends with the separator and carries no
        // roster slot when none is configured.
        assert!(builtin.ends_with("---"), "{builtin}");

        let external =
            orchestrator_preamble("orchestrator", "codex", PlanMode::AwaitingPlan, &config)
                .expect("external plan preamble");
        assert!(
            external.contains("no team targets configured"),
            "the external protocol still needs the actionable hint: {external}"
        );
    }

    #[test]
    fn classify_orchestrator_reply_matrix() {
        // Only an external orchestrator in AwaitingPlan acts on a plan fence.
        assert_eq!(
            classify_orchestrator_reply("free", "codex", PlanMode::AwaitingPlan, PLAN_FENCE),
            OrchestratorAction::None
        );
        assert_eq!(
            classify_orchestrator_reply(
                "orchestrator",
                "morpheus",
                PlanMode::AwaitingPlan,
                PLAN_FENCE
            ),
            OrchestratorAction::None
        );
        assert_eq!(
            classify_orchestrator_reply("orchestrator", "codex", PlanMode::Off, PLAN_FENCE),
            OrchestratorAction::None
        );
        assert_eq!(
            classify_orchestrator_reply(
                "orchestrator",
                "codex",
                PlanMode::Synthesizing,
                PLAN_FENCE
            ),
            OrchestratorAction::SynthesizeOnly
        );

        match classify_orchestrator_reply(
            "orchestrator",
            "codex",
            PlanMode::AwaitingPlan,
            PLAN_FENCE,
        ) {
            OrchestratorAction::Execute(plan) => {
                assert_eq!(plan.goal, "g");
                assert_eq!(plan.steps.len(), 1);
            }
            other => panic!("expected Execute, got {other:?}"),
        }

        match classify_orchestrator_reply(
            "orchestrator",
            "codex",
            PlanMode::AwaitingPlan,
            "I can answer this directly without delegating.",
        ) {
            OrchestratorAction::DirectAnswer => {}
            other => panic!("expected DirectAnswer for an absent plan, got {other:?}"),
        }

        match classify_orchestrator_reply(
            "orchestrator",
            "codex",
            PlanMode::AwaitingPlan,
            "```morpheus-plan\nnot json\n```",
        ) {
            OrchestratorAction::Repair { error } => {
                assert!(error.contains("not valid JSON"), "{error}")
            }
            other => panic!("expected Repair for malformed JSON, got {other:?}"),
        }

        // A Repairing reply classifies exactly like a plan turn.
        match classify_orchestrator_reply("orchestrator", "codex", PlanMode::Repairing, PLAN_FENCE)
        {
            OrchestratorAction::Execute(plan) => assert_eq!(plan.goal, "g"),
            other => panic!("expected Execute while repairing, got {other:?}"),
        }
        assert_eq!(
            classify_orchestrator_reply(
                "orchestrator",
                "codex",
                PlanMode::Repairing,
                "I answered directly after the repair."
            ),
            OrchestratorAction::DirectAnswer
        );
        // The final-answer turn is never parsed as a plan, even if the model
        // wrongly emits a block.
        assert_eq!(
            classify_orchestrator_reply("orchestrator", "codex", PlanMode::FinalAnswer, PLAN_FENCE),
            OrchestratorAction::DirectAnswer
        );
    }

    #[test]
    fn plan_reply_gate_defers_failover_and_clears_failed_turns() {
        // The normal path: classify the awaited reply.
        assert_eq!(
            plan_reply_gate(
                "orchestrator",
                "codex",
                PlanMode::AwaitingPlan,
                false,
                false
            ),
            PlanReplyGate::Classify
        );
        // A quota failover already re-dispatched the turn; keep AwaitingPlan so
        // the retried reply is classified instead of dropping delegation silently.
        assert_eq!(
            plan_reply_gate("orchestrator", "codex", PlanMode::AwaitingPlan, true, true),
            PlanReplyGate::KeepPlanMode
        );
        // A failed turn with no failover ends the plan turn without a red "blocked"
        // error, but must not leave AwaitingPlan armed for an unrelated reply.
        assert_eq!(
            plan_reply_gate("orchestrator", "codex", PlanMode::AwaitingPlan, false, true),
            PlanReplyGate::ClearPlanMode
        );
        // The synthesis turn prefers failover over clearing, and still classifies
        // an ordinary synthesis reply.
        assert_eq!(
            plan_reply_gate("orchestrator", "codex", PlanMode::Synthesizing, true, false),
            PlanReplyGate::KeepPlanMode
        );
        assert_eq!(
            plan_reply_gate(
                "orchestrator",
                "codex",
                PlanMode::Synthesizing,
                false,
                false
            ),
            PlanReplyGate::Classify
        );
        // Inert cases: built-in, other roles, shell, idle mode.
        for (role, harness, mode) in [
            ("orchestrator", "morpheus", PlanMode::AwaitingPlan),
            ("free", "codex", PlanMode::AwaitingPlan),
            ("orchestrator", "$ ls", PlanMode::AwaitingPlan),
            ("orchestrator", "codex", PlanMode::Off),
        ] {
            assert_eq!(
                plan_reply_gate(role, harness, mode, false, false),
                PlanReplyGate::Ignore,
                "{role}/{harness}/{mode:?}"
            );
        }
    }

    #[test]
    fn plan_tone_never_paints_a_failed_or_needs_fix_plan_green() {
        let step = |role: &str, is_error: bool| StepOutcome {
            id: "s1".into(),
            role: role.into(),
            status: if is_error { "failed" } else { "ok" }.into(),
            output: String::new(),
            is_error,
        };
        let outcome =
            |steps: Vec<StepOutcome>, stopped: Option<&str>, verdict: Option<&str>| PlanOutcome {
                goal: "g".into(),
                steps,
                rounds: 0,
                repairs: 0,
                verdict: verdict.map(|verdict| ReviewerVerdict {
                    verdict: verdict.into(),
                    findings: Vec::new(),
                }),
                stopped: stopped.map(str::to_string),
            };

        assert_eq!(
            plan_outcome_tone(&outcome(vec![step("implementer", true)], None, None)),
            PlanTone::Error
        );
        // A stopped dispatch is reported as `status=failed` even when no step
        // row carries `is_error`; the tone must follow the status, not the rows.
        assert_eq!(
            plan_outcome_tone(&outcome(
                vec![step("implementer", false)],
                Some("dispatch \"s1\" failed: child exited"),
                None
            )),
            PlanTone::Error
        );
        assert_eq!(
            plan_outcome_tone(&outcome(
                vec![step("reviewer", false)],
                Some("reviewer verdict unparseable"),
                None
            )),
            PlanTone::Warning
        );
        assert_eq!(
            plan_outcome_tone(&outcome(
                vec![step("implementer", false)],
                None,
                Some("NEEDS_FIX")
            )),
            PlanTone::Warning
        );
        assert_eq!(
            plan_outcome_tone(&outcome(
                vec![step("implementer", false)],
                None,
                Some("PASS")
            )),
            PlanTone::Success
        );
    }

    #[test]
    fn plan_exit_code_passes_executed_plans_and_fails_the_rest() {
        assert_eq!(plan_exit_code("pass"), 0);
        assert_eq!(plan_exit_code("unverified"), 0);
        for status in ["needs_fix", "failed", "blocked"] {
            assert_eq!(plan_exit_code(status), 1, "{status}");
        }
    }

    #[test]
    fn synthesis_failure_fails_an_executed_plan() {
        let outcome = PlanOutcome {
            goal: "g".into(),
            steps: vec![StepOutcome {
                id: "s1".into(),
                role: "implementer".into(),
                status: "ok".into(),
                output: "done".into(),
                is_error: false,
            }],
            rounds: 0,
            repairs: 0,
            verdict: Some(ReviewerVerdict {
                verdict: "PASS".into(),
                findings: Vec::new(),
            }),
            stopped: None,
        };
        assert_eq!(plan_status(&outcome), "pass");
        let result = OrchestrationResult::Executed {
            first: turn(Some(0), ""),
            outcome: Box::new(outcome),
            synthesis: turn(Some(1), "synthesis crashed"),
            repairs: 0,
        };
        assert_eq!(result.exit_code(), 1, "a failed synthesis is not a pass");
    }

    #[test]
    fn team_roster_wins_over_profile_fallback() {
        let dir = temp_dir("team-roster");
        let path = dir.join("team.toml");
        std::fs::write(
            &path,
            "implementer = { harness = \"team-impl\", model = \"impl-x\" }\n\
             reviewer = { harness = \"team-rev\", model = \"rev-y\" }\n",
        )
        .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let team = team_config::TeamConfig::from_toml(&text).unwrap();

        let merged = team_overrides(plan_test_config(None), &team);
        let implementer = merged.implementer.unwrap();
        let reviewer = merged.reviewer.unwrap();
        assert_eq!(implementer.harness, "team-impl");
        assert_eq!(implementer.model, "impl-x");
        assert_eq!(reviewer.harness, "team-rev");
        assert_eq!(reviewer.model, "rev-y");

        // An empty slot keeps the profile fallback.
        let mut partial = team.clone();
        partial.reviewer = None;
        let merged = team_overrides(plan_test_config(None), &partial);
        assert_eq!(merged.implementer.unwrap().harness, "team-impl");
        assert_eq!(merged.reviewer.unwrap().harness, "claude");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn subprocess_plan_runner_executes_two_steps_and_renders_pass() {
        use morpheus_runtime::plan::PlanStep;
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("runner");
        let script = dir.join("fake-plan-dispatch.sh");
        // Match the child's actual argv role, not the word "reviewer" in prose:
        // the implementer brief also contains "reviewer".
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"--role reviewer\"*) printf '%s' '{\"status\":\"ok\",\"output\":\"{\\\"verdict\\\":\\\"PASS\\\",\\\"findings\\\":[]}\"}' ;;\n\
               *\"--role implementer\"*) printf '%s' '{\"status\":\"ok\",\"output\":\"IMPLEMENTER-BRANCH\"}' ;;\n\
               *) printf '%s' '{\"status\":\"failed\",\"output\":\"WRONG-BRANCH\"}' ;;\n\
             esac\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let plan = TeamPlan {
            goal: "ship the slice".into(),
            steps: vec![
                PlanStep {
                    id: "s1".into(),
                    role: "implementer".into(),
                    task: "write it".into(),
                    timeout_ms: None,
                    depends_on: Vec::new(),
                    read_only: false,
                    repair: true,
                    repairs: None,
                },
                PlanStep {
                    id: "s2".into(),
                    role: "reviewer".into(),
                    task: "review it".into(),
                    timeout_ms: None,
                    depends_on: vec!["s1".into()],
                    read_only: false,
                    repair: true,
                    repairs: None,
                },
            ],
            max_rounds: 1,
            max_parallel: morpheus_runtime::plan::DEFAULT_PLAN_MAX_PARALLEL,
            isolated_worktrees: false,
        };
        let mut runner = SubprocessPlanRunner {
            workspace: dir.clone(),
            config: plan_test_config(Some(script)),
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: plan.steps.len(),
            state_dir: None,
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };

        let outcome = execute_plan(&plan, &mut runner, 5_000);
        assert_eq!(
            outcome.steps.len(),
            2,
            "execute_plan must drive one real child dispatch per step: {outcome:?}"
        );
        assert_eq!(outcome.steps[0].role, "implementer");
        assert_eq!(outcome.steps[1].role, "reviewer");
        assert!(
            outcome.steps[0].output.contains("IMPLEMENTER-BRANCH"),
            "implementer argv must take the implementer branch: {:?}",
            outcome.steps[0].output
        );
        assert!(
            outcome.steps[1].output.contains("\"verdict\":\"PASS\""),
            "reviewer argv must take the reviewer branch: {:?}",
            outcome.steps[1].output
        );
        assert!(
            outcome
                .steps
                .iter()
                .all(|step| !step.output.contains("WRONG-BRANCH")),
            "the fallback branch must never run: {outcome:?}"
        );
        assert!(outcome.stopped.is_none(), "{outcome:?}");
        assert_eq!(
            outcome
                .verdict
                .as_ref()
                .map(|verdict| verdict.verdict.as_str()),
            Some("PASS")
        );
        let rendered = render_results_block(&plan, &outcome);
        assert!(rendered.contains("status=pass"), "{rendered}");
        assert!(rendered.contains("role=reviewer"), "{rendered}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn subprocess_runner_advertises_read_only_only_for_builtin_targets() {
        let config = plan_test_config(None);
        let mut runner = SubprocessPlanRunner {
            workspace: PathBuf::from("."),
            config,
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: 1,
            state_dir: None,
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };
        // The default reviewer is Claude: it can enforce one sequential
        // read-only step, but a parallel wave still requires the built-in
        // clone-wide guarantee.
        assert!(
            !runner.supports_read_only(),
            "external reviewer targets must serialize in a wave"
        );
        assert!(
            runner.supports_step_read_only(),
            "claude has a native read-only mode for a sequential step"
        );

        runner.config.reviewer = Some(DispatchTarget {
            harness: "morpheus".into(),
            model: "builtin-model".into(),
            provider: None,
            base_url: None,
            api_key_env: None,
        });
        assert!(runner.supports_read_only());
        assert!(runner.supports_step_read_only());
        runner.set_read_only(true);
        assert!(runner.config.read_only);

        runner.config.reviewer = Some(DispatchTarget {
            harness: "claude".into(),
            model: "opus".into(),
            provider: None,
            base_url: None,
            api_key_env: None,
        });
        assert!(!runner.supports_read_only());
        assert!(runner.supports_step_read_only());

        runner.config.reviewer = Some(DispatchTarget {
            harness: "pi".into(),
            model: "pi-model".into(),
            provider: None,
            base_url: None,
            api_key_env: None,
        });
        assert!(!runner.supports_read_only());
        assert!(!runner.supports_step_read_only());
        let error = runner.dispatch("reviewer", "audit", 1_000).unwrap_err();
        assert!(error.to_string().contains("cannot be enforced"), "{error}");
    }

    #[test]
    fn subprocess_runner_emits_step_events_and_folds_operator_steers() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("monitor-events");
        let sentinel = dir.join("args.txt");
        let script = dir.join("ok.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s' '{{\"status\":\"ok\",\"output\":\"ok\"}}'\n",
                sentinel.display()
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let mut config = plan_test_config(Some(script));
        config.monitor = Some(Arc::new(move |event| sink.lock().unwrap().push(event)));

        let steers: morpheus_runtime::AgentSteerMap =
            Arc::new(Mutex::new(std::collections::HashMap::new()));
        let mailbox = Arc::new(Mutex::new(vec!["focus on the parser".to_string()]));
        steers.lock().unwrap().insert("s1".to_string(), mailbox);
        config.steers = Some(steers);

        let mut runner = SubprocessPlanRunner {
            workspace: dir.clone(),
            config,
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: 1,
            state_dir: None,
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };
        let step = morpheus_runtime::plan::PlanStep {
            id: "s1".into(),
            role: "implementer".into(),
            task: "write it".into(),
            timeout_ms: None,
            depends_on: Vec::new(),
            read_only: false,
            repair: true,
            repairs: None,
        };
        let result = runner.dispatch_step(&step, "write it", 5_000).unwrap();
        assert_eq!(result.status, "ok");

        let events = events.lock().unwrap();
        assert!(matches!(
            events.first(),
            Some(DispatchEvent::Started { id, role, .. }) if id == "s1" && role == "implementer"
        ));
        assert!(matches!(
            events.last(),
            Some(DispatchEvent::Finished { id, status, is_error: false, .. }) if id == "s1" && status == "ok"
        ));
        let args = std::fs::read_to_string(&sentinel).unwrap();
        assert!(args.contains("[OPERATOR STEER]"), "{args}");
        assert!(args.contains("focus on the parser"), "{args}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_completed_plan_run_is_journaled_with_completed_evidence() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("durable-run");
        let script = dir.join("ok.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s' '{\"status\":\"ok\",\"output\":\"done\"}'\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let plan = TeamPlan {
            goal: "journal it".into(),
            steps: vec![morpheus_runtime::plan::PlanStep {
                id: "s1".into(),
                role: "implementer".into(),
                task: "write it".into(),
                timeout_ms: None,
                depends_on: Vec::new(),
                read_only: false,
                repair: true,
                repairs: None,
            }],
            max_rounds: 1,
            max_parallel: 1,
            isolated_worktrees: false,
        };
        let mut runner = SubprocessPlanRunner {
            workspace: dir.clone(),
            config: plan_test_config(Some(script)),
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: 1,
            state_dir: Some(dir.clone()),
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };
        let run_id = runner.begin_run(&plan, "journal it").unwrap().unwrap();
        let outcome = execute_plan(&plan, &mut runner, 0);
        runner.finish_run(&outcome, false).unwrap();

        let journal = morpheus_runtime::PlanJournal::load(&dir, &run_id).unwrap();
        let run = journal.snapshot();
        assert_eq!(run.status, morpheus_runtime::PlanRunStatus::Completed);
        assert_eq!(run.completed_steps.len(), 1);
        assert_eq!(run.completed_steps[0].id, "s1");
        assert_eq!(run.steps[0].attempts.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_timed_out_step_is_retried_once_with_a_resume_note() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("timeout-retry");
        let sentinel = dir.join("first-attempt");
        let script = dir.join("slow-then-ok.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nif [ ! -f '{}' ]; then\n  touch '{}'\n  exec sleep 30\nfi\nprintf '%s' '{{\"status\":\"ok\",\"output\":\"resumed\"}}'\n",
                sentinel.display(),
                sentinel.display()
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let mut config = plan_test_config(Some(script));
        config.monitor = Some(Arc::new(move |event| sink.lock().unwrap().push(event)));

        let mut runner = SubprocessPlanRunner {
            workspace: dir.clone(),
            config,
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: 1,
            state_dir: None,
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };
        let step = morpheus_runtime::plan::PlanStep {
            id: "s1".into(),
            role: "implementer".into(),
            task: "finish it".into(),
            timeout_ms: None,
            depends_on: Vec::new(),
            read_only: false,
            repair: true,
            repairs: None,
        };
        let result = runner.dispatch_step(&step, "finish it", 100).unwrap();
        assert_eq!(result.status, "ok", "{}", result.output);
        assert!(result.output.contains("resumed"));
        assert!(
            result.output.contains("[retried after a 100 ms timeout]"),
            "{}",
            result.output
        );
        assert_eq!(
            runner.dispatched.load(Ordering::SeqCst),
            1,
            "a retry is still one plan step"
        );
        let events = events.lock().unwrap();
        let starts = events
            .iter()
            .filter(|event| matches!(event, DispatchEvent::Started { .. }))
            .count();
        assert_eq!(starts, 2, "the monitor should see both attempts");
        assert!(matches!(
            events.last(),
            Some(DispatchEvent::Finished { status, is_error: false, .. }) if status == "ok"
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cloned_runners_share_a_cumulative_progress_counter() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("progress-shared");
        let script = dir.join("ok.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s' '{\"status\":\"ok\",\"output\":\"ok\"}'\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let calls = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&calls);
        let progress = move |dispatched: usize, total: usize| {
            sink.lock().unwrap().push((dispatched, total));
        };
        let runner = SubprocessPlanRunner {
            workspace: dir.clone(),
            config: plan_test_config(Some(script)),
            progress: Some(Arc::new(Mutex::new(Box::new(progress)))),
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: 3,
            state_dir: None,
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };
        let mut first = runner.clone();
        let mut second = runner.clone();
        first.dispatch("implementer", "one", 5_000).unwrap();
        second.dispatch("implementer", "two", 5_000).unwrap();
        assert_eq!(runner.dispatched.load(Ordering::SeqCst), 2);
        assert_eq!(*calls.lock().unwrap(), vec![(1, 3), (2, 3)]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_one_reader_plan_passes_read_only_to_the_child_argv() {
        use morpheus_runtime::plan::{PlanStep, TeamPlan};
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("reader-argv");
        let log = dir.join("argv.log");
        let script = dir.join("fake-reader.sh");
        let shell = r#"#!/bin/sh
case "$*" in
  *"--role reviewer"*) role=reviewer ;;
  *"--role implementer"*) role=implementer ;;
  *) role=unknown ;;
esac
case "$*" in
  *"--read-only"*) ro=yes ;;
  *) ro=no ;;
esac
printf '%s %s\n' "$role" "$ro" >> '__LOG__'
case "$role" in
  reviewer) printf '%s' '{"status":"ok","output":"{\"verdict\":\"PASS\",\"findings\":[]}"}' ;;
  implementer) printf '%s' '{"status":"ok","output":"IMPL"}' ;;
  *) printf '%s' '{"status":"failed","output":"WRONG"}' ;;
esac
"#
        .replace("__LOG__", &log.display().to_string());
        std::fs::write(&script, shell).unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let mut config = plan_test_config(Some(script));
        config.reviewer = Some(DispatchTarget {
            harness: "morpheus".into(),
            model: "builtin-model".into(),
            provider: None,
            base_url: None,
            api_key_env: None,
        });
        let plan = TeamPlan {
            goal: "one reader".into(),
            steps: vec![
                PlanStep {
                    id: "i1".into(),
                    role: "implementer".into(),
                    task: "build".into(),
                    timeout_ms: None,
                    depends_on: Vec::new(),
                    read_only: false,
                    repair: true,
                    repairs: None,
                },
                PlanStep {
                    id: "r1".into(),
                    role: "reviewer".into(),
                    task: "audit".into(),
                    timeout_ms: None,
                    depends_on: vec!["i1".into()],
                    read_only: true,
                    repair: false,
                    repairs: None,
                },
            ],
            max_rounds: 1,
            max_parallel: 1,
            isolated_worktrees: false,
        };
        let mut runner = SubprocessPlanRunner {
            workspace: dir.clone(),
            config: config.clone(),
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: 2,
            state_dir: None,
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };
        let outcome = execute_plan(&plan, &mut runner, 5_000);
        assert!(outcome.stopped.is_none(), "{outcome:?}");
        let log = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines, vec!["implementer no", "reviewer yes"], "{log}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancelled_runner_never_spawns_a_step() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("runner-precancel");
        let sentinel = dir.join("spawned");
        let script = dir.join("spawn.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\n: > '{}'\nexit 0\n", sentinel.display()),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let mut runner = SubprocessPlanRunner {
            workspace: dir.clone(),
            config: plan_test_config(Some(script)),
            progress: None,
            cancel: Arc::new(AtomicBool::new(true)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: 1,
            state_dir: None,
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };
        let result = runner.dispatch("implementer", "do it", 5_000).unwrap();
        assert_eq!(result.status, "cancelled");
        assert!(result.is_error);
        assert_eq!(runner.dispatched.load(Ordering::SeqCst), 0);
        assert!(!sentinel.exists(), "a cancelled runner must not spawn");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_plan_round_executes_a_valid_plan_and_synthesizes() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("valid-round");
        let script = dir.join("fake-step.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"--role reviewer\"*) printf '%s' '{\"status\":\"ok\",\"output\":\"{\\\"verdict\\\":\\\"PASS\\\",\\\"findings\\\":[]}\"}' ;;\n\
               *) printf '%s' '{\"status\":\"ok\",\"output\":\"implemented\"}' ;;\n\
             esac\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let config = plan_test_config(Some(script));
        let plan_output = "Plan:\n```morpheus-plan\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"do it\"},{\"id\":\"s2\",\"role\":\"reviewer\",\"task\":\"check it\",\"depends_on\":[\"s1\"]}],\"max_rounds\":1}\n```";
        let mut prompts: Vec<String> = Vec::new();
        let mut run_native = |prompt: &str| -> Result<NativeTurn, CliError> {
            prompts.push(prompt.to_string());
            if prompts.len() == 1 {
                Ok(turn(Some(0), plan_output))
            } else {
                assert!(prompt.contains("[MORPHEUS PLAN RESULT"));
                assert!(prompt.contains("do not emit another plan"));
                Ok(turn(Some(0), "SYNTHESISED"))
            }
        };
        let mut runner = SubprocessPlanRunner {
            workspace: dir.clone(),
            config: config.clone(),
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: 0,
            state_dir: None,
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };

        let result = run_plan_round(
            "please ship",
            "please ship",
            &config,
            &mut run_native,
            &mut runner,
        )
        .unwrap();
        assert_eq!(prompts.len(), 2, "one plan turn plus one synthesis turn");
        assert_eq!(
            runner.dispatched.load(Ordering::SeqCst),
            2,
            "two plan steps must dispatch"
        );
        match result {
            OrchestrationResult::Executed {
                outcome,
                synthesis,
                repairs,
                ..
            } => {
                assert_eq!(outcome.steps.len(), 2);
                assert_eq!(plan_status(&outcome), "pass");
                assert_eq!(synthesis.stdout, "SYNTHESISED");
                assert_eq!(repairs, 0);
            }
            other => panic!("expected Executed, got {other:?}"),
        }
        assert_eq!(plan_exit_code("pass"), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_plan_round_never_dispatches_without_a_valid_plan() {
        let config = plan_test_config(None);
        let mut runner = SubprocessPlanRunner {
            workspace: PathBuf::from("."),
            config: config.clone(),
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: 0,
            state_dir: None,
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };

        // Absent: a direct answer, one native call, no dispatch.
        let mut calls = 0;
        let mut direct = |_: &str| -> Result<NativeTurn, CliError> {
            calls += 1;
            Ok(turn(Some(0), "I can answer that directly."))
        };
        let result = run_plan_round("hi", "hi", &config, &mut direct, &mut runner).unwrap();
        assert!(matches!(result, OrchestrationResult::DirectAnswer(_)));
        assert_eq!(calls, 1);
        assert_eq!(result.exit_code(), 0);
        assert_eq!(runner.dispatched.load(Ordering::SeqCst), 0);

        // Always malformed: 1 plan turn + 2 repairs + 1 final-answer turn.
        // The final turn is still a plan block, so it is not a usable answer.
        let mut malformed_calls = 0;
        let mut malformed = |_: &str| -> Result<NativeTurn, CliError> {
            malformed_calls += 1;
            Ok(turn(Some(0), "```morpheus-plan\nnot json\n```"))
        };
        let result = run_plan_round("hi", "hi", &config, &mut malformed, &mut runner).unwrap();
        match result {
            OrchestrationResult::Skipped {
                repairs, answered, ..
            } => {
                assert_eq!(repairs, MAX_PLAN_REPAIRS);
                assert!(!answered, "a plan block is not a direct answer");
            }
            other => panic!("expected Skipped, got {other:?}"),
        }
        assert_eq!(
            malformed_calls, 4,
            "initial reply, two repairs, one final-answer turn"
        );
        assert_eq!(result.exit_code(), 1, "no usable final answer is non-zero");
        assert_eq!(runner.dispatched.load(Ordering::SeqCst), 0);

        // Syntactically valid but the roster is missing a target: configuration
        // is not model-repairable, so stop after one call.
        let rosterless = DispatchConfig {
            implementer: None,
            reviewer: None,
            ..config.clone()
        };
        let plan_output = "```morpheus-plan\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"do it\"}]}\n```";
        let mut invalid_calls = 0;
        let mut invalid = |_: &str| -> Result<NativeTurn, CliError> {
            invalid_calls += 1;
            Ok(turn(Some(0), plan_output))
        };
        let result = run_plan_round("hi", "hi", &rosterless, &mut invalid, &mut runner).unwrap();
        assert!(matches!(result, OrchestrationResult::ConfigMissing { .. }));
        assert_eq!(invalid_calls, 1, "config errors must not repair-loop");
        assert_eq!(result.exit_code(), 1);
        assert_eq!(runner.dispatched.load(Ordering::SeqCst), 0);

        // Non-zero first turn: a failure, never classified as a plan.
        let mut failed =
            |_: &str| -> Result<NativeTurn, CliError> { Ok(turn(Some(1), plan_output)) };
        let result = run_plan_round("hi", "hi", &config, &mut failed, &mut runner).unwrap();
        assert!(matches!(result, OrchestrationResult::Failed(_)));
        assert_eq!(result.exit_code(), 1);
        assert_eq!(runner.dispatched.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn run_plan_round_uses_a_final_direct_answer_on_exhaustion() {
        let config = plan_test_config(None);
        let mut runner = SubprocessPlanRunner {
            workspace: PathBuf::from("."),
            config: config.clone(),
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: 0,
            state_dir: None,
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };
        let mut prompts: Vec<String> = Vec::new();
        let mut run_native = |prompt: &str| -> Result<NativeTurn, CliError> {
            prompts.push(prompt.to_string());
            if prompts.len() <= 3 {
                Ok(turn(Some(0), "```morpheus-plan\nnot json\n```"))
            } else {
                assert!(prompt.contains("Do not emit a plan block"));
                assert!(prompt.contains("Original request:"));
                Ok(turn(Some(0), "Here is the direct answer."))
            }
        };
        let result =
            run_plan_round("do it", "do it", &config, &mut run_native, &mut runner).unwrap();
        assert_eq!(prompts.len(), 4);
        assert_eq!(result.exit_code(), 0);
        match result {
            OrchestrationResult::Skipped {
                last,
                repairs,
                answered,
                ..
            } => {
                assert_eq!(repairs, MAX_PLAN_REPAIRS);
                assert!(answered);
                assert_eq!(last.text, "Here is the direct answer.");
            }
            other => panic!("expected Skipped, got {other:?}"),
        }
        assert_eq!(runner.dispatched.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn run_plan_round_repairs_a_malformed_plan_once() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("repair-valid-round");
        let script = dir.join("fake-step.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"--role reviewer\"*) printf '%s' '{\"status\":\"ok\",\"output\":\"{\\\"verdict\\\":\\\"PASS\\\",\\\"findings\\\":[]}\"}' ;;\n\
               *) printf '%s' '{\"status\":\"ok\",\"output\":\"implemented\"}' ;;\n\
             esac\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let config = plan_test_config(Some(script));
        let plan_output = "```morpheus-plan\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"do it\"},{\"id\":\"s2\",\"role\":\"reviewer\",\"task\":\"check it\",\"depends_on\":[\"s1\"]}],\"max_rounds\":1}\n```";
        let mut prompts: Vec<String> = Vec::new();
        let mut run_native = |prompt: &str| -> Result<NativeTurn, CliError> {
            prompts.push(prompt.to_string());
            match prompts.len() {
                1 => Ok(turn(Some(0), "```morpheus-plan\nnot json\n```")),
                2 => {
                    assert!(prompt.contains("automatic repair attempt 1/2"));
                    assert!(prompt.contains("Original request:"));
                    assert!(prompt.contains("please ship"));
                    Ok(turn(Some(0), plan_output))
                }
                _ => Ok(turn(Some(0), "SYNTHESISED")),
            }
        };
        let mut runner = SubprocessPlanRunner {
            workspace: dir.clone(),
            config: config.clone(),
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: 0,
            state_dir: None,
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };

        let result = run_plan_round(
            "please ship",
            "please ship",
            &config,
            &mut run_native,
            &mut runner,
        )
        .unwrap();
        assert_eq!(prompts.len(), 3, "repair turn plus synthesis turn");
        match result {
            OrchestrationResult::Executed { repairs, .. } => assert_eq!(repairs, 1),
            other => panic!("expected Executed, got {other:?}"),
        }
        assert_eq!(runner.dispatched.load(Ordering::SeqCst), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repair_prompts_are_bounded_and_carry_the_schema_and_attempt() {
        let original = "x".repeat(MAX_PLAN_REPAIR_PROMPT_BYTES * 2);
        let prompt = plan_repair_prompt(&original, "plan step id must not be empty", 1);
        assert!(prompt.len() <= MAX_PLAN_REPAIR_PROMPT_BYTES);
        assert!(prompt.is_char_boundary(prompt.len()));
        assert!(prompt.contains("```morpheus-plan"));
        assert!(prompt.contains("plan step id must not be empty"));
        assert!(prompt.contains("automatic repair attempt 1/2"));
        assert!(prompt.contains("do not ask the user to resend"));
        assert!(prompt.ends_with('x'));

        let direct = plan_direct_answer_prompt(&original);
        assert!(direct.starts_with("Do not emit a plan block."));
        assert!(direct.contains("Answer the user's request directly in prose"));
        assert!(direct.contains("Original request:"));
        assert!(direct.len() <= MAX_PLAN_REPAIR_PROMPT_BYTES);
    }

    #[test]
    fn plan_repair_ladder_is_bounded_and_config_is_not_repaired() {
        assert_eq!(
            plan_repair_decision(0, "plan step id must not be empty"),
            PlanRepairDecision::Repair { attempt: 1 }
        );
        assert_eq!(
            plan_repair_decision(1, "plan step id must not be empty"),
            PlanRepairDecision::Repair { attempt: 2 }
        );
        assert_eq!(
            plan_repair_decision(MAX_PLAN_REPAIRS, "plan step id must not be empty"),
            PlanRepairDecision::Degraded
        );
        match plan_repair_decision(
            0,
            "[config:missing-target:implementer] no implementer target configured; set the /team implementer slot",
        ) {
            PlanRepairDecision::Config { command } => {
                assert!(command.contains("/team implementer"), "{command}");
            }
            other => panic!("expected Config, got {other:?}"),
        }
        match plan_repair_decision(
            0,
            "[config:missing-target:reviewer] no reviewer target configured; set the /team reviewer slot",
        ) {
            PlanRepairDecision::Config { command } => {
                assert!(command.contains("/team reviewer"), "{command}");
            }
            other => panic!("expected Config, got {other:?}"),
        }
        // The old prose is no longer the trigger.
        assert_eq!(
            plan_repair_decision(0, "no implementer target configured"),
            PlanRepairDecision::Repair { attempt: 1 }
        );
        let suffix = morpheus_runtime::plan::verdict_repair_suffix(2);
        assert!(suffix.contains("EXACTLY ONE JSON object"));
        assert!(suffix.contains("attempt 2/2"));
    }

    #[test]
    fn run_plan_round_with_schema_constrains_only_team_plan_repairs() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("repair-schema");
        let script = dir.join("fake-dispatch.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"--role reviewer\"*) printf '%s' '{\"status\":\"ok\",\"output\":\"{\\\"verdict\\\":\\\"PASS\\\",\\\"findings\\\":[]}\"}' ;;\n\
               *) printf '%s' '{\"status\":\"ok\",\"output\":\"IMPLEMENTED\"}' ;;\n\
             esac\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).unwrap();

        let config = plan_test_config(Some(script));
        let mut runner = SubprocessPlanRunner {
            workspace: dir.clone(),
            config: config.clone(),
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: 0,
            state_dir: None,
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };

        let mut observed_schemas: Vec<Option<serde_json::Value>> = Vec::new();
        let mut calls = 0usize;
        let result = run_plan_round_with_schema(
            "ship it",
            "ship it",
            &config,
            |_prompt, schema| {
                observed_schemas.push(schema.cloned());
                calls += 1;
                match calls {
                    // Initial open-ended turn emits a prose-wrapped plan -> triggers repair.
                    1 => Ok(turn(
                        Some(0),
                        "Here is my plan:\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"t\"}]}",
                    )),
                    // Repair turn returns bare canonical JSON matching plan_tool_schema().
                    2 => Ok(turn(
                        Some(0),
                        r#"{"goal":"g","steps":[{"id":"s1","role":"implementer","task":"t"},{"id":"s2","role":"reviewer","task":"r","depends_on":["s1"]}],"max_rounds":1}"#,
                    )),
                    // Synthesis turn returns prose.
                    _ => Ok(turn(Some(0), "All steps passed.")),
                }
            },
            &mut runner,
        )
        .unwrap();

        match result {
            OrchestrationResult::Executed { repairs, .. } => assert_eq!(repairs, 1),
            other => panic!("expected Executed, got {other:?}"),
        }
        assert_eq!(observed_schemas.len(), 3);
        assert!(
            observed_schemas[0].is_none(),
            "initial turn must stay unconstrained"
        );
        assert_eq!(
            observed_schemas[1].as_ref(),
            Some(&morpheus_runtime::plan_tool_schema()),
            "plan-repair turn must pass plan_tool_schema()"
        );
        assert!(
            observed_schemas[2].is_none(),
            "synthesis turn must stay unconstrained"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn git_in(repo: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed:\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn init_real_git_workspace(label: &str) -> PathBuf {
        let repo = temp_dir(label);
        git_in(&repo, &["init", "-q"]);
        git_in(&repo, &["config", "user.email", "test@morpheus.local"]);
        git_in(&repo, &["config", "user.name", "Morpheus Test"]);
        std::fs::write(repo.join("a.rs"), "pub fn a() -> i32 { 0 }\n").unwrap();
        std::fs::write(repo.join("b.rs"), "pub fn b() -> i32 { 0 }\n").unwrap();
        std::fs::write(repo.join("shared.rs"), "pub fn shared() -> i32 { 0 }\n").unwrap();
        git_in(&repo, &["add", "."]);
        git_in(&repo, &["commit", "-q", "-m", "init"]);
        repo
    }

    fn git_worktree_count(repo: &std::path::Path) -> usize {
        git_in(repo, &["worktree", "list", "--porcelain"])
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count()
    }

    fn git_branch_list(repo: &std::path::Path) -> Vec<String> {
        git_in(repo, &["branch", "--format=%(refname:short)"])
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect()
    }

    #[cfg(unix)]
    fn write_exec_script(path: &std::path::Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn subprocess_runner_parallel_worktrees_disjoint_integrate_and_journal_wave_wall_ms() {
        use morpheus_runtime::plan::{PlanStep, WorktreeWaveStatus};

        let repo = init_real_git_workspace("wt-disjoint");
        let state_dir = temp_dir("wt-disjoint-state");
        let sync_dir = temp_dir("wt-disjoint-sync");
        let head_before = git_in(&repo, &["rev-parse", "HEAD"]);
        let index_before = std::fs::read(repo.join(".git/index")).unwrap();
        let branches_before = git_branch_list(&repo);

        let script = sync_dir.join("fake-disjoint.sh");
        let w1_flag = sync_dir.join("w1.started");
        let w2_flag = sync_dir.join("w2.started");
        let w1_cwd = sync_dir.join("w1.cwd");
        let w2_cwd = sync_dir.join("w2.cwd");
        write_exec_script(
            &script,
            &format!(
                "#!/bin/sh\n\
                 case \"$*\" in\n\
                   *\"EDIT_A\"*)\n\
                     pwd > '{w1_cwd}'\n\
                     : > '{w1_flag}'\n\
                     i=0; while [ ! -f '{w2_flag}' ] && [ $i -lt 80 ]; do sleep 0.02; i=$((i+1)); done\n\
                     printf 'pub fn a() -> i32 {{ 11 }}\\n' > a.rs\n\
                     printf '%s' '{{\"status\":\"ok\",\"output\":\"edited a.rs\"}}'\n\
                     ;;\n\
                   *\"EDIT_B\"*)\n\
                     pwd > '{w2_cwd}'\n\
                     : > '{w2_flag}'\n\
                     i=0; while [ ! -f '{w1_flag}' ] && [ $i -lt 80 ]; do sleep 0.02; i=$((i+1)); done\n\
                     printf 'pub fn b() -> i32 {{ 22 }}\\n' > b.rs\n\
                     printf '%s' '{{\"status\":\"ok\",\"output\":\"edited b.rs\"}}'\n\
                     ;;\n\
                   *) printf '%s' '{{\"status\":\"failed\",\"output\":\"unexpected\"}}' ;;\n\
                 esac\n",
                w1_cwd = w1_cwd.display(),
                w2_cwd = w2_cwd.display(),
                w1_flag = w1_flag.display(),
                w2_flag = w2_flag.display(),
            ),
        );

        let plan = TeamPlan {
            goal: "parallel disjoint edits".into(),
            steps: vec![
                PlanStep {
                    id: "w1".into(),
                    role: "implementer".into(),
                    task: "EDIT_A".into(),
                    timeout_ms: None,
                    depends_on: Vec::new(),
                    read_only: false,
                    repair: true,
                    repairs: None,
                },
                PlanStep {
                    id: "w2".into(),
                    role: "implementer".into(),
                    task: "EDIT_B".into(),
                    timeout_ms: None,
                    depends_on: Vec::new(),
                    read_only: false,
                    repair: true,
                    repairs: None,
                },
            ],
            max_rounds: 1,
            max_parallel: 2,
            isolated_worktrees: true,
        };

        let mut runner = SubprocessPlanRunner {
            workspace: repo.clone(),
            config: plan_test_config(Some(script)),
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: plan.steps.len(),
            state_dir: Some(state_dir.clone()),
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };
        let run_id = runner.begin_run(&plan, "disjoint").unwrap().unwrap();
        let outcome = execute_plan(&plan, &mut runner, 5_000);
        runner.finish_run(&outcome, false).unwrap();

        assert_eq!(plan_status(&outcome), "unverified", "{outcome:?}");
        assert!(outcome.stopped.is_none(), "{outcome:?}");
        assert_eq!(
            std::fs::read_to_string(repo.join("a.rs")).unwrap(),
            "pub fn a() -> i32 { 11 }\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("b.rs")).unwrap(),
            "pub fn b() -> i32 { 22 }\n"
        );
        let c1 = std::fs::read_to_string(&w1_cwd).unwrap().trim().to_string();
        let c2 = std::fs::read_to_string(&w2_cwd).unwrap().trim().to_string();
        assert_ne!(c1, c2);
        assert!(!std::path::Path::new(&c1).exists());
        assert!(!std::path::Path::new(&c2).exists());
        assert_eq!(git_worktree_count(&repo), 1, "0 leaked git worktrees");
        assert_eq!(git_branch_list(&repo), branches_before, "0 orphan branches");
        assert_eq!(git_in(&repo, &["rev-parse", "HEAD"]), head_before);
        assert_eq!(
            std::fs::read(repo.join(".git/index")).unwrap(),
            index_before
        );

        let persisted = PlanJournal::read(&state_dir, &run_id).unwrap();
        assert_eq!(persisted.worktree_waves.len(), 1);
        let rec = &persisted.worktree_waves[0];
        assert!(rec.parallel);
        assert_eq!(rec.status, WorktreeWaveStatus::Integrated);
        assert_eq!(
            rec.integrated_steps,
            vec!["w1".to_string(), "w2".to_string()]
        );
        assert!(rec.setup_wall_ms.is_some());
        assert!(rec.integrate_wall_ms.is_some());

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&state_dir);
        let _ = std::fs::remove_dir_all(&sync_dir);
    }

    #[cfg(unix)]
    #[test]
    fn subprocess_runner_parallel_worktrees_conflict_rolls_back_with_zero_leaked_git_worktrees() {
        use morpheus_runtime::plan::{PlanStep, WorktreeWaveStatus};

        let repo = init_real_git_workspace("wt-conflict");
        let state_dir = temp_dir("wt-conflict-state");
        let sync_dir = temp_dir("wt-conflict-sync");
        let head_before = git_in(&repo, &["rev-parse", "HEAD"]);
        let index_before = std::fs::read(repo.join(".git/index")).unwrap();
        let branches_before = git_branch_list(&repo);

        let script = sync_dir.join("fake-conflict.sh");
        write_exec_script(
            &script,
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"CONFLICT_1\"*)\n\
                 printf 'pub fn shared() -> i32 { 1 }\\n' > shared.rs\n\
                 printf '// extra\\n' > w1_extra.rs\n\
                 printf '%s' '{\"status\":\"ok\",\"output\":\"w1 edited shared.rs\"}'\n\
                 ;;\n\
               *\"CONFLICT_2\"*)\n\
                 printf 'pub fn shared() -> i32 { 2 }\\n' > shared.rs\n\
                 printf '%s' '{\"status\":\"ok\",\"output\":\"w2 edited shared.rs\"}'\n\
                 ;;\n\
               *) printf '%s' '{\"status\":\"failed\",\"output\":\"unexpected\"}' ;;\n\
             esac\n",
        );

        let plan = TeamPlan {
            goal: "conflicting parallel edits".into(),
            steps: vec![
                PlanStep {
                    id: "w1".into(),
                    role: "implementer".into(),
                    task: "CONFLICT_1".into(),
                    timeout_ms: None,
                    depends_on: Vec::new(),
                    read_only: false,
                    repair: true,
                    repairs: None,
                },
                PlanStep {
                    id: "w2".into(),
                    role: "implementer".into(),
                    task: "CONFLICT_2".into(),
                    timeout_ms: None,
                    depends_on: Vec::new(),
                    read_only: false,
                    repair: true,
                    repairs: None,
                },
            ],
            max_rounds: 1,
            max_parallel: 2,
            isolated_worktrees: true,
        };

        let mut runner = SubprocessPlanRunner {
            workspace: repo.clone(),
            config: plan_test_config(Some(script)),
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: plan.steps.len(),
            state_dir: Some(state_dir.clone()),
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };
        let run_id = runner.begin_run(&plan, "conflict").unwrap().unwrap();
        let outcome = execute_plan(&plan, &mut runner, 5_000);
        runner.finish_run(&outcome, false).unwrap();

        assert_eq!(plan_status(&outcome), "blocked", "{outcome:?}");
        assert!(
            outcome
                .stopped
                .as_deref()
                .unwrap_or("")
                .contains("worktree integration conflict in step w2"),
            "{outcome:?}"
        );
        // Atomic rollback: zero half-applied edits, HEAD & index untouched, zero leaked git worktrees.
        assert_eq!(
            std::fs::read_to_string(repo.join("shared.rs")).unwrap(),
            "pub fn shared() -> i32 { 0 }\n"
        );
        assert!(!repo.join("w1_extra.rs").exists());
        assert_eq!(git_in(&repo, &["rev-parse", "HEAD"]), head_before);
        assert_eq!(
            std::fs::read(repo.join(".git/index")).unwrap(),
            index_before
        );
        assert_eq!(git_worktree_count(&repo), 1, "0 leaked git worktrees");
        assert_eq!(git_branch_list(&repo), branches_before, "0 orphan branches");

        let persisted = PlanJournal::read(&state_dir, &run_id).unwrap();
        assert!(persisted.completed_steps.is_empty());
        assert_eq!(persisted.worktree_waves.len(), 1);
        assert_eq!(
            persisted.worktree_waves[0].status,
            WorktreeWaveStatus::ConflictRolledBack
        );
        assert_eq!(
            persisted.worktree_waves[0].conflict_step.as_deref(),
            Some("w2")
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&state_dir);
        let _ = std::fs::remove_dir_all(&sync_dir);
    }

    #[cfg(unix)]
    #[test]
    fn subprocess_runner_parallel_worktrees_mid_wave_failure_rolls_back_cleanly() {
        use morpheus_runtime::plan::{PlanStep, WorktreeWaveStatus};

        let repo = init_real_git_workspace("wt-fail");
        let state_dir = temp_dir("wt-fail-state");
        let sync_dir = temp_dir("wt-fail-sync");
        let head_before = git_in(&repo, &["rev-parse", "HEAD"]);
        let index_before = std::fs::read(repo.join(".git/index")).unwrap();
        let branches_before = git_branch_list(&repo);

        let script = sync_dir.join("fake-fail.sh");
        write_exec_script(
            &script,
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"OK_STEP\"*)\n\
                 printf 'pub fn a() -> i32 { 99 }\\n' > a.rs\n\
                 printf '%s' '{\"status\":\"ok\",\"output\":\"w1 ok\"}'\n\
                 ;;\n\
               *\"FAIL_STEP\"*)\n\
                 printf 'partial\\n' > b.rs\n\
                 printf '%s' '{\"status\":\"failed\",\"output\":\"w2 exploded\",\"is_error\":true}'\n\
                 exit 1\n\
                 ;;\n\
               *) printf '%s' '{\"status\":\"failed\",\"output\":\"unexpected\"}' ;;\n\
             esac\n",
        );

        let plan = TeamPlan {
            goal: "mid-wave failure".into(),
            steps: vec![
                PlanStep {
                    id: "w1".into(),
                    role: "implementer".into(),
                    task: "OK_STEP".into(),
                    timeout_ms: None,
                    depends_on: Vec::new(),
                    read_only: false,
                    repair: true,
                    repairs: None,
                },
                PlanStep {
                    id: "w2".into(),
                    role: "implementer".into(),
                    task: "FAIL_STEP".into(),
                    timeout_ms: None,
                    depends_on: Vec::new(),
                    read_only: false,
                    repair: true,
                    repairs: None,
                },
            ],
            max_rounds: 1,
            max_parallel: 2,
            isolated_worktrees: true,
        };

        let mut runner = SubprocessPlanRunner {
            workspace: repo.clone(),
            config: plan_test_config(Some(script)),
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: plan.steps.len(),
            state_dir: Some(state_dir.clone()),
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };
        let run_id = runner.begin_run(&plan, "fail").unwrap().unwrap();
        let outcome = execute_plan(&plan, &mut runner, 5_000);
        runner.finish_run(&outcome, false).unwrap();

        assert_eq!(plan_status(&outcome), "failed", "{outcome:?}");
        assert_eq!(
            std::fs::read_to_string(repo.join("a.rs")).unwrap(),
            "pub fn a() -> i32 { 0 }\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("b.rs")).unwrap(),
            "pub fn b() -> i32 { 0 }\n"
        );
        assert_eq!(git_in(&repo, &["rev-parse", "HEAD"]), head_before);
        assert_eq!(
            std::fs::read(repo.join(".git/index")).unwrap(),
            index_before
        );
        assert_eq!(git_worktree_count(&repo), 1, "0 leaked git worktrees");
        assert_eq!(git_branch_list(&repo), branches_before, "0 orphan branches");

        let persisted = PlanJournal::read(&state_dir, &run_id).unwrap();
        assert!(persisted.completed_steps.is_empty());
        assert_eq!(persisted.worktree_waves.len(), 1);
        assert_eq!(
            persisted.worktree_waves[0].status,
            WorktreeWaveStatus::FailedRolledBack
        );

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&state_dir);
        let _ = std::fs::remove_dir_all(&sync_dir);
    }

    #[cfg(unix)]
    #[test]
    fn subprocess_runner_worktree_fallback_for_non_git_unborn_and_in_progress_merge() {
        use morpheus_runtime::plan::{PlanStep, WorktreeWaveStatus};

        // 1. Non-git workspace falls back cleanly to sequential and records reason in journal.
        let non_git = temp_dir("wt-non-git");
        let state_dir = temp_dir("wt-non-git-state");
        let script = state_dir.join("fake-seq.sh");
        write_exec_script(
            &script,
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"STEP_1\"*) printf 'one\\n' > one.txt; printf '%s' '{\"status\":\"ok\",\"output\":\"ok1\"}' ;;\n\
               *\"STEP_2\"*) printf 'two\\n' > two.txt; printf '%s' '{\"status\":\"ok\",\"output\":\"ok2\"}' ;;\n\
               *) printf '%s' '{\"status\":\"failed\",\"output\":\"unexpected\"}' ;;\n\
             esac\n",
        );
        let plan = TeamPlan {
            goal: "non-git graceful fallback".into(),
            steps: vec![
                PlanStep {
                    id: "w1".into(),
                    role: "implementer".into(),
                    task: "STEP_1".into(),
                    timeout_ms: None,
                    depends_on: Vec::new(),
                    read_only: false,
                    repair: true,
                    repairs: None,
                },
                PlanStep {
                    id: "w2".into(),
                    role: "implementer".into(),
                    task: "STEP_2".into(),
                    timeout_ms: None,
                    depends_on: Vec::new(),
                    read_only: false,
                    repair: true,
                    repairs: None,
                },
            ],
            max_rounds: 1,
            max_parallel: 2,
            isolated_worktrees: true,
        };
        let mut runner = SubprocessPlanRunner {
            workspace: non_git.clone(),
            config: plan_test_config(Some(script)),
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: plan.steps.len(),
            state_dir: Some(state_dir.clone()),
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };
        assert!(!runner.supports_worktree_isolation());
        let reason = runner
            .worktree_isolation_unavailable_reason()
            .expect("non-git must report reason");
        assert!(reason.contains("not a git repository"), "{reason}");

        let run_id = runner.begin_run(&plan, "fallback").unwrap().unwrap();
        let outcome = execute_plan(&plan, &mut runner, 5_000);
        runner.finish_run(&outcome, false).unwrap();
        assert_eq!(plan_status(&outcome), "unverified", "{outcome:?}");
        assert!(non_git.join("one.txt").exists());
        assert!(non_git.join("two.txt").exists());
        let persisted = PlanJournal::read(&state_dir, &run_id).unwrap();
        assert_eq!(persisted.worktree_waves.len(), 1);
        assert!(!persisted.worktree_waves[0].parallel);
        assert_eq!(
            persisted.worktree_waves[0].status,
            WorktreeWaveStatus::SequentialFallback
        );
        assert!(persisted.worktree_waves[0]
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("not a git repository"));

        // 2. Unborn git repository (no HEAD commit) reports explicit fallback reason.
        let unborn = temp_dir("wt-unborn");
        git_in(&unborn, &["init", "-q"]);
        let unborn_reason = check_worktree_isolation_unavailable(&unborn)
            .expect("unborn git repo must report reason");
        assert!(unborn_reason.contains("no HEAD commit"), "{unborn_reason}");

        // 3. Git repository with in-progress MERGE_HEAD reports explicit fallback reason.
        let merging = init_real_git_workspace("wt-merging");
        assert!(check_worktree_isolation_unavailable(&merging).is_none());
        std::fs::write(merging.join(".git/MERGE_HEAD"), "deadbeef\n").unwrap();
        let merge_reason = check_worktree_isolation_unavailable(&merging)
            .expect("in-progress merge must report reason");
        assert!(merge_reason.contains("MERGE_HEAD"), "{merge_reason}");

        let _ = std::fs::remove_dir_all(&non_git);
        let _ = std::fs::remove_dir_all(&state_dir);
        let _ = std::fs::remove_dir_all(&unborn);
        let _ = std::fs::remove_dir_all(&merging);
    }

    #[test]
    fn subprocess_plan_runner_propagates_sandbox_mode_to_child_and_journal() {
        use morpheus_runtime::plan::{PlanStep, TeamPlan};
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("runner-sandbox");
        let state_dir = temp_dir("runner-sandbox-state");
        let log = dir.join("child.log");
        let script = dir.join("fake-sandbox-child.sh");
        let shell = format!(
            "#!/bin/sh\n\
             printf 'ARGS=%s\\nENV=%s\\n' \"$*\" \"${{MORPHEUS_SANDBOX:-}}\" > '{}'\n\
             printf '%s' '{{\"status\":\"ok\",\"output\":\"done\"}}'\n",
            log.display()
        );
        std::fs::write(&script, shell).unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let plan = TeamPlan {
            goal: "verify sandbox propagation".into(),
            steps: vec![PlanStep {
                id: "s1".into(),
                role: "implementer".into(),
                task: "do work".into(),
                timeout_ms: None,
                depends_on: Vec::new(),
                read_only: false,
                repair: false,
                repairs: None,
            }],
            max_rounds: 1,
            max_parallel: 1,
            isolated_worktrees: false,
        };
        let mut runner = SubprocessPlanRunner {
            workspace: dir.clone(),
            config: plan_test_config(Some(script)),
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: 1,
            state_dir: Some(state_dir.clone()),
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Strict,
        };

        let run_id = runner.begin_run(&plan, "sandboxed").unwrap().unwrap();
        let outcome = execute_plan(&plan, &mut runner, 5_000);
        runner.finish_run(&outcome, false).unwrap();

        let recorded = std::fs::read_to_string(&log).unwrap();
        assert!(
            recorded.contains("--sandbox strict"),
            "SubprocessPlanRunner must pass --sandbox strict to child argv: {recorded}"
        );
        assert!(
            recorded.contains("ENV=strict"),
            "SubprocessPlanRunner must propagate MORPHEUS_SANDBOX=strict to child env: {recorded}"
        );
        let persisted = PlanJournal::read(&state_dir, &run_id).unwrap();
        assert_eq!(persisted.roster.sandbox_mode, SandboxMode::Strict);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn incremental_chain_runs_six_plus_actions_and_cancellation_stops_immediately() {
        let dir = temp_dir("plan-turn-6plus");
        let script = dir.join("fake-worker.sh");
        write_exec_script(
            &script,
            "#!/bin/sh\nprintf '%s\\n' '{\"verdict\":\"PASS\",\"findings\":[]}'\n",
        );
        let config = plan_test_config(Some(script));

        // 1) Six distinct incremental actions run cleanly without any 4-action cap.
        let mut runner = SubprocessPlanRunner {
            workspace: dir.clone(),
            config: config.clone(),
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: 1,
            state_dir: None,
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };
        let mut turn_idx = 0usize;
        let res = run_plan_round_with_options(
            "complete 6 incremental steps",
            "complete 6 incremental steps",
            &config,
            |_, _| {
                turn_idx += 1;
                let text = if turn_idx <= 6 {
                    let role = if turn_idx % 2 == 1 {
                        "implementer"
                    } else {
                        "reviewer"
                    };
                    serde_json::json!({
                        "action": "delegate",
                        "role": role,
                        "task": format!("step {turn_idx}")
                    })
                    .to_string()
                } else {
                    "All 6 incremental actions completed and verified.".to_string()
                };
                Ok(NativeTurn {
                    request_id: format!("req-{turn_idx}"),
                    status_code: Some(0),
                    stdout: text.clone(),
                    text,
                    stderr: String::new(),
                    metrics: ShapedMetrics {
                        output_prefix_tokens: 0,
                        elided_tokens: 0,
                    },
                })
            },
            &mut runner,
            PlanRunOptions::default(),
        )
        .unwrap();
        match res {
            OrchestrationResult::Executed {
                outcome, synthesis, ..
            } => {
                assert_eq!(outcome.steps.len(), 6, "all 6 actions must execute");
                assert_eq!(synthesis.status_code, Some(0));
                assert!(synthesis
                    .text
                    .contains("All 6 incremental actions completed"));
            }
            other => panic!("expected Executed with 6 steps, got {other:?}"),
        }

        // 2) Cancellation mid-chain stops immediately before dispatching further actions.
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel);
        let mut cancel_runner = SubprocessPlanRunner {
            workspace: dir.clone(),
            config: config.clone(),
            progress: None,
            cancel,
            dispatched: Arc::new(AtomicUsize::new(0)),
            total_steps: 1,
            state_dir: None,
            journal: None,
            worktree_wave: Arc::new(Mutex::new(None)),
            sandbox_mode: SandboxMode::Off,
        };
        let mut cancel_turns = 0usize;
        let cancelled_res = run_plan_round_with_options(
            "cancel after 2 actions",
            "cancel after 2 actions",
            &config,
            |_, _| {
                cancel_turns += 1;
                if cancel_turns == 3 {
                    cancel_trigger.store(true, Ordering::SeqCst);
                }
                let text = serde_json::json!({
                    "action": "delegate",
                    "role": "implementer",
                    "task": format!("work item {cancel_turns}")
                })
                .to_string();
                Ok(NativeTurn {
                    request_id: format!("creq-{cancel_turns}"),
                    status_code: Some(0),
                    stdout: text.clone(),
                    text,
                    stderr: String::new(),
                    metrics: ShapedMetrics {
                        output_prefix_tokens: 0,
                        elided_tokens: 0,
                    },
                })
            },
            &mut cancel_runner,
            PlanRunOptions::default(),
        )
        .unwrap();
        match cancelled_res {
            OrchestrationResult::Executed {
                outcome, synthesis, ..
            } => {
                assert_eq!(
                    outcome.steps.len(),
                    2,
                    "cancellation must stop before dispatching action 3"
                );
                assert_eq!(synthesis.text, "[cancelled]");
                assert_eq!(synthesis.status_code, Some(1));
            }
            other => panic!("expected cancelled Executed, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
