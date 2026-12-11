//! Shared plan-turn logic for the TUI and the headless CLI.
//!
//! An external-harness orchestrator has no `dispatch` tool, so it is asked to
//! emit one `morpheus-plan` block. Everything in this module is pure or
//! transport-injected: the TUI and `morpheus run --role orchestrator` classify,
//! validate, execute and summarise plans through the same code, so the two
//! front ends cannot drift.
//!
//! Execution deliberately uses one child `morpheus run` per step via
//! [`morpheus_runtime::tools::run_dispatch_subprocess_cancellable`], so a
//! cancel flag can kill the running child and stop the plan before the next
//! dispatch. The built-in `dispatch` tool keeps its in-process fast path; plan
//! execution does not borrow it.

use crate::commands::CliError;
use morpheus_core::ShapedMetrics;
use morpheus_runtime::plan::{
    execute_plan, extract_plan, plan_status, render_results_block, validate_plan, PlanOutcome,
    PlanParse, PlanRunner, TeamPlan, PLAN_PROTOCOL_PROMPT,
};
use morpheus_runtime::team as team_config;
use morpheus_runtime::tools::{
    delegation_task, run_dispatch_subprocess_cancellable, MAX_DISPATCH_TIMEOUT_MS,
};
use morpheus_runtime::{
    DispatchConfig, DispatchTarget, InProcessDispatchResult, NativeCliResult, RuntimeError,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Where the external-harness orchestrator is in the plan protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlanMode {
    /// No plan turn is active (built-in orchestrator, other roles, or idle).
    #[default]
    Off,
    /// The orchestrator was asked to emit a plan; its reply is classified.
    AwaitingPlan,
    /// The plan ran; the reply is a synthesis of the result block.
    Synthesizing,
}

/// What a front end should do with one external orchestrator reply.
#[derive(Debug, Clone, PartialEq)]
pub enum OrchestratorAction {
    None,
    Execute(TeamPlan),
    /// The turn is over: a malformed or unusable plan is a visible error.
    Blocked(String),
    /// No plan was emitted. That is a valid, non-error answer (or a request
    /// for clarification), so the operator gets a quiet note, not a red schema.
    DirectAnswer,
    SynthesizeOnly,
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
        PlanMode::Off | PlanMode::AwaitingPlan => {
            let mut lines = vec![PLAN_PROTOCOL_PROMPT.trim_end().to_string(), String::new()];
            lines.push("[MORPHEUS TEAM ROSTER]".to_string());
            push_plan_roster(&mut lines, config);
            lines.push(
                "Emit AT MOST one ```morpheus-plan block, and only if you are delegating; otherwise answer normally with no block."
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
        PlanMode::AwaitingPlan => match extract_plan(text) {
            PlanParse::Found(plan) => OrchestratorAction::Execute(plan),
            PlanParse::Absent => OrchestratorAction::DirectAnswer,
            PlanParse::Malformed(reason) => OrchestratorAction::Blocked(reason),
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
        "blocked" | "needs_fix" => PlanTone::Warning,
        _ => PlanTone::Success,
    }
}

/// Exit code for a finished plan status. Only a clean `pass` succeeds.
pub fn plan_exit_code(status: &str) -> i32 {
    if status == "pass" {
        0
    } else {
        1
    }
}

/// The one synthesis instruction used by both the TUI and the headless CLI.
/// Keeping it here prevents the two front ends from drifting apart.
pub fn synthesis_prompt(block: &str) -> String {
    format!(
        "{block}\n\nSynthesize for the operator: state pass/needs_fix/failed plainly, include the reviewer evidence, and do not emit another plan."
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
                next_fuel: 0,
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
    /// Turn 1 emitted no plan: the reply is the answer.
    DirectAnswer(NativeTurn),
    /// A plan block was present but unusable.
    Blocked { first: NativeTurn, reason: String },
    /// A syntactically valid plan failed validation against the roster.
    Invalid { first: NativeTurn, reason: String },
    /// The plan ran and a synthesis turn was requested.
    Executed {
        first: NativeTurn,
        outcome: Box<PlanOutcome>,
        synthesis: NativeTurn,
    },
}

impl OrchestrationResult {
    /// Process exit code, following [`plan_exit_code`] for plans.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Failed(_) => 1,
            Self::DirectAnswer(turn) => {
                if turn.status_code == Some(0) {
                    0
                } else {
                    1
                }
            }
            Self::Blocked { .. } | Self::Invalid { .. } => 1,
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

/// Executes plan steps as real, bounded child `morpheus run` processes.
///
/// The plan runner owns no transport and never talks to a model directly; it
/// reuses [`run_dispatch_subprocess`]. Unlike the built-in `dispatch` tool's
/// in-process fast path for native `morpheus` targets, this path intentionally
/// starts a subprocess for every step. That is the correct trade for the
/// headless/TUI orchestrator: a plan must keep running when the supervisor's
/// own CLI has already exited, and per-step isolation keeps child failures
/// attributable.
pub struct SubprocessPlanRunner {
    pub workspace: PathBuf,
    pub config: DispatchConfig,
    /// Progress sink; `None` in unit tests and in one-shot headless runs.
    pub progress: Option<Box<dyn FnMut(usize, usize) + Send>>,
    /// Set by the TUI cancel path (or a test); kills the running child and
    /// stops the plan before the next dispatch.
    pub cancel: Arc<AtomicBool>,
    pub dispatched: usize,
    pub total_steps: usize,
}

impl PlanRunner for SubprocessPlanRunner {
    fn dispatch(
        &mut self,
        role: &str,
        task: &str,
        timeout_ms: u64,
    ) -> morpheus_runtime::Result<InProcessDispatchResult> {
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
        // Keep `Instant + Duration` in `run_dispatch_subprocess` panic-free even
        // if a hand-edited roster contains a zero or absurd timeout.
        let timeout_ms = timeout_ms.clamp(1, MAX_DISPATCH_TIMEOUT_MS);
        self.dispatched = self.dispatched.saturating_add(1);
        if let Some(progress) = self.progress.as_mut() {
            progress(self.dispatched, self.total_steps);
        }
        run_dispatch_subprocess_cancellable(
            &self.workspace,
            &self.config,
            role,
            target,
            &delegation_task(role, task),
            timeout_ms,
            Some(self.cancel.as_ref()),
        )
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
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
pub fn run_plan_round<F>(
    prompt: &str,
    config: &DispatchConfig,
    mut run_native: F,
    runner: &mut SubprocessPlanRunner,
) -> Result<OrchestrationResult, CliError>
where
    F: FnMut(&str) -> Result<NativeTurn, CliError>,
{
    let first = run_native(prompt)?;
    if first.status_code != Some(0) {
        return Ok(OrchestrationResult::Failed(first));
    }

    let plan = match extract_plan(&first.text) {
        PlanParse::Found(plan) => plan,
        PlanParse::Absent => return Ok(OrchestrationResult::DirectAnswer(first)),
        PlanParse::Malformed(reason) => return Ok(OrchestrationResult::Blocked { first, reason }),
    };

    if let Err(reason) = validate_plan(&plan, |role| config.target(role).is_some()) {
        return Ok(OrchestrationResult::Invalid { first, reason });
    }

    let timeout_ms = config.timeout_ms.clamp(1, MAX_DISPATCH_TIMEOUT_MS);
    let outcome = execute_plan(&plan, runner, timeout_ms);
    // A plan cancelled while executing must not ask the harness to synthesize
    // a result that was never completed.
    if runner.is_cancelled() {
        return Ok(OrchestrationResult::Executed {
            first,
            outcome: Box::new(outcome),
            synthesis: NativeTurn::cancelled(),
        });
    }
    let block = render_results_block(&plan, &outcome);
    let prompt = synthesis_prompt(&block);
    let synthesis = run_native(&prompt)?;
    Ok(OrchestrationResult::Executed {
        first,
        outcome: Box::new(outcome),
        synthesis,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use morpheus_runtime::plan::StepOutcome;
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
            }),
            reviewer: Some(DispatchTarget {
                harness: "claude".into(),
                model: "opus".into(),
                provider: None,
            }),
            tab: "main".into(),
            permission: Some(PermissionPosture::Ask),
            timeout_ms: 5_000,
            binary,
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
                next_fuel: 0,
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
                external.contains(PLAN_PROTOCOL_PROMPT.trim_end()),
                "external preamble must carry the full protocol prompt: {external}"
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
                    "Emit AT MOST one ```morpheus-plan block, and only if you are delegating; otherwise answer normally with no block."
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
            OrchestratorAction::Blocked(reason) => {
                assert!(reason.contains("not valid JSON"), "{reason}")
            }
            other => panic!("expected Blocked for malformed JSON, got {other:?}"),
        }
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
    fn plan_exit_code_only_passes_a_clean_plan() {
        assert_eq!(plan_exit_code("pass"), 0);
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
                    depends_on: Vec::new(),
                },
                PlanStep {
                    id: "s2".into(),
                    role: "reviewer".into(),
                    task: "review it".into(),
                    depends_on: vec!["s1".into()],
                },
            ],
            max_rounds: 1,
        };
        let mut runner = SubprocessPlanRunner {
            workspace: dir.clone(),
            config: plan_test_config(Some(script)),
            progress: None,
            cancel: Arc::new(AtomicBool::new(false)),
            dispatched: 0,
            total_steps: plan.steps.len(),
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
            dispatched: 0,
            total_steps: 1,
        };
        let result = runner.dispatch("implementer", "do it", 5_000).unwrap();
        assert_eq!(result.status, "cancelled");
        assert!(result.is_error);
        assert_eq!(runner.dispatched, 0);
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
            dispatched: 0,
            total_steps: 0,
        };

        let result = run_plan_round("please ship", &config, &mut run_native, &mut runner).unwrap();
        assert_eq!(prompts.len(), 2, "one plan turn plus one synthesis turn");
        assert_eq!(runner.dispatched, 2, "two plan steps must dispatch");
        match result {
            OrchestrationResult::Executed {
                outcome, synthesis, ..
            } => {
                assert_eq!(outcome.steps.len(), 2);
                assert_eq!(plan_status(&outcome), "pass");
                assert_eq!(synthesis.stdout, "SYNTHESISED");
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
            dispatched: 0,
            total_steps: 0,
        };

        // Absent: a direct answer, one native call, no dispatch.
        let mut calls = 0;
        let mut direct = |_: &str| -> Result<NativeTurn, CliError> {
            calls += 1;
            Ok(turn(Some(0), "I can answer that directly."))
        };
        let result = run_plan_round("hi", &config, &mut direct, &mut runner).unwrap();
        assert!(matches!(result, OrchestrationResult::DirectAnswer(_)));
        assert_eq!(calls, 1);
        assert_eq!(result.exit_code(), 0);
        assert_eq!(runner.dispatched, 0);

        // Malformed: visible block, one native call, no dispatch.
        let mut malformed = |_: &str| -> Result<NativeTurn, CliError> {
            Ok(turn(Some(0), "```morpheus-plan\nnot json\n```"))
        };
        let result = run_plan_round("hi", &config, &mut malformed, &mut runner).unwrap();
        assert!(matches!(result, OrchestrationResult::Blocked { .. }));
        assert_eq!(result.exit_code(), 1);
        assert_eq!(runner.dispatched, 0);

        // Syntactically valid but invalid against the roster: no dispatch.
        let rosterless = DispatchConfig {
            implementer: None,
            reviewer: None,
            ..config.clone()
        };
        let plan_output = "```morpheus-plan\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"do it\"}]}\n```";
        let mut invalid =
            |_: &str| -> Result<NativeTurn, CliError> { Ok(turn(Some(0), plan_output)) };
        let result = run_plan_round("hi", &rosterless, &mut invalid, &mut runner).unwrap();
        assert!(matches!(result, OrchestrationResult::Invalid { .. }));
        assert_eq!(result.exit_code(), 1);
        assert_eq!(runner.dispatched, 0);

        // Non-zero first turn: a failure, never classified as a plan.
        let mut failed =
            |_: &str| -> Result<NativeTurn, CliError> { Ok(turn(Some(1), plan_output)) };
        let result = run_plan_round("hi", &config, &mut failed, &mut runner).unwrap();
        assert!(matches!(result, OrchestrationResult::Failed(_)));
        assert_eq!(result.exit_code(), 1);
        assert_eq!(runner.dispatched, 0);
    }
}
