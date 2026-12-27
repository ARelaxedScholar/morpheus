//! Deterministic plan execution for the orchestrator role.
//!
//! The built-in loop gives the orchestrator a `dispatch` tool. External
//! harnesses do not have that tool, so delegation silently never happens.
//! The fix is a plan artifact: the orchestrator emits one strict JSON plan in a
//! `morpheus-plan` fenced block, and Morpheus executes it deterministically and
//! feeds the results back.
//!
//! This module is pure: it parses, validates, and executes a plan through a
//! [`PlanRunner`]. It never calls a model directly and never owns transport. A
//! `PlanRunner` implementation decides how a role is dispatched.
//!
//! Fence scanning is a deliberately small markdown subset: `` ``` `` and `~~~`
//! fences, no nested fences, and an unclosed plan fence runs to EOF. It is not
//! a CommonMark parser.

use crate::barricade::{self, ReviewerFinding, ReviewerVerdict};
use crate::diagnostics::error_class;
use crate::error::{Result, RuntimeError};
use crate::tools::InProcessDispatchResult;
use morpheus_core::RefusalReason;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Maximum number of steps in one plan.
pub const MAX_PLAN_STEPS: usize = 8;
/// Lifetime limit, including changes that do not increase the step count.
pub const MAX_PLAN_MUTATIONS: usize = 32;
/// Maximum bytes for one step task. Kept under 96 KiB so the dispatch role
/// brief and argv framing stay below Linux's 128 KiB `MAX_ARG_STRLEN`.
pub const MAX_PLAN_TASK_BYTES: usize = 96 * 1024;
/// Maximum bytes for the plan goal.
pub const MAX_PLAN_GOAL_BYTES: usize = 4 * 1024;
/// Maximum bytes for a rendered result block.
pub const MAX_PLAN_RESULT_BYTES: usize = 200 * 1024;
/// Maximum bytes for the findings JSON embedded in a rendered result block.
const MAX_PLAN_FINDINGS_BYTES: usize = 32 * 1024;
/// Render caps for child-controlled components.
const MAX_RENDER_GOAL_BYTES: usize = 256;
const MAX_RENDER_STEP_STATUS_BYTES: usize = 64;
const MAX_RENDER_STOPPED_BYTES: usize = 512;
const MAX_RENDER_ROLE_BYTES: usize = 32;
/// Findings are bounded before serialization: at most this many entries, with
/// each field capped independently.
const MAX_RENDERED_FINDINGS: usize = 32;
const MAX_RENDER_FINDING_FILE_BYTES: usize = 256;
const MAX_RENDER_FINDING_SEVERITY_BYTES: usize = 32;
const MAX_RENDER_FINDING_INVARIANT_BYTES: usize = 256;
const MAX_RENDER_FINDING_REPRO_BYTES: usize = 2048;
/// Maximum bytes for a step id.
const MAX_PLAN_ID_BYTES: usize = 128;
/// Default number of extra implementer/reviewer repair cycles.
const DEFAULT_PLAN_MAX_ROUNDS: u8 = 1;
/// Plan steps have **no hard deadline by default**. Modern coding agents
/// legitimately work for hours; interrupting them on a wall clock is a forced
/// break, not a safety property. An operator may still set a positive
/// per-step `timeout_ms` as an explicit safety cap.
pub const DEFAULT_PLAN_STEP_TIMEOUT_MS: u64 = 0;
/// Hard cap for an explicitly configured plan-step timeout (24 h). `0` means
/// unbounded and is the default.
pub const MAX_PLAN_STEP_TIMEOUT_MS: u64 = 86_400_000;
/// Hard cap on the number of extra repair cycles.
const HARD_MAX_PLAN_ROUNDS: u8 = 3;
/// Default cap on concurrent read-only steps in one wave.
pub const DEFAULT_PLAN_MAX_PARALLEL: usize = 4;
/// Hard cap on concurrent read-only steps in one wave.
pub const MAX_PLAN_PARALLEL: usize = 8;
/// Reviewer verdict-format repair attempts before the plan is blocked.
pub const MAX_VERDICT_REPAIRS: u8 = 2;
/// Reported when a read-only reviewer asks for a repair it is not allowed to
/// make. The plan stops without writing; the verdict is still recorded.
pub const READ_ONLY_REPAIR_STOP: &str = "read-only reviewer requested repair";

/// One ordered step in a team plan.
///
/// `depends_on` may name any step, forward or backward; execution derives
/// topological waves from it. `read_only` is only valid for a reviewer and
/// forces `repair` off, because a read-only step must never write. `repair`
/// defaults to true so existing plans keep their repair semantics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanStep {
    pub id: String,
    pub role: String,
    pub task: String,
    /// Optional per-step safety cap. `None` or `Some(0)` means no deadline
    /// ([`DEFAULT_PLAN_STEP_TIMEOUT_MS`]); a positive value is clamped to
    /// [`MAX_PLAN_STEP_TIMEOUT_MS`]. This is not a schedule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Declare a reviewer as a pure reader. Only reviewers may set this.
    #[serde(default)]
    pub read_only: bool,
    /// Whether a reviewer NEEDS_FIX may re-run an implementer. Ignored (forced
    /// false) when `read_only` is set. Defaults true for existing plans.
    #[serde(default = "default_true")]
    pub repair: bool,
    /// Explicit repair target id. Required when a repair-capable reviewer has
    /// more than one transitive implementer dependency; it must name one of
    /// them. Ignored for read-only reviewers.
    #[serde(default)]
    pub repairs: Option<String>,
}

/// JSON Schema for a native structured plan tool (`submit_plan`) or provider
/// structured-output response format (Master Plan §4.2 / KI-3).
pub fn plan_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "required": ["goal", "steps"],
        "additionalProperties": false,
        "properties": {
            "goal": {
                "type": "string",
                "description": "Concise goal statement for the orchestrated plan."
            },
            "steps": {
                "type": "array",
                "minItems": 1,
                "maxItems": MAX_PLAN_STEPS,
                "items": {
                    "type": "object",
                    "required": ["id", "role", "task"],
                    "additionalProperties": false,
                    "properties": {
                        "id": { "type": "string" },
                        "role": { "type": "string" },
                        "task": { "type": "string" },
                        "depends_on": {
                            "type": "array",
                            "items": { "type": "string" }
                        },
                        "read_only": { "type": "boolean" },
                        "repair": { "type": "boolean" },
                        "repairs": { "type": "string" },
                        "timeout_ms": { "type": "integer", "minimum": 0 }
                    }
                }
            },
            "max_rounds": { "type": "integer", "minimum": 1 },
            "max_parallel": { "type": "integer", "minimum": 1, "maximum": MAX_PLAN_PARALLEL },
            "isolated_worktrees": { "type": "boolean" }
        }
    })
}

/// Deserialize and deterministically validate a structured plan payload coming
/// from a native tool call or JSON-schema structured output (bypassing
/// markdown/fence text extraction).
pub fn parse_structured_plan_args(
    args: &serde_json::Value,
    has_role: impl Fn(&str) -> bool,
) -> std::result::Result<TeamPlan, String> {
    let plan: TeamPlan = serde_json::from_value(args.clone())
        .map_err(|error| format!("structured plan does not match TeamPlan schema: {error}"))?;
    validate_plan(&plan, has_role)?;
    Ok(plan)
}

/// A strict orchestrator plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamPlan {
    pub goal: String,
    pub steps: Vec<PlanStep>,
    #[serde(default = "default_max_rounds")]
    pub max_rounds: u8,
    /// Concurrency cap for waves made up entirely of read-only steps.
    /// Defaults to 4 and is clamped to `1..=MAX_PLAN_PARALLEL` at execution.
    #[serde(default = "default_max_parallel")]
    pub max_parallel: usize,
    /// Opt-in Stage 2 worktree isolation for parallel writer waves. Defaults
    /// to false (sequential writers) per AGENTS.md until measured.
    #[serde(default)]
    pub isolated_worktrees: bool,
}

/// An operator-authorized change to one run. No operation changes its roster,
/// permissions, scheduling limits or repair budget.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum GraphMutation {
    AddStep {
        step: PlanStep,
    },
    Decompose {
        step_id: String,
        substeps: Vec<PlanStep>,
    },
    AddDependency {
        step_id: String,
        depends_on: String,
    },
    ReportBlocker {
        step_id: String,
        reason: String,
    },
    RequestVerification {
        step_id: String,
        id: String,
        task: String,
    },
}

/// State kept alongside the strict, backwards-compatible plan wire format.
/// The ordered history doubles as the graph revision and lifetime budget.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphState {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mutations: Vec<GraphMutation>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub blockers: BTreeMap<String, String>,
}

/// Only the scheduling data crosses a wave boundary. Attempts, evidence and
/// the mutation history stay in the journal.
#[derive(Debug, Clone)]
pub struct GraphSnapshot {
    pub revision: usize,
    pub plan: TeamPlan,
    pub blockers: BTreeMap<String, String>,
}

fn default_max_rounds() -> u8 {
    DEFAULT_PLAN_MAX_ROUNDS
}

fn default_max_parallel() -> usize {
    DEFAULT_PLAN_MAX_PARALLEL
}

fn default_true() -> bool {
    true
}

/// Effective wall-clock budget for one dispatch of `step`. A per-step override
/// wins over the caller's default and is always clamped to the hard cap.
pub fn step_timeout_ms(step: &PlanStep, default_ms: u64) -> u64 {
    let configured = step.timeout_ms.unwrap_or(default_ms);
    if configured == 0 {
        0
    } else {
        configured.min(MAX_PLAN_STEP_TIMEOUT_MS)
    }
}

/// A reviewer is a pure reader only when both flags agree. `read_only` forces
/// `repair` off, so a plan cannot smuggle a writing repair through the reader
/// path.
fn is_read_only(step: &PlanStep) -> bool {
    step.read_only && step.role == "reviewer"
}

/// Effective repair permission. A read-only step can never repair.
fn can_repair(step: &PlanStep) -> bool {
    step.repair && !is_read_only(step)
}

/// A reviewer allowed to write through a repair loop.
fn is_repair_capable_reviewer(step: &PlanStep) -> bool {
    step.role == "reviewer" && can_repair(step)
}

/// Concurrency cap actually used by execution.
fn parallel_limit(plan: &TeamPlan) -> usize {
    plan.max_parallel.clamp(1, MAX_PLAN_PARALLEL)
}

/// Result of looking for a plan in model output.
#[derive(Debug, Clone, PartialEq)]
pub enum PlanParse {
    /// One well-formed `morpheus-plan` block was found.
    Found(TeamPlan),
    /// No `morpheus-plan` block was present.
    Absent,
    /// A plan block was present but could not be used.
    Malformed(String),
}

/// One executed step. Re-runs keep the original `id` and `role`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepOutcome {
    pub id: String,
    pub role: String,
    pub status: String,
    pub output: String,
    pub is_error: bool,
}

/// The full outcome of executing a plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanOutcome {
    pub goal: String,
    pub steps: Vec<StepOutcome>,
    pub rounds: u8,
    /// Reviewer verdict-format repairs issued (implementer was not re-run).
    pub repairs: u8,
    pub verdict: Option<ReviewerVerdict>,
    pub stopped: Option<String>,
}

/// Execution-time overrides for [`execute_plan_with_options`].
///
/// Defaults keep Stage 2 `isolated_worktrees` opt-in (`false`), honoring
/// `plan.isolated_worktrees` unless the operator explicitly enables
/// `--parallel-writers`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanRunOptions {
    /// Enable Stage 2 isolated git worktrees for multi-writer waves even when
    /// the plan JSON omitted `"isolated_worktrees": true`.
    #[serde(default)]
    pub isolated_worktrees: bool,
}

/// Outcome status of a Stage 2 parallel worktree writer wave.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeWaveStatus {
    /// All writer steps ran in isolated worktrees and integrated cleanly.
    Integrated,
    /// An integration conflict was detected and the wave rolled back atomically.
    ConflictRolledBack,
    /// A writer step failed or panicked mid-wave and the wave rolled back cleanly.
    FailedRolledBack,
    /// Execution was cancelled mid-wave and all worktrees were rolled back/discarded.
    Cancelled,
    /// Worktree wave initialization or per-step worktree creation failed.
    SetupFailed,
    /// `isolated_worktrees` was enabled, but the workspace/runner could not
    /// isolate worktrees, so the wave fell back to sequential execution.
    SequentialFallback,
}

/// Durable telemetry record for one Stage 2 worktree writer wave.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeWaveRecord {
    /// 1-based sequence number of this worktree-eligible wave in the execution.
    pub wave_index: usize,
    /// Step IDs scheduled in this wave, in deterministic plan order.
    pub steps: Vec<String>,
    /// Whether the wave ran in parallel isolated worktrees (`true`) or fell
    /// back to sequential execution (`false`).
    pub parallel: bool,
    /// Final execution / integration status of the wave.
    pub status: WorktreeWaveStatus,
    /// Step IDs whose isolated worktrees remained integrated at wave end.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub integrated_steps: Vec<String>,
    /// Step ID that triggered an integration conflict, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_step: Option<String>,
    /// Total elapsed wall-clock time for the wave in milliseconds.
    pub wave_wall_ms: u64,
    /// Elapsed wall-clock time spent initializing worktrees in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_wall_ms: Option<u64>,
    /// Elapsed wall-clock time spent integrating or rolling back in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrate_wall_ms: Option<u64>,
    /// Explicit fallback, conflict, failure, or setup error detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Dependency-injected dispatcher used by [`execute_plan`].
///
/// Implementations may run a role in-process, spawn a child binary, or return
/// scripted results in tests. `execute_plan` never talks to a model directly.
///
/// `Clone + Send` lets a parallel read-only wave give each step its own runner.
/// Sequential waves keep using the caller's single runner, so existing callers
/// do not pay for a clone.
pub trait PlanRunner: Clone + Send {
    fn dispatch(
        &mut self,
        role: &str,
        task: &str,
        timeout_ms: u64,
    ) -> Result<InProcessDispatchResult>;

    /// Dispatch one plan step. The default delegates to [`Self::dispatch`];
    /// runners that expose progress can key events by the step's stable id.
    fn dispatch_step(
        &mut self,
        step: &PlanStep,
        task: &str,
        timeout_ms: u64,
    ) -> Result<InProcessDispatchResult> {
        self.dispatch(&step.role, task, timeout_ms)
    }

    /// Return a newer committed graph before scheduling a wave, including
    /// after the last known step. Static runners have no graph to refresh.
    fn graph_snapshot(&mut self, _revision: usize) -> Result<Option<GraphSnapshot>> {
        Ok(None)
    }

    /// A receipt can reveal a concurrent edit to an undispatched sibling.
    /// End the wave early so the scheduler sees that edit before more work.
    fn graph_changed(&self, _revision: usize) -> bool {
        false
    }

    /// A previously completed outcome for this step, when the runner is
    /// resuming a durable run. Executing from a durable journal returns the
    /// stored outcome so later reviewers still see the evidence.
    fn completed_step_outcome(&self, _step: &PlanStep) -> Option<StepOutcome> {
        None
    }

    /// Called only when a step is safe to skip on resume: a non-reviewer
    /// success or a reviewer PASS. A NEEDS_FIX reviewer is never recorded.
    fn record_step_completed(&mut self, _step: &PlanStep, _outcome: &StepOutcome) {}

    /// Whether the plan has been cancelled. Checked before every dispatch, so a
    /// cancelled plan never starts another child.
    fn is_cancelled(&self) -> bool {
        false
    }

    /// Whether a cloned runner can physically prevent its child from writing.
    /// Only then may a read-only wave run concurrently. External harnesses
    /// return false and therefore serialize.
    fn supports_read_only(&self) -> bool {
        false
    }

    /// Whether a sequential `read_only: true` reviewer step can be dispatched
    /// under an enforced read-only mode. This is deliberately separate from
    /// [`Self::supports_read_only`]: a harness with a native read-only mode
    /// (`claude --permission-mode plan`, `codex --sandbox read-only`,
    /// `opencode --agent plan`, `reasonix --permission-mode read-only`) can
    /// enforce one step, but a *parallel* wave still requires the stronger
    /// clone-wide guarantee. The default keeps existing runners unchanged.
    fn supports_step_read_only(&self) -> bool {
        self.supports_read_only()
    }

    /// Stage 2 worktree isolation: whether this runner can give each parallel
    /// writer step its own isolated git worktree and integrate results
    /// deterministically with conflict detection. Defaults to false so writer
    /// waves serialize unless explicitly opted in and supported.
    fn supports_worktree_isolation(&self) -> bool {
        false
    }

    /// Explicit human-readable reason why isolated git worktrees cannot be used
    /// for this workspace/runner, or `None` when worktree isolation is ready.
    /// Used when an `isolated_worktrees` wave gracefully falls back to
    /// sequential execution.
    fn worktree_isolation_unavailable_reason(&self) -> Option<String> {
        (!self.supports_worktree_isolation())
            .then(|| "runner does not support isolated git worktrees".to_string())
    }

    /// Initialize an isolated worktree wave before preparing per-step
    /// worktrees (e.g. pinning an atomic pre-wave rollback checkpoint).
    fn begin_worktree_wave(&mut self) -> std::result::Result<(), String> {
        Ok(())
    }

    /// Prepare an isolated worktree for `step_id` and return a cloned runner
    /// bound to that worktree plus its opaque worktree identifier.
    fn with_worktree(&self, _step_id: &str) -> std::result::Result<(Self, Option<String>), String> {
        Ok((self.clone(), None))
    }

    /// Integrate a completed step's worktree back into the base workspace.
    /// Returning `Err(detail)` signals a merge/overlap conflict and stops the
    /// plan while preserving the worktree for inspection or rollback.
    fn integrate_worktree(
        &mut self,
        _step_id: &str,
        _worktree_id: &str,
    ) -> std::result::Result<(), String> {
        Ok(())
    }

    /// Atomically roll back any earlier integrated steps in the current
    /// worktree wave while preserving any conflicted worktree for inspection.
    fn rollback_worktree_wave(&mut self) -> std::result::Result<(), String> {
        Ok(())
    }

    /// Clean up an unused or failed step worktree.
    fn discard_worktree(&mut self, _step_id: &str, _worktree_id: &str) {}

    /// Finalize the active worktree wave, cleaning up non-preserved worktrees.
    fn finish_worktree_wave(&mut self) {}

    /// Persist telemetry, integration status, and wall-time for a Stage 2
    /// worktree wave (including graceful sequential fallbacks).
    fn record_worktree_wave(&mut self, _record: &WorktreeWaveRecord) {}

    /// Mark a runner clone for a read-only wave. A no-op by default; a runner
    /// that reports `supports_read_only` must make the flag effective.
    fn set_read_only(&mut self, _read_only: bool) {}
}

/// A fenced block: its info string and body.
struct FencedBlock {
    info: String,
    body: String,
}

/// Opening fence: returns the fence character and run length, or `None`.
fn opening_fence(line: &str) -> Option<(char, usize)> {
    let line = line.trim_start();
    let fence = line.chars().next()?;
    if fence != '`' && fence != '~' {
        return None;
    }
    let run = line.chars().take_while(|ch| *ch == fence).count();
    (run >= 3).then_some((fence, run))
}

/// Closing fence: same character, at least as long, no trailing info.
fn closing_fence(line: &str, fence: char, run: usize) -> bool {
    let line = line.trim();
    !line.is_empty() && line.chars().all(|ch| ch == fence) && line.chars().count() >= run
}

/// Split markdown-ish text into fenced blocks. Unclosed blocks run to EOF.
fn fenced_blocks(text: &str) -> Vec<FencedBlock> {
    let lines: Vec<&str> = text.lines().collect();
    let mut blocks = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let Some((fence, run)) = opening_fence(lines[index]) else {
            index += 1;
            continue;
        };
        let info = lines[index]
            .trim_start()
            .chars()
            .skip(run)
            .collect::<String>()
            .trim()
            .to_string();
        let mut body = Vec::new();
        let mut cursor = index + 1;
        let mut closed = false;
        while cursor < lines.len() {
            if closing_fence(lines[cursor], fence, run) {
                closed = true;
                break;
            }
            body.push(lines[cursor]);
            cursor += 1;
        }
        blocks.push(FencedBlock {
            info,
            body: body.join("\n"),
        });
        index = if closed { cursor + 1 } else { lines.len() };
    }
    blocks
}

/// Find and parse exactly one `morpheus-plan` fenced block.
///
/// Prose outside the fence is ignored. A reply that is *only* one complete
/// `json`/unmarked fence (or only bare JSON) is normalized to the same plan
/// without spending a model repair turn. Prose-wrapped plan JSON, multiple
/// plan-shaped objects, and raw quoted JSON still request repair; none of them
/// is ever executed automatically.
pub fn extract_plan(text: &str) -> PlanParse {
    let blocks = fenced_blocks(text);
    let mut plans = blocks
        .iter()
        .filter(|block| block.info.eq_ignore_ascii_case("morpheus-plan"));
    match (plans.next(), plans.next()) {
        (None, _) => {
            let raw = text.trim();
            // A single fence that is the entire reply is transport-equivalent
            // to `morpheus-plan`: normalize it deterministically. Anything
            // outside the fence means the model wrote prose too, which stays on
            // the repair path so an example can never be executed by accident.
            if let [block] = blocks.as_slice() {
                let is_json_fence =
                    block.info.is_empty() || block.info.eq_ignore_ascii_case("json");
                if is_json_fence && whole_reply_is_one_fence(raw) {
                    return parse_plan_body(&block.body);
                }
            }
            if blocks.is_empty() && raw.starts_with('{') {
                if let Ok(plan) = serde_json::from_str::<TeamPlan>(raw) {
                    return PlanParse::Found(plan);
                }
            }
            // Never execute unmarked examples. A plan-shaped object anywhere
            // else enters the bounded repair path instead of ending the turn.
            let mut candidates = blocks
                .iter()
                .filter(|block| {
                    (block.info.is_empty() || block.info.eq_ignore_ascii_case("json"))
                        && plan_shaped_json(&block.body)
                })
                .count();
            if candidates == 0 && contains_plan_shaped_object(raw) {
                candidates = 1;
            }
            match candidates {
                0 => PlanParse::Absent,
                1 => {
                    PlanParse::Malformed("missing morpheus-plan fence around plan JSON".to_string())
                }
                _ => PlanParse::Malformed("multiple plan-shaped blocks".to_string()),
            }
        }
        (Some(block), None) => parse_plan_body(&block.body),
        _ => PlanParse::Malformed("multiple morpheus-plan blocks".to_string()),
    }
}

fn parse_plan_body(body: &str) -> PlanParse {
    match serde_json::from_str::<TeamPlan>(body) {
        Ok(plan) => PlanParse::Found(plan),
        Err(error) if error.is_syntax() || error.is_eof() => PlanParse::Malformed(format!(
            "plan block is not valid JSON at line {}, column {}",
            error.line(),
            error.column()
        )),
        Err(error) => PlanParse::Malformed(short_json_error(&error)),
    }
}

/// True when the opening fence is the first non-empty line and the closing
/// fence is the last one, i.e. the reply carries no prose outside the fence.
fn whole_reply_is_one_fence(text: &str) -> bool {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let Some(first) = lines.next() else {
        return false;
    };
    let Some((fence, run)) = opening_fence(first) else {
        return false;
    };
    let info: String = first
        .trim_start()
        .chars()
        .skip(run)
        .collect::<String>()
        .trim()
        .to_string();
    if !info.is_empty() && !info.eq_ignore_ascii_case("json") {
        return false;
    }
    let Some(last) = text.lines().rev().find(|line| !line.trim().is_empty()) else {
        return false;
    };
    closing_fence(last, fence, run)
}

/// A JSON object that *looks* like a plan (has `goal` and `steps`) even if it
/// does not deserialize as `TeamPlan`. Used only to choose repair over a
/// silent direct answer.
fn plan_shaped_json(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.starts_with('{')
        && barricade::parse_structured(trimmed)
            .is_some_and(|value| value.get("goal").is_some() && value.get("steps").is_some())
}

/// Scan prose for a plan-shaped JSON object. This is a repair signal, never an
/// execution path: embedded JSON is exactly what an assistant message or a
/// quoted example looks like, so it must not be executed automatically.
fn contains_plan_shaped_object(text: &str) -> bool {
    let mut offset = 0;
    while offset < text.len() {
        let Some(relative) = text[offset..].find('{') else {
            break;
        };
        let start = offset + relative;
        let mut stream =
            serde_json::Deserializer::from_str(&text[start..]).into_iter::<serde_json::Value>();
        match stream.next() {
            Some(Ok(value)) => {
                if value.get("goal").is_some() && value.get("steps").is_some() {
                    return true;
                }
                let consumed = stream.byte_offset();
                offset = if consumed > 0 {
                    start + consumed
                } else {
                    start + 1
                };
            }
            _ => offset = start + 1,
        }
    }
    false
}

/// Remove every `morpheus-plan` fenced block from text, leaving prose and
/// other fenced blocks untouched.
///
/// The plan itself is rendered as a dedicated card by the front end; echoing
/// the raw JSON in the transcript would bury the goal and the steps.
pub fn strip_plan_blocks(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut kept: Vec<&str> = Vec::with_capacity(lines.len());
    let mut index = 0;
    while index < lines.len() {
        let Some((fence, run)) = opening_fence(lines[index]) else {
            kept.push(lines[index]);
            index += 1;
            continue;
        };
        let info = lines[index]
            .trim_start()
            .chars()
            .skip(run)
            .collect::<String>()
            .trim()
            .to_string();
        let mut cursor = index + 1;
        let mut closed = false;
        while cursor < lines.len() {
            if closing_fence(lines[cursor], fence, run) {
                closed = true;
                break;
            }
            cursor += 1;
        }
        let end = if closed { cursor + 1 } else { lines.len() };
        if !info.eq_ignore_ascii_case("morpheus-plan") {
            kept.extend_from_slice(&lines[index..end]);
        }
        index = end;
    }
    let mut out = kept.join("\n");
    while out.starts_with('\n') {
        out.remove(0);
    }
    while out.ends_with('\n') {
        out.pop();
    }
    out
}

/// Keep serde's line/column message short and stable enough to surface.
fn short_json_error(error: &serde_json::Error) -> String {
    let message = error.to_string();
    let first = message.lines().next().unwrap_or("invalid plan").trim();
    let mut short: String = first.chars().take(200).collect();
    if first.chars().count() > 200 {
        short.push('…');
    }
    format!("invalid plan JSON: {short}")
}

/// Validate a plan before execution. Stable, human-readable errors only.
pub fn validate_plan(
    plan: &TeamPlan,
    target_exists: impl Fn(&str) -> bool,
) -> std::result::Result<(), String> {
    if plan.goal.trim().is_empty() {
        return Err("plan goal must not be empty".to_string());
    }
    if plan.goal.len() > MAX_PLAN_GOAL_BYTES {
        return Err(format!("plan goal exceeds {MAX_PLAN_GOAL_BYTES} bytes"));
    }
    if plan.steps.is_empty() || plan.steps.len() > MAX_PLAN_STEPS {
        return Err(format!(
            "plan must contain between 1 and {MAX_PLAN_STEPS} steps"
        ));
    }
    if plan.max_rounds > HARD_MAX_PLAN_ROUNDS {
        return Err(format!(
            "plan max_rounds must be at most {HARD_MAX_PLAN_ROUNDS}"
        ));
    }

    let mut ids: Vec<&str> = Vec::with_capacity(plan.steps.len());
    for step in &plan.steps {
        if step.id.trim().is_empty() {
            return Err("plan step id must not be empty".to_string());
        }
        if step.id.len() > MAX_PLAN_ID_BYTES {
            return Err(format!(
                "plan step id {:?} exceeds {MAX_PLAN_ID_BYTES} bytes",
                step.id
            ));
        }
        if ids.contains(&step.id.as_str()) {
            return Err(format!("duplicate plan step id {:?}", step.id));
        }
        ids.push(step.id.as_str());
    }

    for step in &plan.steps {
        if step.depends_on.len() > MAX_PLAN_STEPS {
            return Err(format!(
                "plan step {:?} has too many dependencies (max {MAX_PLAN_STEPS})",
                step.id
            ));
        }
        match step.role.as_str() {
            "implementer" | "reviewer" => {}
            other => {
                return Err(format!(
                    "plan step {:?} has unknown role {other:?}",
                    step.id
                ))
            }
        }
        if step.read_only && step.role != "reviewer" {
            return Err(format!(
                "plan step {:?} is read_only but role is {:?}; only a reviewer may be read_only",
                step.id, step.role
            ));
        }
        if !target_exists(&step.role) {
            return Err(format!(
                "[config:missing-target:{}] no {} target configured; set the /team {} slot before running a plan",
                step.role, step.role, step.role
            ));
        }
        if step.task.trim().is_empty() {
            return Err(format!("plan step {:?} task must not be empty", step.id));
        }
        if step.task.len() > MAX_PLAN_TASK_BYTES {
            return Err(format!(
                "plan step {:?} task exceeds {MAX_PLAN_TASK_BYTES} bytes",
                step.id
            ));
        }
        if let Some(timeout_ms) = step.timeout_ms {
            if timeout_ms > MAX_PLAN_STEP_TIMEOUT_MS {
                return Err(format!(
                    "plan step {:?} timeout_ms must be 0 (unbounded) or at most {MAX_PLAN_STEP_TIMEOUT_MS}",
                    step.id
                ));
            }
        }
    }

    for step in &plan.steps {
        for dependency in &step.depends_on {
            if dependency == &step.id {
                return Err(format!("plan step {:?} must not depend on itself", step.id));
            }
            if !plan
                .steps
                .iter()
                .any(|candidate| &candidate.id == dependency)
            {
                return Err(format!(
                    "plan step {:?} depends on unknown step {dependency:?}",
                    step.id
                ));
            }
        }
    }

    if has_dependency_cycle(plan) {
        return Err("plan dependency cycle".to_string());
    }

    // A standalone audit cannot repair or dispatch a writer.
    if plan.steps.len() == 1 && is_read_only(&plan.steps[0]) {
        return Ok(());
    }
    if !plan.steps.iter().any(|step| step.role == "implementer") {
        return Err("plan must contain at least one implementer step".to_string());
    }

    for (index, step) in plan.steps.iter().enumerate() {
        if step.role != "reviewer" {
            continue;
        }
        let implementers = transitive_implementer_indices(plan, index);
        if implementers.is_empty() {
            return Err(format!(
                "reviewer step {:?} must follow an implementer step (transitively depend on one)",
                step.id
            ));
        }
        if can_repair(step) {
            if let Some(repairs) = &step.repairs {
                let target = plan.steps.iter().position(|candidate| {
                    &candidate.id == repairs && candidate.role == "implementer"
                });
                if !target.is_some_and(|target| implementers.contains(&target)) {
                    return Err(format!(
                        "reviewer step {:?} repairs target {repairs:?} is not a transitive implementer dependency",
                        step.id
                    ));
                }
            }
            if step.repairs.is_none() && implementers.len() != 1 {
                return Err(format!(
                    "repair-capable reviewer step {:?} must have exactly one transitive implementer dependency or set repairs",
                    step.id
                ));
            }
        }
    }

    Ok(())
}

fn has_dependency_cycle(plan: &TeamPlan) -> bool {
    fn visit(plan: &TeamPlan, index: usize, state: &mut [u8]) -> bool {
        match state[index] {
            1 => return true,
            2 => return false,
            _ => {}
        }
        state[index] = 1;
        for dependency in direct_dependency_indices(plan, index) {
            if visit(plan, dependency, state) {
                return true;
            }
        }
        state[index] = 2;
        false
    }

    let mut state = vec![0u8; plan.steps.len()];
    (0..plan.steps.len()).any(|index| visit(plan, index, &mut state))
}

/// Check a proposal against the same candidate graph used for commit.
/// `is_pending` must exclude running and previously completed steps.
pub fn validate_mutation(
    plan: &TeamPlan,
    graph: &GraphState,
    mutation: &GraphMutation,
    is_pending: impl Fn(&str) -> bool,
    target_exists: impl Fn(&str) -> bool,
) -> std::result::Result<(), String> {
    mutated_plan(plan, graph, mutation, is_pending, target_exists).map(|_| ())
}

/// Commit only after checking the entire resulting DAG. Rejections leave both
/// the graph and the mutation budget untouched.
pub fn apply_mutation(
    plan: &mut TeamPlan,
    graph: &mut GraphState,
    mutation: GraphMutation,
    is_pending: impl Fn(&str) -> bool,
    target_exists: impl Fn(&str) -> bool,
) -> std::result::Result<(), String> {
    *plan = mutated_plan(plan, graph, &mutation, is_pending, target_exists)?;
    if let GraphMutation::ReportBlocker { step_id, reason } = &mutation {
        graph.blockers.insert(step_id.clone(), reason.clone());
    }
    graph.mutations.push(mutation);
    Ok(())
}

fn mutated_plan(
    plan: &TeamPlan,
    graph: &GraphState,
    mutation: &GraphMutation,
    is_pending: impl Fn(&str) -> bool,
    target_exists: impl Fn(&str) -> bool,
) -> std::result::Result<TeamPlan, String> {
    if graph.mutations.len() >= MAX_PLAN_MUTATIONS {
        return Err(format!(
            "plan mutation budget exhausted ({MAX_PLAN_MUTATIONS})"
        ));
    }
    let pending = |id: &str| {
        let index = plan
            .steps
            .iter()
            .position(|s| s.id == id)
            .ok_or_else(|| format!("unknown plan step {id:?}"))?;
        if !is_pending(id) || graph.blockers.contains_key(id) {
            return Err(format!("plan step {id:?} is not pending"));
        }
        Ok(index)
    };
    // A retired ID still identifies its original child session and evidence.
    let fresh = |id: &str| {
        if plan.steps.iter().any(|s| s.id == id)
            || graph
                .mutations
                .iter()
                .any(|m| matches!(m, GraphMutation::Decompose { step_id, .. } if step_id == id))
        {
            return Err(format!("duplicate plan step id {id:?}"));
        }
        Ok(())
    };
    let check_new_step = |step: &PlanStep| {
        fresh(&step.id)?;
        if step.repairs.is_some() && !is_repair_capable_reviewer(step) {
            return Err(format!(
                "step {:?} cannot set repairs without a repair-capable reviewer",
                step.id
            ));
        }
        Ok(())
    };
    let dependencies = |index| {
        direct_dependency_indices(plan, index)
            .into_iter()
            .map(|dep| plan.steps[dep].id.clone())
            .collect::<Vec<_>>()
    };
    let mut next = plan.clone();
    match mutation {
        GraphMutation::AddStep { step } => {
            check_new_step(step)?;
            next.steps.push(step.clone());
        }
        GraphMutation::AddDependency {
            step_id,
            depends_on,
        } => {
            let index = pending(step_id)?;
            let mut deps = dependencies(index);
            if deps.contains(depends_on) {
                return Err(format!(
                    "step {step_id:?} already depends on {depends_on:?}"
                ));
            }
            deps.push(depends_on.clone());
            next.steps[index].depends_on = deps;
        }
        GraphMutation::Decompose { step_id, substeps } => {
            let index = pending(step_id)?;
            if substeps.len() < 2 || plan.steps.len() - 1 + substeps.len() > MAX_PLAN_STEPS {
                return Err(format!("decomposition needs at least two substeps within the {MAX_PLAN_STEPS}-step budget"));
            }
            let inherited = dependencies(index);
            let mut children = Vec::with_capacity(substeps.len());
            for step in substeps {
                check_new_step(step)?;
                if is_read_only(&plan.steps[index]) && !is_read_only(step) {
                    return Err(
                        "read-only steps can only decompose into read-only reviewers".into(),
                    );
                }
                let mut child = step.clone();
                for dep in &inherited {
                    if !child.depends_on.contains(dep) {
                        child.depends_on.push(dep.clone());
                    }
                }
                children.push(child);
            }
            // Capture implicit legacy reviewer edges before changing plan order.
            // Never guess a replacement for an explicit repair target.
            for (i, step) in next.steps.iter_mut().enumerate() {
                let mut deps = dependencies(i);
                if let Some(at) = deps.iter().position(|dep| dep == step_id) {
                    pending(&step.id)?;
                    deps.retain(|dep| dep != step_id);
                    deps.splice(at..at, children.iter().map(|s| s.id.clone()));
                    step.depends_on = deps;
                } else if i > index
                    && step.depends_on.is_empty()
                    && step.role == "reviewer"
                    && children.iter().any(|child| child.role == "implementer")
                    && direct_dependency_indices(plan, i)
                        .iter()
                        .any(|&dep| dep < index)
                {
                    pending(&step.id)?;
                    step.depends_on = deps;
                }
            }
            next.steps.splice(index..=index, children);
        }
        GraphMutation::ReportBlocker { step_id, reason } => {
            pending(step_id)?;
            if reason.trim().is_empty() || reason.len() > MAX_PLAN_GOAL_BYTES {
                return Err(format!(
                    "blocker reason must be nonempty and at most {MAX_PLAN_GOAL_BYTES} bytes"
                ));
            }
        }
        GraphMutation::RequestVerification { step_id, id, task } => {
            fresh(id)?;
            next.steps.push(PlanStep {
                id: id.clone(),
                role: "reviewer".into(),
                task: task.clone(),
                timeout_ms: None,
                depends_on: vec![step_id.clone()],
                read_only: true,
                repair: false,
                repairs: None,
            });
        }
    }
    validate_plan(&next, target_exists)?;
    Ok(next)
}

/// Remove dispatch framing so a real tool result can be parsed strictly.
///
/// Handles the subprocess/in-process header line and the trailing sections the
/// dispatch tool appends (`[stderr]`, `[exit N]`, timeout markers).
fn strip_dispatch_framing(text: &str) -> &str {
    let mut text = text.trim();
    let mut cut = text.len();
    for marker in [
        "\n[stderr]",
        "\n[exit ",
        "\n[dispatch timed out",
        "\n[timed out",
    ] {
        if let Some(position) = text.find(marker) {
            cut = cut.min(position);
        }
    }
    text = text[..cut].trim();
    loop {
        let line_end = text.find('\n').unwrap_or(text.len());
        let line = text[..line_end].trim();
        // Both real headers end in `]`:
        //   [dispatch {role} · {harness} / {model} · {status}]
        //   [dispatch {role} harness=… model=… status=… mode=in-process]
        if line.starts_with("[dispatch ") && line.ends_with(']') {
            text = text[line_end..].trim_start();
        } else {
            break;
        }
    }
    text
}

/// Parse a reviewer output from real dispatch framing.
///
/// The extraction itself lives in `barricade::extract_reviewer_verdict`, so the
/// parent and the child barricade always agree on what one valid verdict is:
/// bare JSON, one fenced object, or a single unambiguous object surrounded by
/// prose. Zero candidates means no verdict; conflicting candidates are an
/// explicit ambiguity error.
fn parse_reviewer_verdict(output: &str) -> std::result::Result<Option<ReviewerVerdict>, String> {
    barricade::extract_reviewer_verdict(strip_dispatch_framing(output))
}

/// Truncate `text` to at most `max_bytes`, on a char boundary, with `marker`.
///
/// The result never exceeds `max_bytes`, even when the marker alone is longer
/// than the budget.
fn truncate_text(text: &str, max_bytes: usize, marker: &str) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if marker.len() >= max_bytes {
        return marker[..floor_char_boundary(marker, max_bytes)].to_string();
    }
    let boundary = floor_char_boundary(text, max_bytes - marker.len());
    format!("{}{marker}", &text[..boundary])
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

const REVIEW_FINDINGS_HEADER: &str = "\n\n[REVIEW FINDINGS]\n";
const IMPLEMENTER_EVIDENCE_HEADER: &str = "\n\n[IMPLEMENTER EVIDENCE]\n";
const TASK_TRUNCATION_MARKER: &str = "\n[truncated]";

fn truncate_plan_task(task: &str) -> String {
    truncate_text(task, MAX_PLAN_TASK_BYTES, TASK_TRUNCATION_MARKER)
}

/// Direct dependencies of one step, including the legacy reviewer rule: a
/// reviewer with no `depends_on` audits the nearest preceding implementer.
pub(crate) fn direct_dependency_indices(plan: &TeamPlan, index: usize) -> Vec<usize> {
    let step = &plan.steps[index];
    if !step.depends_on.is_empty() {
        return step
            .depends_on
            .iter()
            .filter_map(|id| plan.steps.iter().position(|candidate| &candidate.id == id))
            .collect();
    }
    if step.role == "reviewer" {
        if let Some(prior) = plan.steps[..index]
            .iter()
            .rposition(|candidate| candidate.role == "implementer")
        {
            return vec![prior];
        }
    }
    Vec::new()
}

/// Every dependency reachable from `index`, sorted by plan order.
fn transitive_dependency_indices(plan: &TeamPlan, index: usize) -> Vec<usize> {
    let mut seen = vec![false; plan.steps.len()];
    let mut found = Vec::new();
    let mut stack = direct_dependency_indices(plan, index);
    while let Some(dependency) = stack.pop() {
        if seen[dependency] {
            continue;
        }
        seen[dependency] = true;
        found.push(dependency);
        stack.extend(direct_dependency_indices(plan, dependency));
    }
    found.sort_unstable();
    found
}

/// Implementers in the reviewer's transitive dependency closure, in plan
/// order. Evidence comes from this set only; never from unrelated later work.
fn transitive_implementer_indices(plan: &TeamPlan, index: usize) -> Vec<usize> {
    let mut implementers: Vec<usize> = transitive_dependency_indices(plan, index)
        .into_iter()
        .filter(|&dependency| plan.steps[dependency].role == "implementer")
        .collect();
    implementers.sort_unstable();
    implementers.dedup();
    implementers
}

/// The implementer a NEEDS_FIX repair re-runs: the explicit `repairs` target,
/// or the sole transitive implementer. Validation guarantees one exists for a
/// repair-capable reviewer.
fn repair_target_index(plan: &TeamPlan, index: usize) -> Option<usize> {
    let step = &plan.steps[index];
    if let Some(repairs) = &step.repairs {
        return plan
            .steps
            .iter()
            .position(|candidate| &candidate.id == repairs && candidate.role == "implementer");
    }
    let implementers = transitive_implementer_indices(plan, index);
    (implementers.len() == 1).then_some(implementers[0])
}

/// Build a reviewer task with every implementer in its dependency closure,
/// bounded and labeled by step id. The base task and the evidence share the
/// task cap, so a huge evidence blob can never overrun the child argv limit.
fn reviewer_task_for(
    plan: &TeamPlan,
    reviewer_index: usize,
    base_task: &str,
    outcome: &PlanOutcome,
) -> String {
    let implementers = transitive_implementer_indices(plan, reviewer_index);
    let mut evidence: Vec<(&str, &str)> = Vec::new();
    for index in implementers {
        let id = plan.steps[index].id.as_str();
        if let Some(step) = outcome
            .steps
            .iter()
            .rev()
            .find(|step| step.role == "implementer" && step.id == id)
        {
            evidence.push((id, step.output.as_str()));
        }
    }
    if evidence.is_empty() {
        return truncate_plan_task(base_task);
    }

    let labels: Vec<String> = evidence
        .iter()
        .map(|(id, _)| format!("[step {id}]\n"))
        .collect();
    let label_bytes: usize = labels.iter().map(String::len).sum();
    let header_bytes = IMPLEMENTER_EVIDENCE_HEADER.len();
    let available = MAX_PLAN_TASK_BYTES.saturating_sub(header_bytes + label_bytes);
    // Preserve the task and at least some evidence; neither side can starve
    // the other even when one is huge.
    let base = truncate_text(base_task, available / 2, TASK_TRUNCATION_MARKER);
    let remaining = available.saturating_sub(base.len());
    let per_section = remaining / evidence.len().max(1);

    let mut task = String::new();
    task.push_str(&base);
    task.push_str(IMPLEMENTER_EVIDENCE_HEADER);
    for ((_, output), label) in evidence.iter().zip(labels.iter()) {
        let body_budget = per_section.saturating_sub(label.len() + 1);
        task.push_str(label);
        task.push_str(&truncate_text(output, body_budget, TASK_TRUNCATION_MARKER));
        task.push('\n');
    }
    // The budget arithmetic is meant to be exact, but the hard cap is a safety
    // invariant: clamp once at the end even if a pathological id/label slips
    // through with eight sections.
    truncate_text(&task, MAX_PLAN_TASK_BYTES, TASK_TRUNCATION_MARKER)
}

/// The exact suffix appended to a reviewer task for a verdict-format repair.
/// Keeping the wording here means every caller (and test) sees one string.
pub fn verdict_repair_suffix(attempt: u8) -> String {
    format!(
        "Return EXACTLY ONE JSON object: {{\"verdict\":\"PASS\"|\"NEEDS_FIX\",\"findings\":[...]}}. No prose, no examples. Automatic repair attempt {attempt}/{MAX_VERDICT_REPAIRS}."
    )
}

/// Append the verdict-repair suffix, plus the exact refusal the previous reply
/// earned, without exceeding the task cap. The base task is truncated first, so
/// the instructions always survive.
fn reviewer_task_with_repair(base: &str, attempt: u8, refusal: Option<&str>) -> String {
    let mut suffix = String::new();
    if let Some(refusal) = refusal {
        suffix.push_str("\n\n[REVIEWER BARRICADE REFUSAL]\n");
        suffix.push_str(
            "Your previous reply was refused because it did not contain exactly one valid \
             structured verdict. Reason: ",
        );
        suffix.push_str(refusal);
        suffix.push('\n');
    }
    suffix.push_str("\n\n");
    suffix.push_str(&verdict_repair_suffix(attempt));
    let base_budget = MAX_PLAN_TASK_BYTES.saturating_sub(suffix.len());
    let base = truncate_text(base, base_budget, TASK_TRUNCATION_MARKER);
    format!("{base}{suffix}")
}

/// Detail strings the artifact edge attaches to a barricade refusal. These are
/// the typed refusal code and the human detail, kept as markers so a
/// subprocess's JSON envelope is recognized without depending on its layout.
const BARRICADE_REFUSAL_MARKERS: [&str; 5] = [
    "malformed_barricade_artifact",
    "MalformedBarricadeArtifact",
    "artifact contains raw prose outside JSON",
    "artifact does not satisfy schema",
    "artifact is not valid JSON",
];

/// True when a dispatched reviewer result is a barricade/verdict-format
/// refusal rather than a transport failure. Timeouts, cancellation and crashes
/// are real failures and are never recoverable this way.
fn is_barricade_refusal_result(result: &InProcessDispatchResult) -> bool {
    if !result.is_error {
        return false;
    }
    if matches!(result.status.as_str(), "cancelled" | "timed_out") {
        return false;
    }
    // The status alone is not enough: a child can also be refused for a
    // non-artifact reason (for example a toolset grant). Only the typed
    // barricade markers make a refusal recoverable by re-asking for a verdict.
    BARRICADE_REFUSAL_MARKERS
        .iter()
        .any(|marker| result.output.contains(marker))
}

fn is_barricade_error(error: &RuntimeError) -> bool {
    error.refusal_reason() == Some(RefusalReason::MalformedBarricadeArtifact)
        || matches!(error, RuntimeError::MalformedBarricadeArtifact(_))
}

/// Turn an in-process barricade refusal into the same shape a child process
/// reports, so both dispatch transports share one repair path.
fn refused_dispatch_result(error: RuntimeError) -> InProcessDispatchResult {
    InProcessDispatchResult {
        status: "refused".to_string(),
        output: error.to_string(),
        is_error: true,
    }
}

/// Bounded refusal evidence for the repair task and the stopped reason.
fn barricade_refusal_detail(result: &InProcessDispatchResult) -> Option<String> {
    if !is_barricade_refusal_result(result) {
        return None;
    }
    let cleaned = strip_dispatch_framing(&result.output).trim();
    if cleaned.is_empty() {
        return None;
    }
    // A subprocess refusal envelope carries the typed code and detail.
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(cleaned) {
        if let Some(detail) = value.get("detail").and_then(|detail| detail.as_str()) {
            let reason = value
                .get("reason")
                .and_then(|reason| reason.as_str())
                .unwrap_or("malformed_barricade_artifact");
            return Some(format!(
                "{reason}: {}",
                truncate_text(detail, 768, "[truncated]")
            ));
        }
    }
    Some(truncate_text(cleaned, 1024, "[truncated]"))
}

fn real_failure_reason(step: &PlanStep, result: &InProcessDispatchResult) -> String {
    if result.status == "cancelled" {
        "cancelled".to_string()
    } else {
        format!("step {:?} failed with status {:?}", step.id, result.status)
    }
}

fn verdict_failure_reason(
    parsed: &std::result::Result<Option<ReviewerVerdict>, String>,
    result: &InProcessDispatchResult,
) -> String {
    if let Some(detail) = barricade_refusal_detail(result) {
        return detail;
    }
    match parsed {
        Ok(None) => "reviewer verdict unparseable".to_string(),
        Err(reason) => reason.clone(),
        Ok(Some(_)) => "reviewer verdict parse error".to_string(),
    }
}

/// Dispatch one plan step, enforcing read-only for a sequential reader on a
/// clone. Shared by the initial dispatch and every verdict-repair retry so a
/// read-only reviewer never gains write access during a repair.
fn dispatch_plan_step<R: PlanRunner>(
    runner: &mut R,
    step: &PlanStep,
    task: &str,
    timeout_ms: u64,
) -> Result<InProcessDispatchResult> {
    if is_read_only(step) && runner.supports_step_read_only() {
        let mut reader = runner.clone();
        reader.set_read_only(true);
        reader.dispatch_step(step, task, timeout_ms)
    } else {
        runner.dispatch_step(step, task, timeout_ms)
    }
}

/// Re-dispatch a reviewer whose reply the barricade refused, up to
/// [`MAX_VERDICT_REPAIRS`] times. No write ever happens here: only the same
/// reviewer is asked to restate its verdict. Returns the first parsed verdict,
/// or a stop reason once the budget is exhausted or a non-barricade failure is
/// observed.
fn recover_reviewer_verdict<R: PlanRunner>(
    plan: &TeamPlan,
    index: usize,
    runner: &mut R,
    timeout_ms: u64,
    outcome: &mut PlanOutcome,
    base_task: &str,
    mut result: InProcessDispatchResult,
) -> std::result::Result<ReviewerVerdict, String> {
    let step = &plan.steps[index];
    let mut verdict_repairs = 0u8;
    loop {
        if result.is_error && !is_barricade_refusal_result(&result) {
            return Err(real_failure_reason(step, &result));
        }
        let parsed = parse_reviewer_verdict(&result.output);
        match parsed {
            Ok(Some(verdict)) => return Ok(verdict),
            other => {
                let reason = verdict_failure_reason(&other, &result);
                if verdict_repairs >= MAX_VERDICT_REPAIRS {
                    return Err(reason);
                }
                let attempt = verdict_repairs.saturating_add(1);
                let repair_task = reviewer_task_with_repair(base_task, attempt, Some(&reason));
                if runner.is_cancelled() {
                    return Err("cancelled".to_string());
                }
                let review_timeout = step_timeout_ms(step, timeout_ms);
                result = match dispatch_plan_step(runner, step, &repair_task, review_timeout) {
                    Ok(result) => result,
                    Err(error) => {
                        if is_barricade_error(&error) {
                            refused_dispatch_result(error)
                        } else {
                            return Err(format!("dispatch {:?} failed: {error}", step.id));
                        }
                    }
                };
                verdict_repairs = attempt;
                outcome.repairs = outcome.repairs.saturating_add(1);
                outcome.steps.push(step_outcome(step, &result));
            }
        }
    }
}

/// Execute a plan in dependency waves.
///
/// Every step whose dependencies already ran joins the next wave.
/// Repair-capable reviewers run before other same-wave steps; the rest run in
/// plan-index order. A wave is parallel only when every step is a read-only
/// reviewer, the runner can enforce read-only, and `max_parallel > 1`. Then
/// each step gets its own cloned runner and runs concurrently, up to
/// `max_parallel`, and results are restored to plan-index order. Every other
/// wave (any writer, any repair-capable reviewer, or a single step) runs
/// sequentially with the shared runner exactly as before: NEEDS_FIX re-runs
/// the dependency closure's repair target, evidence is injected, and
/// cancellation is checked before every dispatch.
///
/// A runner error or `is_error` step stops the whole plan. A read-only
/// reviewer never repairs: `NEEDS_FIX` is recorded as the verdict, the plan
/// stops with [`READ_ONLY_REPAIR_STOP`], and nothing is written.
pub fn execute_plan<R: PlanRunner>(
    plan: &TeamPlan,
    runner: &mut R,
    timeout_ms: u64,
) -> PlanOutcome {
    execute_plan_with_options(plan, runner, timeout_ms, &PlanRunOptions::default())
}

/// Like [`execute_plan`], with explicit execution-time [`PlanRunOptions`]
/// (such as opting into Stage 2 `--parallel-writers` isolated git worktrees).
pub fn execute_plan_with_options<R: PlanRunner>(
    plan: &TeamPlan,
    runner: &mut R,
    timeout_ms: u64,
    options: &PlanRunOptions,
) -> PlanOutcome {
    let mut outcome = PlanOutcome {
        goal: plan.goal.clone(),
        steps: Vec::new(),
        rounds: 0,
        repairs: 0,
        verdict: None,
        stopped: None,
    };
    let max_rounds = plan.max_rounds.min(HARD_MAX_PLAN_ROUNDS);
    let max_parallel = parallel_limit(plan);
    let mut worktree_wave_index: usize = 0;

    let mut graph: Option<GraphSnapshot> = None;
    loop {
        if runner.is_cancelled() {
            outcome.stopped = Some("cancelled".to_string());
            break;
        }
        let revision = graph.as_ref().map_or(0, |g| g.revision);
        match runner.graph_snapshot(revision) {
            Ok(Some(next)) => {
                let current = graph.as_ref().map_or(plan, |g| &g.plan);
                if let Err(reason) = check_snapshot(current, revision, &next, &outcome) {
                    outcome.stopped = Some(reason);
                    break;
                }
                graph = Some(next);
            }
            Ok(None) => {}
            Err(error) => {
                outcome.stopped = Some(format!("cannot refresh plan graph: {error}"));
                break;
            }
        }
        let plan = graph.as_ref().map_or(plan, |g| &g.plan);
        let revision = graph.as_ref().map_or(0, |g| g.revision);
        // Only successful waves continue here. Match by stable ID, since
        // decomposition can shift every subsequent index, including cached ones.
        let done = |i: usize| outcome.steps.iter().any(|s| s.id == plan.steps[i].id);
        let blocker = |step: &PlanStep| graph.as_ref().and_then(|g| g.blockers.get(&step.id));
        let wave: Vec<_> = (0..plan.steps.len())
            .filter(|&i| {
                !done(i)
                    && blocker(&plan.steps[i]).is_none()
                    && direct_dependency_indices(plan, i).into_iter().all(done)
            })
            .collect();
        if wave.is_empty() {
            // Independent branches may finish before a blocker stops the run.
            if let Some((id, reason)) = plan
                .steps
                .iter()
                .find_map(|s| blocker(s).map(|reason| (&s.id, reason)))
            {
                outcome.stopped = Some(format!("step {id:?} blocked: {reason}"));
            } else if (0..plan.steps.len()).any(|i| !done(i)) {
                outcome.stopped = Some("plan has no ready steps".into());
            }
            break;
        }
        let all_readers = wave.iter().all(|&index| is_read_only(&plan.steps[index]));
        // A parallel reader wave is safe only when the runner can make the
        // child physically unable to write. External targets serialize.
        if all_readers && max_parallel > 1 && wave.len() > 1 && runner.supports_read_only() {
            if !execute_parallel_wave(
                plan,
                &wave,
                runner,
                timeout_ms,
                max_parallel,
                &mut outcome,
                revision,
            ) {
                break;
            }
            continue;
        }
        // Stage 2 opt-in parallel writers: only when explicitly requested on
        // the plan or CLI options, every step in the wave is a non-reviewer
        // writer, and the runner guarantees isolated git worktrees + explicit
        // conflict-checked integration. When unavailable (e.g. non-git dir or
        // unborn repo), gracefully fall back to sequential with an explicit
        // reason recorded in diagnostics and the plan journal.
        let all_writers = wave.iter().all(|&index| {
            plan.steps[index].role != "reviewer" && !is_read_only(&plan.steps[index])
        });
        let want_isolated_worktrees = plan.isolated_worktrees || options.isolated_worktrees;
        let mut fallback_wave: Option<(usize, Vec<String>, String, std::time::Instant)> = None;
        if want_isolated_worktrees && all_writers && max_parallel > 1 && wave.len() > 1 {
            let unavailable = if !runner.supports_worktree_isolation() {
                Some(
                    runner
                        .worktree_isolation_unavailable_reason()
                        .unwrap_or_else(|| {
                            "runner does not support isolated git worktrees".to_string()
                        }),
                )
            } else {
                runner.worktree_isolation_unavailable_reason()
            };
            if let Some(reason) = unavailable {
                worktree_wave_index += 1;
                let step_ids: Vec<String> =
                    wave.iter().map(|&idx| plan.steps[idx].id.clone()).collect();
                crate::diagnostics::record(
                    crate::diagnostics::DiagnosticEventKind::WorkerStart,
                    Some("plan"),
                    format!(
                        "worktree wave {worktree_wave_index} falling back to sequential for {:?}: {reason}",
                        step_ids
                    ),
                );
                fallback_wave = Some((
                    worktree_wave_index,
                    step_ids,
                    reason,
                    std::time::Instant::now(),
                ));
            } else {
                worktree_wave_index += 1;
                if !execute_parallel_worktree_wave(
                    plan,
                    &wave,
                    runner,
                    timeout_ms,
                    max_parallel,
                    &mut outcome,
                    revision,
                    worktree_wave_index,
                ) {
                    break;
                }
                continue;
            }
        }
        // Repair-capable reviewers run first inside a wave so a same-wave
        // dependent sees the repaired implementer, never the stale one.
        let mut ordered = wave;
        ordered.sort_by_key(|&index| (!is_repair_capable_reviewer(&plan.steps[index]), index));
        let mut continue_plan = true;
        for index in ordered {
            if runner.is_cancelled() {
                outcome.stopped = Some("cancelled".to_string());
                continue_plan = false;
                break;
            }
            if !execute_sequential_step(plan, index, runner, timeout_ms, max_rounds, &mut outcome) {
                continue_plan = false;
                break;
            }
            if runner.graph_changed(revision) {
                break;
            }
        }
        if let Some((wave_index, steps, reason, started)) = fallback_wave {
            runner.record_worktree_wave(&WorktreeWaveRecord {
                wave_index,
                steps,
                parallel: false,
                status: WorktreeWaveStatus::SequentialFallback,
                integrated_steps: Vec::new(),
                conflict_step: None,
                wave_wall_ms: started.elapsed().as_millis() as u64,
                setup_wall_ms: None,
                integrate_wall_ms: None,
                detail: Some(reason),
            });
        }
        if !continue_plan {
            break;
        }
    }

    outcome
}

fn check_snapshot(
    current: &TeamPlan,
    revision: usize,
    next: &GraphSnapshot,
    outcome: &PlanOutcome,
) -> std::result::Result<(), String> {
    if next.revision <= revision || next.revision > MAX_PLAN_MUTATIONS {
        return Err("invalid plan graph revision".into());
    }
    if current.goal != next.plan.goal
        || current.max_rounds != next.plan.max_rounds
        || current.max_parallel != next.plan.max_parallel
        || current.isolated_worktrees != next.plan.isolated_worktrees
    {
        return Err("graph mutation changed plan settings".into());
    }
    validate_plan(&next.plan, |_| true)?;
    for done in &outcome.steps {
        if next.blockers.contains_key(&done.id)
            || next.plan.steps.iter().find(|s| s.id == done.id)
                != current.steps.iter().find(|s| s.id == done.id)
        {
            return Err(format!(
                "graph mutation changed completed step {:?}",
                done.id
            ));
        }
    }
    Ok(())
}

/// Run one sequential step. Returns false when the plan must stop (an error, a
/// cancelled dispatch, or an exhausted repair budget).
fn execute_sequential_step<R: PlanRunner>(
    plan: &TeamPlan,
    index: usize,
    runner: &mut R,
    timeout_ms: u64,
    max_rounds: u8,
    outcome: &mut PlanOutcome,
) -> bool {
    let step = &plan.steps[index];
    if runner.is_cancelled() {
        outcome.stopped = Some("cancelled".to_string());
        return false;
    }
    if let Some(completed) = runner.completed_step_outcome(step) {
        if step.role == "reviewer" {
            if let Ok(Some(verdict)) = parse_reviewer_verdict(&completed.output) {
                outcome.verdict = Some(verdict);
            }
        }
        outcome.steps.push(completed);
        return true;
    }
    let initial_task = if step.role == "reviewer" {
        reviewer_task_for(plan, index, &step.task, outcome)
    } else {
        truncate_plan_task(&step.task)
    };
    let step_timeout = step_timeout_ms(step, timeout_ms);
    // A sequential read-only reviewer still runs under an enforced read-only
    // child when the runner supports it. Use a clone so the flag can never
    // leak to a later implementer on the shared runner. A parallel wave still
    // requires `supports_read_only`; this weaker per-step check lets a harness
    // with a native read-only mode enforce its own sequential step.
    crate::diagnostics::record(
        crate::diagnostics::DiagnosticEventKind::WorkerStart,
        Some("plan"),
        format!(
            "step {:?} role={} timeout_ms={} read_only={}",
            step.id,
            step.role,
            step_timeout,
            is_read_only(step)
        ),
    );
    let result = match dispatch_plan_step(runner, step, &initial_task, step_timeout) {
        Ok(result) => result,
        Err(error) => {
            // A reviewer whose reply the barricade refuses is a recoverable
            // verdict-format failure, not a transport failure. Route it into
            // the bounded repair loop instead of failing the whole plan.
            if step.role == "reviewer" && is_barricade_error(&error) {
                let result = refused_dispatch_result(error);
                crate::diagnostics::record(
                    crate::diagnostics::DiagnosticEventKind::WorkerFinish,
                    Some("plan"),
                    format!(
                        "step {:?} role={} status={} error={}",
                        step.id, step.role, result.status, result.is_error
                    ),
                );
                outcome.steps.push(step_outcome(step, &result));
                if can_repair(step) {
                    return execute_reviewer_repairs(
                        plan,
                        index,
                        runner,
                        timeout_ms,
                        max_rounds,
                        outcome,
                        initial_task,
                        result,
                    );
                }
                let stop_reason = no_repair_stop_reason(step);
                return execute_no_repair_reviewer(
                    plan,
                    index,
                    runner,
                    timeout_ms,
                    outcome,
                    &initial_task,
                    result,
                    stop_reason,
                );
            }
            crate::diagnostics::record_error(
                error_class(&error),
                Some("plan"),
                format!("step {:?} dispatch failed: {error}", step.id),
            );
            outcome.stopped = Some(format!("dispatch {:?} failed: {error}", step.id));
            return false;
        }
    };
    crate::diagnostics::record(
        crate::diagnostics::DiagnosticEventKind::WorkerFinish,
        Some("plan"),
        format!(
            "step {:?} role={} status={} error={}",
            step.id, step.role, result.status, result.is_error
        ),
    );
    if result.is_error && step.role == "reviewer" && is_barricade_refusal_result(&result) {
        // A barricade refusal is a format failure, not the reviewer's final
        // word. Record the attempt (evidence) but route into the bounded
        // verdict-repair loop; only an exhausted budget or a real transport
        // failure may stop the plan.
        outcome.steps.push(step_outcome(step, &result));
        if can_repair(step) {
            return execute_reviewer_repairs(
                plan,
                index,
                runner,
                timeout_ms,
                max_rounds,
                outcome,
                initial_task,
                result,
            );
        }
        let stop_reason = no_repair_stop_reason(step);
        return execute_no_repair_reviewer(
            plan,
            index,
            runner,
            timeout_ms,
            outcome,
            &initial_task,
            result,
            stop_reason,
        );
    }
    outcome.steps.push(step_outcome(step, &result));
    if result.is_error {
        outcome.stopped = Some(real_failure_reason(step, &result));
        return false;
    }
    if step.role != "reviewer" {
        if let Some(completed) = outcome.steps.last().cloned() {
            runner.record_step_completed(step, &completed);
        }
        return true;
    }
    if !can_repair(step) {
        let stop_reason = no_repair_stop_reason(step);
        return execute_no_repair_reviewer(
            plan,
            index,
            runner,
            timeout_ms,
            outcome,
            &initial_task,
            result,
            stop_reason,
        );
    }
    execute_reviewer_repairs(
        plan,
        index,
        runner,
        timeout_ms,
        max_rounds,
        outcome,
        initial_task,
        result,
    )
}

fn no_repair_stop_reason(step: &PlanStep) -> &'static str {
    if is_read_only(step) {
        READ_ONLY_REPAIR_STOP
    } else {
        "reviewer requested repair but repair is disabled"
    }
}

/// Run a reviewer that may not repair. Verdict-format repairs are still
/// allowed: re-asking a read-only reviewer to restate its verdict writes
/// nothing. A NEEDS_FIX verdict stops the plan because the reviewer cannot
/// write.
#[allow(clippy::too_many_arguments)]
fn execute_no_repair_reviewer<R: PlanRunner>(
    plan: &TeamPlan,
    index: usize,
    runner: &mut R,
    timeout_ms: u64,
    outcome: &mut PlanOutcome,
    base_task: &str,
    result: InProcessDispatchResult,
    stop_reason: &str,
) -> bool {
    let step = &plan.steps[index];
    match recover_reviewer_verdict(plan, index, runner, timeout_ms, outcome, base_task, result) {
        Ok(verdict) => {
            let needs_fix = verdict.verdict == "NEEDS_FIX";
            outcome.verdict = Some(verdict);
            if needs_fix {
                outcome.stopped = Some(stop_reason.to_string());
                return false;
            }
            if let Some(completed) = outcome.steps.last().cloned() {
                runner.record_step_completed(step, &completed);
            }
            true
        }
        Err(reason) => {
            outcome.stopped = Some(reason);
            false
        }
    }
}

/// Run a repair-capable reviewer: verdict-format repairs and NEEDS_FIX repair
/// loops. A barricade refusal from any reviewer dispatch entering this loop is
/// treated as a format failure and consumes the bounded verdict-repair budget;
/// a timeout, cancellation or crash stops immediately.
#[allow(clippy::too_many_arguments)]
fn execute_reviewer_repairs<R: PlanRunner>(
    plan: &TeamPlan,
    index: usize,
    runner: &mut R,
    timeout_ms: u64,
    max_rounds: u8,
    outcome: &mut PlanOutcome,
    initial_task: String,
    mut result: InProcessDispatchResult,
) -> bool {
    let step = &plan.steps[index];
    // The task that produced `result`; a verdict-format repair appends the
    // suffix to this same reviewer task (never the implementer).
    let mut review_base = initial_task;
    // Local to this reviewer encounter: a later reviewer step gets its own
    // two repair attempts even if this one used both. `outcome.repairs`
    // stays the aggregate reported to the operator.
    let mut verdict_repairs = 0u8;

    loop {
        if result.is_error && !is_barricade_refusal_result(&result) {
            outcome.stopped = Some(real_failure_reason(step, &result));
            return false;
        }
        let parsed = parse_reviewer_verdict(&result.output);
        let verdict = match parsed {
            Ok(Some(verdict)) => verdict,
            other => {
                let reason = verdict_failure_reason(&other, &result);
                if verdict_repairs >= MAX_VERDICT_REPAIRS {
                    outcome.stopped = Some(reason);
                    return false;
                }
                let attempt = verdict_repairs.saturating_add(1);
                let repair_task = reviewer_task_with_repair(&review_base, attempt, Some(&reason));
                if runner.is_cancelled() {
                    outcome.stopped = Some("cancelled".to_string());
                    return false;
                }
                let review_timeout = step_timeout_ms(step, timeout_ms);
                result = match dispatch_plan_step(runner, step, &repair_task, review_timeout) {
                    Ok(result) => result,
                    Err(error) => {
                        if is_barricade_error(&error) {
                            refused_dispatch_result(error)
                        } else {
                            outcome.stopped =
                                Some(format!("dispatch {:?} failed: {error}", step.id));
                            return false;
                        }
                    }
                };
                verdict_repairs = attempt;
                outcome.repairs = outcome.repairs.saturating_add(1);
                outcome.steps.push(step_outcome(step, &result));
                // The next iteration decides whether this attempt is a format
                // failure (repair again), a real failure (stop), or a verdict.
                continue;
            }
        };
        outcome.verdict = Some(verdict.clone());
        if verdict.verdict == "PASS" {
            let completed = step_outcome(step, &result);
            runner.record_step_completed(step, &completed);
            return true;
        }
        if outcome.rounds >= max_rounds {
            return false;
        }

        let Some(implementer_index) = repair_target_index(plan, index) else {
            outcome.stopped = Some("no implementer step to re-run".to_string());
            return false;
        };
        let implementer_id = plan.steps[implementer_index].id.clone();
        let implementer_task = plan.steps[implementer_index].task.as_str();
        // Bound components before formatting so a huge reviewer findings blob
        // can never build a full over-cap string.
        let findings_json =
            serde_json::to_string(&verdict.findings).unwrap_or_else(|_| "[]".to_string());
        let base_budget = MAX_PLAN_TASK_BYTES.saturating_sub(REVIEW_FINDINGS_HEADER.len());
        let base_task = truncate_text(implementer_task, base_budget, TASK_TRUNCATION_MARKER);
        let findings_budget =
            MAX_PLAN_TASK_BYTES.saturating_sub(base_task.len() + REVIEW_FINDINGS_HEADER.len());
        let findings = truncate_text(&findings_json, findings_budget, TASK_TRUNCATION_MARKER);
        let repair_task = format!("{base_task}{REVIEW_FINDINGS_HEADER}{findings}");

        if runner.is_cancelled() {
            outcome.stopped = Some("cancelled".to_string());
            return false;
        }
        let implementer_timeout = step_timeout_ms(&plan.steps[implementer_index], timeout_ms);
        let repair = match runner.dispatch_step(
            &plan.steps[implementer_index],
            &repair_task,
            implementer_timeout,
        ) {
            Ok(result) => result,
            Err(error) => {
                outcome.stopped = Some(format!("dispatch {implementer_id:?} failed: {error}"));
                return false;
            }
        };
        let repaired = step_outcome(&plan.steps[implementer_index], &repair);
        outcome.steps.push(repaired.clone());
        if !repaired.is_error {
            runner.record_step_completed(&plan.steps[implementer_index], &repaired);
        }
        if repair.is_error {
            outcome.stopped = Some(if repair.status == "cancelled" {
                "cancelled".to_string()
            } else {
                format!(
                    "step {implementer_id:?} failed with status {:?}",
                    repair.status
                )
            });
            return false;
        }
        outcome.rounds = outcome.rounds.saturating_add(1);

        let review_task = reviewer_task_for(plan, index, &step.task, outcome);
        review_base = review_task.clone();
        if runner.is_cancelled() {
            outcome.stopped = Some("cancelled".to_string());
            return false;
        }
        let review_timeout = step_timeout_ms(step, timeout_ms);
        result = match dispatch_plan_step(runner, step, &review_task, review_timeout) {
            Ok(result) => result,
            Err(error) => {
                if is_barricade_error(&error) {
                    refused_dispatch_result(error)
                } else {
                    outcome.stopped = Some(format!("dispatch {:?} failed: {error}", step.id));
                    return false;
                }
            }
        };
        outcome.steps.push(step_outcome(step, &result));
        // The loop top decodes this attempt: a barricade refusal consumes a
        // verdict repair, a real failure stops, and a verdict continues the
        // normal NEEDS_FIX/PASS decision.
    }
}

/// Run a wave of non-reviewer writer steps concurrently in isolated worktrees,
/// then integrate their changes sequentially with conflict detection and
/// controlled atomic rollback.
#[allow(clippy::too_many_arguments)]
fn execute_parallel_worktree_wave<R: PlanRunner>(
    plan: &TeamPlan,
    wave: &[usize],
    runner: &mut R,
    timeout_ms: u64,
    max_parallel: usize,
    outcome: &mut PlanOutcome,
    revision: usize,
    wave_index: usize,
) -> bool {
    let wave_started = std::time::Instant::now();
    let mut to_run: Vec<usize> = Vec::new();
    for &index in wave {
        let step = &plan.steps[index];
        if let Some(completed) = runner.completed_step_outcome(step) {
            outcome.steps.push(completed);
        } else {
            to_run.push(index);
        }
    }

    if to_run.is_empty() {
        let _ = runner.graph_changed(revision);
        return true;
    }

    let wave_step_ids: Vec<String> = to_run
        .iter()
        .map(|&idx| plan.steps[idx].id.clone())
        .collect();

    if runner.is_cancelled() {
        runner.record_worktree_wave(&WorktreeWaveRecord {
            wave_index,
            steps: wave_step_ids,
            parallel: true,
            status: WorktreeWaveStatus::Cancelled,
            integrated_steps: Vec::new(),
            conflict_step: None,
            wave_wall_ms: wave_started.elapsed().as_millis() as u64,
            setup_wall_ms: Some(0),
            integrate_wall_ms: None,
            detail: Some("cancelled before worktree wave setup".to_string()),
        });
        outcome.stopped = Some("cancelled".to_string());
        return false;
    }

    let setup_started = std::time::Instant::now();
    if let Err(error) = runner.begin_worktree_wave() {
        let setup_wall_ms = setup_started.elapsed().as_millis() as u64;
        let reason = format!("worktree setup failed: {error}");
        runner.record_worktree_wave(&WorktreeWaveRecord {
            wave_index,
            steps: wave_step_ids,
            parallel: true,
            status: WorktreeWaveStatus::SetupFailed,
            integrated_steps: Vec::new(),
            conflict_step: None,
            wave_wall_ms: wave_started.elapsed().as_millis() as u64,
            setup_wall_ms: Some(setup_wall_ms),
            integrate_wall_ms: None,
            detail: Some(reason.clone()),
        });
        outcome.stopped = Some(reason);
        return false;
    }

    let mut pending: Vec<(usize, String, u64, R, Option<String>)> =
        Vec::with_capacity(to_run.len());
    for index in to_run {
        let step = &plan.steps[index];
        if runner.is_cancelled() {
            let setup_wall_ms = setup_started.elapsed().as_millis() as u64;
            for (prev_idx, _, _, _, prev_wt) in pending {
                if let Some(wt) = prev_wt {
                    runner.discard_worktree(&plan.steps[prev_idx].id, &wt);
                }
            }
            runner.finish_worktree_wave();
            runner.record_worktree_wave(&WorktreeWaveRecord {
                wave_index,
                steps: wave_step_ids,
                parallel: true,
                status: WorktreeWaveStatus::Cancelled,
                integrated_steps: Vec::new(),
                conflict_step: None,
                wave_wall_ms: wave_started.elapsed().as_millis() as u64,
                setup_wall_ms: Some(setup_wall_ms),
                integrate_wall_ms: None,
                detail: Some("cancelled during worktree setup".to_string()),
            });
            outcome.stopped = Some("cancelled".to_string());
            return false;
        }
        match runner.with_worktree(&step.id) {
            Ok((isolated, wt_id)) => {
                let task = truncate_plan_task(&step.task);
                let timeout = step_timeout_ms(step, timeout_ms);
                pending.push((index, task, timeout, isolated, wt_id));
            }
            Err(error) => {
                let setup_wall_ms = setup_started.elapsed().as_millis() as u64;
                for (prev_idx, _, _, _, prev_wt) in pending {
                    if let Some(wt) = prev_wt {
                        runner.discard_worktree(&plan.steps[prev_idx].id, &wt);
                    }
                }
                runner.finish_worktree_wave();
                let reason = format!("worktree setup failed for step {}: {error}", step.id);
                runner.record_worktree_wave(&WorktreeWaveRecord {
                    wave_index,
                    steps: wave_step_ids,
                    parallel: true,
                    status: WorktreeWaveStatus::SetupFailed,
                    integrated_steps: Vec::new(),
                    conflict_step: None,
                    wave_wall_ms: wave_started.elapsed().as_millis() as u64,
                    setup_wall_ms: Some(setup_wall_ms),
                    integrate_wall_ms: None,
                    detail: Some(reason.clone()),
                });
                outcome.stopped = Some(reason);
                return false;
            }
        }
    }
    let setup_wall_ms = setup_started.elapsed().as_millis() as u64;

    let effective_parallel = max_parallel
        .min(
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2),
        )
        .max(1);

    let mut results: Vec<(usize, StepOutcome, Option<String>)> = Vec::with_capacity(pending.len());
    let mut had_error = false;
    let mut cancelled = false;

    for chunk in pending.chunks_mut(effective_parallel) {
        if runner.is_cancelled() {
            cancelled = true;
            break;
        }
        let batch: Vec<(usize, StepOutcome, Option<String>)> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(chunk.len());
            for (index, task, timeout, isolated, wt_id) in chunk.iter_mut() {
                let idx = *index;
                let step = &plan.steps[idx];
                let step_id = step.id.clone();
                let step_role = step.role.clone();
                let task_ref = task.as_str();
                let step_timeout = *timeout;
                let wt_clone = wt_id.clone();
                let wt_for_panic = wt_id.clone();
                let handle = scope.spawn(move || {
                    let out = match isolated.dispatch_step(step, task_ref, step_timeout) {
                        Ok(result) => StepOutcome {
                            id: step.id.clone(),
                            role: step.role.clone(),
                            status: result.status,
                            output: result.output,
                            is_error: result.is_error,
                        },
                        Err(error) => StepOutcome {
                            id: step.id.clone(),
                            role: step.role.clone(),
                            status: "error".to_string(),
                            output: error.to_string(),
                            is_error: true,
                        },
                    };
                    (idx, out, wt_clone)
                });
                handles.push((idx, step_id, step_role, wt_for_panic, handle));
            }
            handles
                .into_iter()
                .map(|(idx, step_id, step_role, wt_clone, h)| match h.join() {
                    Ok(res) => res,
                    Err(_) => (
                        idx,
                        StepOutcome {
                            id: step_id,
                            role: step_role,
                            status: "error".to_string(),
                            output: "worktree worker thread panicked".to_string(),
                            is_error: true,
                        },
                        wt_clone,
                    ),
                })
                .collect()
        });

        for (idx, step_out, wt_id) in batch {
            if step_out.status == "cancelled" {
                cancelled = true;
            } else if step_out.is_error {
                had_error = true;
            }
            results.push((idx, step_out, wt_id));
        }
        if cancelled || had_error {
            break;
        }
        if runner.graph_changed(revision) {
            break;
        }
    }

    if cancelled || had_error {
        let rollback_started = std::time::Instant::now();
        let rollback_err = runner.rollback_worktree_wave().err();
        for (idx, _, _, _, wt_id) in &pending {
            if let Some(wt) = wt_id {
                runner.discard_worktree(&plan.steps[*idx].id, wt);
            }
        }
        runner.finish_worktree_wave();
        let integrate_wall_ms = rollback_started.elapsed().as_millis() as u64;
        let failed_ids: Vec<String> = results
            .iter()
            .filter(|(_, out, _)| out.is_error)
            .map(|(_, out, _)| out.id.clone())
            .collect();
        for (_, step_out, _) in results {
            outcome.steps.push(step_out);
        }
        let mut reason = if cancelled {
            "cancelled".to_string()
        } else {
            "parallel worktree step failed".to_string()
        };
        if let Some(err) = rollback_err {
            reason.push_str(&format!("; rollback failed: {err}"));
        }
        let detail = if failed_ids.is_empty() {
            Some(reason.clone())
        } else {
            Some(format!("{reason} (steps: {})", failed_ids.join(", ")))
        };
        runner.record_worktree_wave(&WorktreeWaveRecord {
            wave_index,
            steps: wave_step_ids,
            parallel: true,
            status: if cancelled {
                WorktreeWaveStatus::Cancelled
            } else {
                WorktreeWaveStatus::FailedRolledBack
            },
            integrated_steps: Vec::new(),
            conflict_step: None,
            wave_wall_ms: wave_started.elapsed().as_millis() as u64,
            setup_wall_ms: Some(setup_wall_ms),
            integrate_wall_ms: Some(integrate_wall_ms),
            detail,
        });
        outcome.stopped = Some(reason);
        return false;
    }

    // Discard worktrees for any later chunks skipped because the graph changed.
    if results.len() < pending.len() {
        for (idx, _, _, _, wt_id) in &pending[results.len()..] {
            if let Some(wt) = wt_id {
                runner.discard_worktree(&plan.steps[*idx].id, wt);
            }
        }
    }

    // Explicit deterministic integration stage in plan order. Buffer outcomes
    // until every step integrates cleanly so rolled-back steps are never
    // marked completed.
    let integrate_started = std::time::Instant::now();
    let mut integrated: Vec<(usize, StepOutcome)> = Vec::with_capacity(results.len());
    let mut integrated_step_ids: Vec<String> = Vec::with_capacity(results.len());
    let mut iter = results.into_iter();
    while let Some((idx, step_out, wt_id)) = iter.next() {
        let step = &plan.steps[idx];
        if let Some(ref wt) = wt_id {
            if let Err(conflict) = runner.integrate_worktree(&step.id, wt) {
                let rollback_err = runner.rollback_worktree_wave().err();
                // Preserve the conflicted worktree for inspection, and discard
                // any remaining unintegrated sibling worktrees so they are
                // never leaked on disk.
                for (rem_idx, _, rem_wt) in iter {
                    if let Some(rem_wt) = rem_wt {
                        runner.discard_worktree(&plan.steps[rem_idx].id, &rem_wt);
                    }
                }
                runner.finish_worktree_wave();
                let integrate_wall_ms = integrate_started.elapsed().as_millis() as u64;
                for (_, prev_out) in integrated {
                    outcome.steps.push(prev_out);
                }
                outcome.steps.push(step_out);
                let mut reason = format!(
                    "worktree integration conflict in step {}: {conflict}",
                    step.id
                );
                if let Some(err) = rollback_err {
                    reason.push_str(&format!("; rollback failed: {err}"));
                }
                runner.record_worktree_wave(&WorktreeWaveRecord {
                    wave_index,
                    steps: wave_step_ids,
                    parallel: true,
                    status: WorktreeWaveStatus::ConflictRolledBack,
                    integrated_steps: Vec::new(),
                    conflict_step: Some(step.id.clone()),
                    wave_wall_ms: wave_started.elapsed().as_millis() as u64,
                    setup_wall_ms: Some(setup_wall_ms),
                    integrate_wall_ms: Some(integrate_wall_ms),
                    detail: Some(reason.clone()),
                });
                outcome.stopped = Some(reason);
                return false;
            }
        }
        integrated_step_ids.push(step.id.clone());
        integrated.push((idx, step_out));
    }

    for (idx, step_out) in integrated {
        let step = &plan.steps[idx];
        runner.record_step_completed(step, &step_out);
        outcome.steps.push(step_out);
    }
    runner.finish_worktree_wave();
    let integrate_wall_ms = integrate_started.elapsed().as_millis() as u64;
    let wave_wall_ms = wave_started.elapsed().as_millis() as u64;
    runner.record_worktree_wave(&WorktreeWaveRecord {
        wave_index,
        steps: wave_step_ids.clone(),
        parallel: true,
        status: WorktreeWaveStatus::Integrated,
        integrated_steps: integrated_step_ids,
        conflict_step: None,
        wave_wall_ms,
        setup_wall_ms: Some(setup_wall_ms),
        integrate_wall_ms: Some(integrate_wall_ms),
        detail: None,
    });
    crate::diagnostics::record(
        crate::diagnostics::DiagnosticEventKind::WorkerFinish,
        Some("plan"),
        format!(
            "worktree wave {wave_index} integrated {:?} in {wave_wall_ms}ms (setup={setup_wall_ms}ms, integrate={integrate_wall_ms}ms)",
            wave_step_ids
        ),
    );
    let _ = runner.graph_changed(revision);
    true
}

/// Run a wave of read-only reviewers concurrently, at most `max_parallel` at a
/// time. Results are appended in plan-index order, never completion order.
fn execute_parallel_wave<R: PlanRunner>(
    plan: &TeamPlan,
    wave: &[usize],
    runner: &R,
    timeout_ms: u64,
    max_parallel: usize,
    outcome: &mut PlanOutcome,
    revision: usize,
) -> bool {
    for chunk in wave.chunks(max_parallel) {
        if runner.is_cancelled() {
            outcome.stopped = Some("cancelled".to_string());
            return false;
        }
        let mut results: Vec<(usize, Result<InProcessDispatchResult>)> = Vec::new();
        let mut recorder = runner.clone();
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for &index in chunk {
                // Checked before every spawn: a cancel mid-wave starts no
                // further readers.
                if runner.is_cancelled() {
                    break;
                }
                let step = &plan.steps[index];
                if let Some(completed) = runner.completed_step_outcome(step) {
                    results.push((
                        index,
                        Ok(InProcessDispatchResult {
                            status: completed.status,
                            output: completed.output,
                            is_error: completed.is_error,
                        }),
                    ));
                    continue;
                }
                let task = reviewer_task_for(plan, index, &step.task, outcome);
                let step_timeout = step_timeout_ms(step, timeout_ms);
                crate::diagnostics::record(
                    crate::diagnostics::DiagnosticEventKind::WorkerStart,
                    Some("plan"),
                    format!(
                        "reader {:?} role={} timeout_ms={}",
                        step.id, step.role, step_timeout
                    ),
                );
                let mut child = runner.clone();
                child.set_read_only(true);
                handles.push((
                    index,
                    scope.spawn(move || child.dispatch_step(step, &task, step_timeout)),
                ));
            }
            for (index, handle) in handles {
                let result = handle.join().unwrap_or_else(|_| {
                    Err(RuntimeError::Tool("plan worker panicked".to_string()))
                });
                results.push((index, result));
            }
        });

        let cancelled = runner.is_cancelled();
        let mut stop_reason: Option<String> = None;
        let mut needs_fix = false;
        for (index, result) in results {
            let step = &plan.steps[index];
            match result {
                Ok(result) => {
                    crate::diagnostics::record(
                        crate::diagnostics::DiagnosticEventKind::WorkerFinish,
                        Some("plan"),
                        format!(
                            "reader {:?} role={} status={} error={}",
                            step.id, step.role, result.status, result.is_error
                        ),
                    );
                    let completed = step_outcome(step, &result);
                    outcome.steps.push(completed.clone());
                    if result.is_error && is_barricade_refusal_result(&result) {
                        // A reader's barricade refusal is a verdict-format
                        // failure. Retry the same read-only reader through the
                        // bounded repair path; it still cannot write.
                        let base = reviewer_task_for(plan, index, &step.task, outcome);
                        let mut retry = runner.clone();
                        retry.set_read_only(true);
                        match recover_reviewer_verdict(
                            plan, index, &mut retry, timeout_ms, outcome, &base, result,
                        ) {
                            Ok(verdict) => {
                                if verdict.verdict == "PASS" {
                                    if let Some(last) = outcome.steps.last().cloned() {
                                        recorder.record_step_completed(step, &last);
                                    }
                                }
                                if verdict.verdict == "NEEDS_FIX" || outcome.verdict.is_none() {
                                    needs_fix |= verdict.verdict == "NEEDS_FIX";
                                    outcome.verdict = Some(verdict);
                                }
                            }
                            Err(reason) => stop_reason = Some(reason),
                        }
                        continue;
                    }
                    if result.is_error {
                        stop_reason = Some(real_failure_reason(step, &result));
                        continue;
                    }
                    match parse_reviewer_verdict(&result.output) {
                        Ok(Some(verdict)) => {
                            if verdict.verdict == "PASS" {
                                recorder.record_step_completed(step, &completed);
                            }
                            // A NEEDS_FIX from any reader dominates a PASS from
                            // another; never downgrade an already-bad verdict.
                            if verdict.verdict == "NEEDS_FIX" || outcome.verdict.is_none() {
                                needs_fix |= verdict.verdict == "NEEDS_FIX";
                                outcome.verdict = Some(verdict);
                            }
                        }
                        Ok(None) => {
                            stop_reason = Some("reviewer verdict unparseable".to_string());
                        }
                        Err(reason) => stop_reason = Some(reason),
                    }
                }
                Err(error) => {
                    stop_reason = Some(format!("dispatch {:?} failed: {error}", step.id));
                }
            }
        }
        if cancelled {
            outcome.stopped = Some("cancelled".to_string());
            return false;
        }
        if let Some(reason) = stop_reason {
            outcome.stopped = Some(reason);
            return false;
        }
        if needs_fix {
            outcome.stopped = Some(READ_ONLY_REPAIR_STOP.to_string());
            return false;
        }
        if runner.graph_changed(revision) {
            break;
        }
    }
    true
}

fn step_outcome(step: &PlanStep, result: &InProcessDispatchResult) -> StepOutcome {
    StepOutcome {
        id: step.id.clone(),
        role: step.role.clone(),
        status: result.status.clone(),
        output: result.output.clone(),
        is_error: result.is_error,
    }
}

fn is_failure_stop(reason: &str) -> bool {
    reason == "cancelled"
        || reason.starts_with("cancelled;")
        || reason.starts_with("parallel worktree step failed")
        || reason.starts_with("worktree setup failed")
        || reason.starts_with("dispatch ")
        || reason.contains(" failed with status ")
}

/// True when the final recorded attempt for any step id failed.
///
/// A repaired reviewer keeps its refused attempt as evidence, so a plain
/// `any(is_error)` would mark a plan failed after a successful verdict repair.
/// Only the last attempt for each step id represents that step's outcome.
pub fn plan_has_error(outcome: &PlanOutcome) -> bool {
    let mut last_attempt: Vec<(&str, bool)> = Vec::new();
    for step in &outcome.steps {
        if let Some(entry) = last_attempt
            .iter_mut()
            .find(|(id, _)| *id == step.id.as_str())
        {
            entry.1 = step.is_error;
        } else {
            last_attempt.push((step.id.as_str(), step.is_error));
        }
    }
    last_attempt.into_iter().any(|(_, is_error)| is_error)
}

/// Status precedence: failed, then blocked, then needs_fix, then pass.
///
/// Public so the CLI can map one plan status to exit codes and tone without
/// re-deriving the precedence (a stopped dispatch is `failed`, not merely
/// `blocked`).
pub fn plan_status(outcome: &PlanOutcome) -> &'static str {
    let has_error = plan_has_error(outcome);
    let failed_stop = outcome.stopped.as_deref().is_some_and(is_failure_stop);
    if has_error || failed_stop {
        return "failed";
    }
    if outcome.stopped.is_some() {
        return "blocked";
    }
    if outcome
        .verdict
        .as_ref()
        .is_some_and(|verdict| verdict.verdict == "NEEDS_FIX")
    {
        return "needs_fix";
    }
    // No step ever ran: there is no evidence behind a "pass".
    if outcome.steps.is_empty() {
        return "failed";
    }
    // Execution without a reviewer is not a reviewed pass. A deterministic
    // verifier is a separate Mark; only a reviewer verdict (or a reviewer step
    // that ran) supports "pass".
    let reviewed = outcome.verdict.is_some()
        || outcome
            .steps
            .last()
            .is_some_and(|step| step.role == "reviewer");
    if !reviewed {
        return "unverified";
    }
    "pass"
}

/// Render a bounded, human-readable result block for the orchestrator.
///
/// Every child-controlled component is capped before the fixed budget is
/// computed, so the tail (verdict/findings/stopped) always fits and survives.
/// Step bodies consume only what remains.
pub fn render_results_block(plan: &TeamPlan, outcome: &PlanOutcome) -> String {
    let goal = truncate_text(&plan.goal, MAX_RENDER_GOAL_BYTES, "[truncated]");
    let header = format!(
        "[MORPHEUS PLAN RESULT goal={} status={} rounds={} repairs={}]\n",
        goal,
        plan_status(outcome),
        outcome.rounds,
        outcome.repairs
    );
    let tail = render_tail(outcome);
    let step_headers: Vec<String> = outcome
        .steps
        .iter()
        .map(|step| {
            format!(
                "[step {} role={} status={}]\n",
                truncate_text(&step.id, MAX_PLAN_ID_BYTES, "[truncated]"),
                truncate_text(&step.role, MAX_RENDER_ROLE_BYTES, "[truncated]"),
                truncate_text(&step.status, MAX_RENDER_STEP_STATUS_BYTES, "[truncated]")
            )
        })
        .collect();
    let fixed = header.len()
        + tail.len()
        + step_headers
            .iter()
            .map(|step_header| step_header.len() + 1)
            .sum::<usize>();
    let available = MAX_PLAN_RESULT_BYTES.saturating_sub(fixed);
    let step_marker = "\n[step output truncated]\n[plan result truncated]";
    let marker = if outcome.steps.is_empty() || step_marker.len() > available {
        ""
    } else {
        step_marker
    };
    let per_step_budget = available.saturating_sub(marker.len()) / outcome.steps.len().max(1);

    let (block, _) = assemble_result_block(
        &header,
        &step_headers,
        &outcome.steps,
        per_step_budget,
        marker,
        &tail,
    );
    if block.len() <= MAX_PLAN_RESULT_BYTES {
        return block;
    }

    // Safety: empty step bodies first, keeping their headers.
    let (block, _) =
        assemble_result_block(&header, &step_headers, &outcome.steps, 0, marker, &tail);
    if block.len() <= MAX_PLAN_RESULT_BYTES {
        return block;
    }

    // Extreme fallback: drop the whole step section but never the tail. The
    // capped header + tail are always below the global cap.
    let marker = if header.len() + step_marker.len() + tail.len() <= MAX_PLAN_RESULT_BYTES {
        step_marker
    } else {
        ""
    };
    let mut block = header;
    block.push_str(marker);
    block.push_str(&tail);
    block
}

fn assemble_result_block(
    header: &str,
    step_headers: &[String],
    steps: &[StepOutcome],
    per_step_budget: usize,
    marker: &str,
    tail: &str,
) -> (String, bool) {
    let mut block = String::new();
    block.push_str(header);
    let mut truncated = false;
    for (step, step_header) in steps.iter().zip(step_headers.iter()) {
        block.push_str(step_header);
        let output = step.output.trim_end();
        let rendered = truncate_text(output, per_step_budget, "");
        if rendered.len() < output.len() {
            truncated = true;
        }
        block.push_str(&rendered);
        block.push('\n');
    }
    if truncated {
        block.push_str(marker);
    }
    block.push_str(tail);
    (block, truncated)
}

fn render_tail(outcome: &PlanOutcome) -> String {
    let mut tail = String::new();
    if let Some(verdict) = &outcome.verdict {
        let total = verdict.findings.len();
        let (findings, fields_truncated) = bound_reviewer_findings(&verdict.findings);
        let raw = serde_json::to_string(&findings).unwrap_or_else(|_| "[]".to_string());
        let json = truncate_text(&raw, MAX_PLAN_FINDINGS_BYTES, "[truncated]");
        let json_truncated = json.len() < raw.len();
        let verdict_label = truncate_text(&verdict.verdict, MAX_RENDER_ROLE_BYTES, "[truncated]");
        tail.push_str(&format!("verdict={verdict_label} findings={total}\n"));
        if findings.len() < total || fields_truncated {
            tail.push_str(&format!(
                "findings_note=rendered {} of {total} findings{}\n",
                findings.len(),
                if fields_truncated {
                    " (fields truncated)"
                } else {
                    ""
                }
            ));
        }
        if json_truncated {
            tail.push_str("findings_note=findings JSON truncated\n");
        }
        tail.push_str(&json);
        tail.push('\n');
    }
    if let Some(reason) = &outcome.stopped {
        tail.push_str(&format!(
            "stopped={}\n",
            truncate_text(reason, MAX_RENDER_STOPPED_BYTES, "[truncated]")
        ));
    }
    tail
}

fn bound_reviewer_findings(findings: &[ReviewerFinding]) -> (Vec<ReviewerFinding>, bool) {
    let mut truncated = findings.len() > MAX_RENDERED_FINDINGS;
    let mut bounded = Vec::with_capacity(findings.len().min(MAX_RENDERED_FINDINGS));
    for finding in findings.iter().take(MAX_RENDERED_FINDINGS) {
        let file = truncate_text(&finding.file, MAX_RENDER_FINDING_FILE_BYTES, "[truncated]");
        let severity = truncate_text(
            &finding.severity,
            MAX_RENDER_FINDING_SEVERITY_BYTES,
            "[truncated]",
        );
        let invariant = truncate_text(
            &finding.invariant,
            MAX_RENDER_FINDING_INVARIANT_BYTES,
            "[truncated]",
        );
        let repro = truncate_text(
            &finding.repro,
            MAX_RENDER_FINDING_REPRO_BYTES,
            "[truncated]",
        );
        if file.len() < finding.file.len()
            || severity.len() < finding.severity.len()
            || invariant.len() < finding.invariant.len()
            || repro.len() < finding.repro.len()
        {
            truncated = true;
        }
        bounded.push(ReviewerFinding {
            file,
            line: finding.line,
            severity,
            invariant,
            repro,
            priority: finding.priority.clone(),
            confidence: finding.confidence,
            suggestion: finding.suggestion.clone(),
        });
    }
    (bounded, truncated)
}

/// Self-contained instruction block telling an external orchestrator how to
/// emit a plan instead of calling a `dispatch` tool it does not have.
///
/// The planner is a reader: it may inspect the workspace with its harness's
/// read-only filesystem tools, and it must never write, edit, or run shell.
/// Those axes stay denied by the allowlist handed to the harness, not by a
/// prompt claim that no tools exist.
pub const PLAN_PROTOCOL_PROMPT: &str = "\
[MORPHEUS PLAN PROTOCOL]
Inspect the workspace with read-only file tools (read, grep, glob, ls) in your harness's names; do not write, edit, or run shell. To delegate work, emit exactly ONE fenced block:

```morpheus-plan
{\"goal\":\"what the plan achieves\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"self-contained implementation task\",\"depends_on\":[]},{\"id\":\"s2\",\"role\":\"reviewer\",\"task\":\"audit the implementation and tests\",\"depends_on\":[\"s1\"]}],\"max_rounds\":1}
```

Rules:
- If the request needs no delegation, or you need clarification, answer normally with NO plan block.
- One strict JSON object: goal, steps, max_rounds, max_parallel. No other keys or prose.
- 1 to 8 steps. Steps run in dependency waves. Repair-capable reviewers run before other same-wave steps; the rest run in plan order.
- role is \"implementer\" or \"reviewer\". At least one implementer; a reviewer must transitively depend on one.
- Each step needs a unique id, a self-contained task, and depends_on (forward or backward; cycles rejected).
- Plan steps have no hard deadline by default; a model may work for hours. Do not split a coherent task merely to fit a timer; split when subtasks are independently reviewable or can run in parallel.
- Optional \"read_only\":true on a reviewer that only reads. It never repairs; its NEEDS_FIX stops the plan. \"repair\" defaults true and is forced false by read_only.
- A repair-capable reviewer with several transitive implementers must set \"repairs\":\"<step-id>\" to name the one it re-runs.
- max_rounds (default 1, max 3) bounds repair cycles after NEEDS_FIX. max_parallel (default 4, max 8) caps concurrent read-only reviewers.
- Prose outside the block is ignored. Morpheus executes the plan deterministically.
";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RuntimeError;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Duration;

    fn step(id: &str, role: &str, task: &str, depends_on: &[&str]) -> PlanStep {
        PlanStep {
            id: id.to_string(),
            role: role.to_string(),
            task: task.to_string(),
            timeout_ms: None,
            depends_on: depends_on.iter().map(|id| id.to_string()).collect(),
            read_only: false,
            repair: true,
            repairs: None,
        }
    }

    fn reader(id: &str, task: &str, depends_on: &[&str]) -> PlanStep {
        PlanStep {
            read_only: true,
            repair: false,
            ..step(id, "reviewer", task, depends_on)
        }
    }

    fn plan(steps: Vec<PlanStep>, max_rounds: u8) -> TeamPlan {
        TeamPlan {
            goal: "ship the slice".to_string(),
            steps,
            max_rounds,
            max_parallel: DEFAULT_PLAN_MAX_PARALLEL,
            isolated_worktrees: false,
        }
    }

    fn simple_plan() -> TeamPlan {
        plan(
            vec![
                step("s1", "implementer", "implement it", &[]),
                step("s2", "reviewer", "review it", &["s1"]),
            ],
            1,
        )
    }

    fn ok(output: &str) -> crate::Result<InProcessDispatchResult> {
        Ok(InProcessDispatchResult {
            status: "ok".to_string(),
            output: output.to_string(),
            is_error: false,
        })
    }

    fn failed(output: &str) -> crate::Result<InProcessDispatchResult> {
        Ok(InProcessDispatchResult {
            status: "failed".to_string(),
            output: output.to_string(),
            is_error: true,
        })
    }

    fn verdict_pass() -> String {
        r#"{"verdict":"PASS","findings":[]}"#.to_string()
    }

    fn verdict_needs_fix() -> String {
        r#"{"verdict":"NEEDS_FIX","findings":[{"file":"src/lib.rs","line":3,"severity":"high","invariant":"bounded","repro":"cargo test"}]}"#.to_string()
    }

    fn parse_verdict_json(raw: &str) -> Option<ReviewerVerdict> {
        barricade::extract_reviewer_verdict(raw).expect("valid verdict artifact")
    }

    /// Script entries must be cloneable so a parallel wave can clone the
    /// runner. `RuntimeError` itself is not Clone, so an error keeps its
    /// message and is rebuilt at dispatch time.
    #[derive(Clone)]
    enum Scripted {
        Result(InProcessDispatchResult),
        Error(String),
    }

    impl From<crate::Result<InProcessDispatchResult>> for Scripted {
        fn from(result: crate::Result<InProcessDispatchResult>) -> Self {
            match result {
                Ok(result) => Self::Result(result),
                Err(error) => Self::Error(error.to_string()),
            }
        }
    }

    #[derive(Clone)]
    struct FakeRunner {
        calls: Vec<(String, String)>,
        script: VecDeque<Scripted>,
    }

    impl FakeRunner {
        fn new(script: Vec<crate::Result<InProcessDispatchResult>>) -> Self {
            Self {
                calls: Vec::new(),
                script: script.into_iter().map(Scripted::from).collect(),
            }
        }
    }

    impl PlanRunner for FakeRunner {
        fn dispatch(
            &mut self,
            role: &str,
            task: &str,
            _timeout_ms: u64,
        ) -> crate::Result<InProcessDispatchResult> {
            self.calls.push((role.to_string(), task.to_string()));
            match self.script.pop_front() {
                Some(Scripted::Result(result)) => Ok(result),
                Some(Scripted::Error(error)) => Err(RuntimeError::Tool(error)),
                None => Ok(InProcessDispatchResult {
                    status: "ok".to_string(),
                    output: String::new(),
                    is_error: false,
                }),
            }
        }
    }

    /// Cancels itself after the first dispatch, modelling a TUI/kill flag set
    /// while step 1 is running.
    #[derive(Clone)]
    struct CancellingRunner {
        calls: usize,
        cancelled: bool,
    }

    impl PlanRunner for CancellingRunner {
        fn dispatch(
            &mut self,
            _role: &str,
            _task: &str,
            _timeout_ms: u64,
        ) -> crate::Result<InProcessDispatchResult> {
            self.calls += 1;
            self.cancelled = true;
            Ok(InProcessDispatchResult {
                status: "ok".to_string(),
                output: "step one finished".to_string(),
                is_error: false,
            })
        }

        fn is_cancelled(&self) -> bool {
            self.cancelled
        }
    }

    /// Blocks every dispatch until the test grants a permit, so a test can
    /// prove that two readers entered dispatch before either returned.
    #[derive(Clone)]
    struct ProbeRunner {
        started: mpsc::Sender<String>,
        permits: Arc<Mutex<mpsc::Receiver<()>>>,
        dispatches: Arc<AtomicUsize>,
        needs_fix_for: Option<String>,
    }

    impl ProbeRunner {
        fn new(needs_fix_for: Option<&str>) -> (Self, mpsc::Receiver<String>, mpsc::Sender<()>) {
            let (started_tx, started_rx) = mpsc::channel();
            let (permit_tx, permit_rx) = mpsc::channel();
            (
                Self {
                    started: started_tx,
                    permits: Arc::new(Mutex::new(permit_rx)),
                    dispatches: Arc::new(AtomicUsize::new(0)),
                    needs_fix_for: needs_fix_for.map(str::to_string),
                },
                started_rx,
                permit_tx,
            )
        }
    }

    impl PlanRunner for ProbeRunner {
        fn dispatch(
            &mut self,
            role: &str,
            task: &str,
            _timeout_ms: u64,
        ) -> crate::Result<InProcessDispatchResult> {
            self.dispatches.fetch_add(1, Ordering::SeqCst);
            self.started.send(format!("{role}:{task}")).ok();
            if self
                .permits
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .is_err()
            {
                return Err(RuntimeError::Tool("probe release timed out".to_string()));
            }
            let needs_fix = self
                .needs_fix_for
                .as_deref()
                .is_some_and(|marker| task.contains(marker));
            let output = if role == "reviewer" {
                if needs_fix {
                    verdict_needs_fix()
                } else {
                    verdict_pass()
                }
            } else {
                "impl output".to_string()
            };
            Ok(InProcessDispatchResult {
                status: "ok".to_string(),
                output,
                is_error: false,
            })
        }

        fn supports_read_only(&self) -> bool {
            true
        }

        fn set_read_only(&mut self, _read_only: bool) {}
    }

    /// Serial-only runner: dispatch is allowed only on the thread that built
    /// it. The parallel executor runs each step on its own scoped thread, so
    /// any accidental concurrency fails deterministically instead of relying
    /// on a scheduler race.
    #[derive(Clone)]
    struct OverlapRunner {
        owner: std::thread::ThreadId,
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl OverlapRunner {
        fn new() -> Self {
            Self {
                owner: std::thread::current().id(),
                active: Arc::new(AtomicUsize::new(0)),
                max_active: Arc::new(AtomicUsize::new(0)),
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl PlanRunner for OverlapRunner {
        fn dispatch(
            &mut self,
            role: &str,
            task: &str,
            _timeout_ms: u64,
        ) -> crate::Result<InProcessDispatchResult> {
            if std::thread::current().id() != self.owner {
                return Err(RuntimeError::Tool(
                    "concurrent dispatch on a serial-only runner".to_string(),
                ));
            }
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            self.calls.lock().unwrap().push(format!("{role}:{task}"));
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(InProcessDispatchResult {
                status: "ok".to_string(),
                output: if role == "reviewer" {
                    verdict_pass()
                } else {
                    "impl output".to_string()
                },
                is_error: false,
            })
        }
    }

    /// Records the read-only flag in force for every dispatch. The executor
    /// must set it on a clone for a sequential reader, never on the shared
    /// runner.
    #[derive(Clone)]
    struct RecordingRunner {
        read_only: bool,
        flags: Arc<Mutex<Vec<bool>>>,
        calls: Arc<Mutex<usize>>,
    }

    impl RecordingRunner {
        fn new() -> Self {
            Self {
                read_only: false,
                flags: Arc::new(Mutex::new(Vec::new())),
                calls: Arc::new(Mutex::new(0)),
            }
        }
    }

    impl PlanRunner for RecordingRunner {
        fn dispatch(
            &mut self,
            role: &str,
            _task: &str,
            _timeout_ms: u64,
        ) -> crate::Result<InProcessDispatchResult> {
            self.flags.lock().unwrap().push(self.read_only);
            *self.calls.lock().unwrap() += 1;
            Ok(InProcessDispatchResult {
                status: "ok".to_string(),
                output: if role == "reviewer" {
                    verdict_pass()
                } else {
                    "impl output".to_string()
                },
                is_error: false,
            })
        }

        fn supports_read_only(&self) -> bool {
            true
        }

        fn set_read_only(&mut self, read_only: bool) {
            self.read_only = read_only;
        }
    }

    /// A runner with no clone-wide read-only guarantee but a per-step one.
    /// Used to prove the executor keeps the reader wave sequential while still
    /// marking each sequential reader read-only.
    #[derive(Clone)]
    struct StepOnlyRunner {
        read_only: bool,
        flags: Arc<Mutex<Vec<bool>>>,
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
    }

    impl StepOnlyRunner {
        fn new() -> Self {
            Self {
                read_only: false,
                flags: Arc::new(Mutex::new(Vec::new())),
                active: Arc::new(AtomicUsize::new(0)),
                max_active: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl PlanRunner for StepOnlyRunner {
        fn dispatch(
            &mut self,
            role: &str,
            _task: &str,
            _timeout_ms: u64,
        ) -> crate::Result<InProcessDispatchResult> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            self.flags.lock().unwrap().push(self.read_only);
            // Give an accidental parallel wave a chance to overlap.
            std::thread::sleep(Duration::from_millis(10));
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(InProcessDispatchResult {
                status: "ok".to_string(),
                output: if role == "reviewer" {
                    verdict_pass()
                } else {
                    "impl output".to_string()
                },
                is_error: false,
            })
        }

        fn supports_read_only(&self) -> bool {
            false
        }

        fn supports_step_read_only(&self) -> bool {
            true
        }

        fn set_read_only(&mut self, read_only: bool) {
            self.read_only = read_only;
        }
    }

    fn parse(text: &str) -> PlanParse {
        extract_plan(text)
    }

    #[test]
    fn an_in_flight_cancelled_child_reports_stopped_cancelled() {
        let plan = simple_plan();
        let mut runner = FakeRunner::new(vec![Ok(InProcessDispatchResult {
            status: "cancelled".to_string(),
            output: "[cancelled]".to_string(),
            is_error: true,
        })]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 1, "later steps must not dispatch");
        assert_eq!(outcome.stopped.as_deref(), Some("cancelled"));
        assert_eq!(plan_status(&outcome), "failed");
    }

    #[test]
    fn a_cancelled_plan_stops_before_the_next_dispatch() {
        let plan = simple_plan();
        let mut runner = CancellingRunner {
            calls: 0,
            cancelled: false,
        };
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls, 1, "step 2 must never dispatch");
        assert_eq!(outcome.steps.len(), 1);
        assert_eq!(outcome.stopped.as_deref(), Some("cancelled"));
        assert_eq!(plan_status(&outcome), "failed");
    }

    #[test]
    fn a_pre_cancelled_plan_spawns_nothing() {
        let plan = plan(
            vec![
                step("i1", "implementer", "build", &[]),
                reader("r1", "audit", &["i1"]),
            ],
            1,
        );
        let mut runner = CancellingRunner {
            calls: 0,
            cancelled: true,
        };
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls, 0);
        assert!(outcome.steps.is_empty());
        assert_eq!(outcome.stopped.as_deref(), Some("cancelled"));
    }

    #[test]
    fn legacy_plan_json_gets_safe_defaults() {
        let text = "```morpheus-plan\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"t\"},{\"id\":\"s2\",\"role\":\"reviewer\",\"task\":\"r\",\"depends_on\":[\"s1\"]}]}\n```";
        let PlanParse::Found(plan) = parse(text) else {
            panic!("legacy plan did not parse");
        };
        assert_eq!(plan.max_parallel, DEFAULT_PLAN_MAX_PARALLEL);
        assert!(!plan.steps[0].read_only);
        assert!(plan.steps[0].repair);
        assert!(!plan.steps[1].read_only);
        assert!(plan.steps[1].repair);
        assert!(validate_plan(&plan, |_| true).is_ok());
    }

    #[test]
    fn read_only_forces_repair_off() {
        let step = PlanStep {
            read_only: true,
            ..step("r1", "reviewer", "audit", &["i1"])
        };
        assert!(step.repair, "default repair stays true in the plan");
        assert!(!can_repair(&step), "read_only must force repair off");
    }

    #[test]
    fn diamond_dag_runs_readers_in_parallel_and_keeps_plan_order() {
        let plan = plan(
            vec![
                step("i1", "implementer", "build IT", &[]),
                reader("r1", "audit one", &["i1"]),
                reader("r2", "audit two", &["i1"]),
            ],
            1,
        );
        let (mut runner, started, permits) = ProbeRunner::new(None);
        let dispatches = Arc::clone(&runner.dispatches);
        let outcome = std::thread::scope(|scope| {
            let handle = scope.spawn(|| execute_plan(&plan, &mut runner, 1_000));
            let first = started
                .recv_timeout(Duration::from_secs(5))
                .expect("implementer must start");
            assert!(first.starts_with("implementer:"), "{first}");
            permits.send(()).unwrap();

            // Both readers must enter dispatch before either is released.
            let a = started
                .recv_timeout(Duration::from_secs(5))
                .expect("first reader must start");
            let b = started
                .recv_timeout(Duration::from_secs(5))
                .expect("second reader must start");
            assert!(
                (a.contains("audit one") && b.contains("audit two"))
                    || (a.contains("audit two") && b.contains("audit one")),
                "both readers must start: {a:?} {b:?}"
            );
            permits.send(()).unwrap();
            permits.send(()).unwrap();
            handle.join().unwrap()
        });

        assert_eq!(dispatches.load(Ordering::SeqCst), 3);
        assert_eq!(
            outcome
                .steps
                .iter()
                .map(|step| step.id.as_str())
                .collect::<Vec<_>>(),
            ["i1", "r1", "r2"],
            "results must be restored to plan-index order"
        );
        assert!(outcome.stopped.is_none(), "{outcome:?}");
        assert_eq!(
            outcome
                .verdict
                .as_ref()
                .map(|verdict| verdict.verdict.as_str()),
            Some("PASS")
        );
    }

    #[test]
    fn a_wave_with_an_implementer_runs_sequentially() {
        let plan = plan(
            vec![
                step("i1", "implementer", "build one", &[]),
                step("i2", "implementer", "build two", &[]),
            ],
            1,
        );
        let mut runner = OverlapRunner::new();
        let active = Arc::clone(&runner.active);
        let max_active = Arc::clone(&runner.max_active);
        let calls = Arc::clone(&runner.calls);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(max_active.load(Ordering::SeqCst), 1);
        assert!(active.load(Ordering::SeqCst) == 0);
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .iter()
                .map(|call| call.split(':').next().unwrap())
                .collect::<Vec<_>>(),
            ["implementer", "implementer"]
        );
        assert_eq!(outcome.steps.len(), 2);
        assert!(outcome.stopped.is_none(), "{outcome:?}");
    }

    #[test]
    fn max_parallel_one_runs_the_reader_wave_sequentially() {
        let mut plan = plan(
            vec![
                step("i1", "implementer", "build", &[]),
                reader("r1", "audit one", &["i1"]),
                reader("r2", "audit two", &["i1"]),
            ],
            1,
        );
        plan.max_parallel = 1;
        let mut runner = OverlapRunner::new();
        let max_active = Arc::clone(&runner.max_active);
        let calls = Arc::clone(&runner.calls);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(max_active.load(Ordering::SeqCst), 1);
        let tasks = calls.lock().unwrap().clone();
        assert_eq!(tasks.len(), 3);
        assert!(tasks[0].contains("build"));
        assert!(tasks[1].contains("audit one"));
        assert!(tasks[2].contains("audit two"));
        assert_eq!(
            outcome
                .steps
                .iter()
                .map(|step| step.id.as_str())
                .collect::<Vec<_>>(),
            ["i1", "r1", "r2"]
        );
    }

    #[test]
    fn read_only_reviewer_needs_fix_never_repairs() {
        let plan = plan(
            vec![
                step("i1", "implementer", "build", &[]),
                reader("r1", "audit", &["i1"]),
            ],
            1,
        );
        let mut runner = FakeRunner::new(vec![ok("impl v1"), ok(&verdict_needs_fix())]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(
            runner.calls.len(),
            2,
            "a read-only reviewer must not repair"
        );
        assert_eq!(
            runner
                .calls
                .iter()
                .filter(|(role, _)| role == "implementer")
                .count(),
            1,
            "the implementer must not be re-run"
        );
        assert_eq!(outcome.stopped.as_deref(), Some(READ_ONLY_REPAIR_STOP));
        assert_eq!(
            outcome
                .verdict
                .as_ref()
                .map(|verdict| verdict.verdict.as_str()),
            Some("NEEDS_FIX")
        );
        assert_eq!(plan_status(&outcome), "blocked");
    }

    #[test]
    fn parallel_read_only_needs_fix_records_both_verdicts_without_repair() {
        let plan = plan(
            vec![
                step("i1", "implementer", "build", &[]),
                reader("r1", "audit one", &["i1"]),
                reader("r2", "audit two", &["i1"]),
            ],
            1,
        );
        let (mut runner, started, permits) = ProbeRunner::new(Some("audit one"));
        let dispatches = Arc::clone(&runner.dispatches);
        let outcome = std::thread::scope(|scope| {
            let handle = scope.spawn(|| execute_plan(&plan, &mut runner, 1_000));
            started
                .recv_timeout(Duration::from_secs(5))
                .expect("implementer must start");
            permits.send(()).unwrap();
            started
                .recv_timeout(Duration::from_secs(5))
                .expect("first reader must start");
            started
                .recv_timeout(Duration::from_secs(5))
                .expect("second reader must start");
            permits.send(()).unwrap();
            permits.send(()).unwrap();
            handle.join().unwrap()
        });
        assert_eq!(
            dispatches.load(Ordering::SeqCst),
            3,
            "a NEEDS_FIX reader must not trigger a repair dispatch"
        );
        assert_eq!(outcome.steps.len(), 3, "both readers must be recorded");
        assert_eq!(outcome.steps[1].id, "r1");
        assert_eq!(outcome.steps[2].id, "r2");
        assert_eq!(outcome.stopped.as_deref(), Some(READ_ONLY_REPAIR_STOP));
        assert_eq!(
            outcome
                .verdict
                .as_ref()
                .map(|verdict| verdict.verdict.as_str()),
            Some("NEEDS_FIX")
        );
    }

    #[test]
    fn max_parallel_is_clamped_to_one_through_eight() {
        let mut plan = simple_plan();
        for (configured, effective) in [(0, 1), (1, 1), (4, 4), (8, 8), (9, 8), (100, 8)] {
            plan.max_parallel = configured;
            assert_eq!(parallel_limit(&plan), effective, "{configured}");
        }
    }

    #[test]
    fn a_runner_without_read_only_support_serializes_readers() {
        let plan = plan(
            vec![
                step("i1", "implementer", "build", &[]),
                reader("r1", "audit one", &["i1"]),
                reader("r2", "audit two", &["i1"]),
            ],
            1,
        );
        let mut runner = OverlapRunner::new();
        let max_active = Arc::clone(&runner.max_active);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            1,
            "a write-capable runner must serialize readers"
        );
        assert_eq!(outcome.steps.len(), 3);
        assert!(outcome.stopped.is_none(), "{outcome:?}");
    }

    #[test]
    fn a_step_read_only_runner_serializes_but_enforces_its_sequential_reader() {
        let plan = plan(
            vec![
                step("i1", "implementer", "build", &[]),
                reader("r1", "audit one", &["i1"]),
                reader("r2", "audit two", &["i1"]),
            ],
            4,
        );
        let mut runner = StepOnlyRunner::new();
        let flags = Arc::clone(&runner.flags);
        let max_active = Arc::clone(&runner.max_active);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(outcome.steps.len(), 3);
        assert!(outcome.stopped.is_none(), "{outcome:?}");
        assert_eq!(
            *flags.lock().unwrap(),
            vec![false, true, true],
            "the implementer runs normally; each sequential reader is read-only"
        );
        assert_eq!(
            max_active.load(Ordering::SeqCst),
            1,
            "a per-step capability must not turn a reader wave parallel"
        );
    }

    #[test]
    fn sequential_read_only_reviewer_dispatches_on_a_read_only_clone() {
        let plan = plan(
            vec![
                step("i1", "implementer", "build", &[]),
                reader("r1", "audit", &["i1"]),
            ],
            1,
        );
        let mut runner = RecordingRunner::new();
        let flags = Arc::clone(&runner.flags);
        let calls = Arc::clone(&runner.calls);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(*calls.lock().unwrap(), 2);
        assert_eq!(
            *flags.lock().unwrap(),
            vec![false, true],
            "the one-reader wave must dispatch its reader read-only"
        );
        assert!(outcome.stopped.is_none(), "{outcome:?}");
    }

    #[test]
    fn read_only_clone_does_not_leak_to_a_later_implementer() {
        let plan = plan(
            vec![
                step("i1", "implementer", "build A", &[]),
                reader("r1", "audit", &["i1"]),
                step("i2", "implementer", "build B", &["r1"]),
            ],
            1,
        );
        let mut runner = RecordingRunner::new();
        let flags = Arc::clone(&runner.flags);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(
            *flags.lock().unwrap(),
            vec![false, true, false],
            "the shared runner must stay write-capable"
        );
        assert!(outcome.stopped.is_none(), "{outcome:?}");
    }

    #[test]
    fn mixed_wave_read_only_reviewer_does_not_leak_to_a_same_wave_writer() {
        let plan = plan(
            vec![
                step("i1", "implementer", "build A", &[]),
                reader("r0", "audit A", &["i1"]),
                step("i2", "implementer", "build B", &["i1"]),
            ],
            1,
        );
        let mut runner = RecordingRunner::new();
        let flags = Arc::clone(&runner.flags);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(
            *flags.lock().unwrap(),
            vec![false, true, false],
            "mixed wave must dispatch r0 on a read-only clone, then i2 write-capable"
        );
        assert!(outcome.stopped.is_none(), "{outcome:?}");
    }

    #[test]
    fn max_parallel_one_reader_wave_dispatches_each_reader_on_a_clone() {
        let mut plan = plan(
            vec![
                step("i1", "implementer", "build", &[]),
                reader("r1", "audit one", &["i1"]),
                reader("r2", "audit two", &["i1"]),
            ],
            1,
        );
        plan.max_parallel = 1;
        let mut runner = RecordingRunner::new();
        let flags = Arc::clone(&runner.flags);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(
            *flags.lock().unwrap(),
            vec![false, true, true],
            "max_parallel=1 must take the sequential clone path for each reader"
        );
        assert!(outcome.stopped.is_none(), "{outcome:?}");
    }

    #[test]
    fn read_only_reviewer_ignores_an_invalid_repairs_hint() {
        let mut plan = plan(
            vec![
                step("i1", "implementer", "build A", &[]),
                step("i2", "implementer", "build B", &[]),
                reader("r1", "audit both", &["i1", "i2"]),
            ],
            1,
        );
        plan.steps[2].repairs = Some("missing".into());
        validate_plan(&plan, |_| true).unwrap();
    }

    #[test]
    fn reviewer_task_is_hard_capped_with_many_evidence_sections() {
        let plan = plan(
            vec![
                step("i1", "implementer", "build 1", &[]),
                step("i2", "implementer", "build 2", &[]),
                step("i3", "implementer", "build 3", &[]),
                step("i4", "implementer", "build 4", &[]),
                reader("r1", "audit", &["i1", "i2", "i3", "i4"]),
            ],
            1,
        );
        let huge = "z".repeat(MAX_PLAN_TASK_BYTES);
        let mut script = Vec::new();
        for _ in 0..4 {
            script.push(ok(&huge));
        }
        script.push(ok(&verdict_pass()));
        let mut runner = FakeRunner::new(script);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 5);
        assert!(
            runner.calls[4].1.len() <= MAX_PLAN_TASK_BYTES,
            "reviewer task is {} bytes",
            runner.calls[4].1.len()
        );
        assert!(outcome.stopped.is_none(), "{outcome:?}");
    }

    #[test]
    fn legacy_no_dependency_reviewer_uses_nearest_prior_implementer() {
        let plan = plan(
            vec![
                step("i1", "implementer", "build A", &[]),
                step("r1", "reviewer", "audit", &[]),
            ],
            1,
        );
        validate_plan(&plan, |_| true).unwrap();
        let mut runner = FakeRunner::new(vec![ok("IMPL-A"), ok(&verdict_pass())]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 2);
        assert!(
            runner.calls[1].1.contains("IMPL-A"),
            "legacy reviewer must see the preceding implementer: {:?}",
            runner.calls[1]
        );
        assert!(outcome.stopped.is_none(), "{outcome:?}");
    }

    #[test]
    fn two_implementer_dag_gives_each_reviewer_its_closure_evidence() {
        let plan = plan(
            vec![
                step("i1", "implementer", "build A", &[]),
                step("i2", "implementer", "build B", &[]),
                reader("r1", "audit A", &["i1"]),
                reader("r2", "audit B", &["i2"]),
            ],
            1,
        );
        validate_plan(&plan, |_| true).unwrap();
        let mut runner = FakeRunner::new(vec![
            ok("IMPL-A"),
            ok("IMPL-B"),
            ok(&verdict_pass()),
            ok(&verdict_pass()),
        ]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        let r1_task = &runner.calls[2].1;
        let r2_task = &runner.calls[3].1;
        assert!(r1_task.contains("IMPL-A"), "{r1_task}");
        assert!(!r1_task.contains("IMPL-B"), "{r1_task}");
        assert!(r2_task.contains("IMPL-B"), "{r2_task}");
        assert!(!r2_task.contains("IMPL-A"), "{r2_task}");
        assert!(outcome.stopped.is_none(), "{outcome:?}");
    }

    #[test]
    fn parallel_readers_keep_evidence_from_their_own_closure() {
        let plan = plan(
            vec![
                step("i1", "implementer", "build A", &[]),
                step("i2", "implementer", "build B", &[]),
                reader("r1", "audit A", &["i1"]),
                reader("r2", "audit B", &["i2"]),
            ],
            1,
        );
        let (mut runner, started, permits) = ProbeRunner::new(None);
        std::thread::scope(|scope| {
            let handle = scope.spawn(|| execute_plan(&plan, &mut runner, 1_000));
            for _ in 0..2 {
                let message = started
                    .recv_timeout(Duration::from_secs(5))
                    .expect("implementer must start");
                assert!(message.starts_with("implementer:"), "{message}");
                permits.send(()).unwrap();
            }
            let a = started
                .recv_timeout(Duration::from_secs(5))
                .expect("first reader must start");
            let b = started
                .recv_timeout(Duration::from_secs(5))
                .expect("second reader must start");
            let (r1, r2) = if a.contains("audit A") {
                (a, b)
            } else {
                (b, a)
            };
            assert!(r1.contains("[step i1]"), "{r1}");
            assert!(!r1.contains("[step i2]"), "{r1}");
            assert!(r2.contains("[step i2]"), "{r2}");
            assert!(!r2.contains("[step i1]"), "{r2}");
            permits.send(()).unwrap();
            permits.send(()).unwrap();
            handle.join().unwrap();
        });
    }

    #[test]
    fn repair_capable_reviewer_must_name_its_target_when_multiple_implementers() {
        let mut plan = plan(
            vec![
                step("i1", "implementer", "build A", &[]),
                step("i2", "implementer", "build B", &[]),
                step("r1", "reviewer", "audit both", &["i1", "i2"]),
            ],
            1,
        );
        let error = validate_plan(&plan, |_| true).unwrap_err();
        assert!(error.contains("exactly one"), "{error}");

        plan.steps[2].repairs = Some("i2".into());
        validate_plan(&plan, |_| true).unwrap();

        plan.steps[2].repairs = Some("i3".into());
        let error = validate_plan(&plan, |_| true).unwrap_err();
        assert!(error.contains("not a transitive implementer"), "{error}");
    }

    #[test]
    fn repair_reruns_only_the_named_implementer() {
        let mut plan = plan(
            vec![
                step("i1", "implementer", "build A", &[]),
                step("i2", "implementer", "build B", &[]),
                step("r1", "reviewer", "audit both", &["i1", "i2"]),
            ],
            1,
        );
        plan.steps[2].repairs = Some("i2".into());
        let mut runner = FakeRunner::new(vec![
            ok("IMPL-A"),
            ok("IMPL-B"),
            ok(&verdict_needs_fix()),
            ok("IMPL-B-REPAIRED"),
            ok(&verdict_pass()),
        ]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 5);
        assert_eq!(runner.calls[3].0, "implementer");
        assert!(
            runner.calls[3].1.contains("build B"),
            "{:?}",
            runner.calls[3]
        );
        assert!(
            !runner.calls[3].1.contains("build A"),
            "{:?}",
            runner.calls[3]
        );
        assert_eq!(outcome.rounds, 1);
        assert!(outcome.stopped.is_none(), "{outcome:?}");
    }

    #[test]
    fn read_only_reviewer_repairs_verdict_format_without_writing() {
        // A read-only reviewer may not repair code, but re-asking the same
        // reader to restate its verdict writes nothing. That format repair is
        // consistent with a repair-capable reviewer.
        let plan = plan(
            vec![
                step("i1", "implementer", "build", &[]),
                reader("r1", "audit", &["i1"]),
            ],
            1,
        );
        let mut runner =
            FakeRunner::new(vec![ok("IMPL"), ok("prose verdict"), ok(&verdict_pass())]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 3, "one format repair for the reader");
        assert_eq!(outcome.repairs, 1);
        assert!(outcome.stopped.is_none(), "{outcome:?}");
        assert_eq!(
            outcome
                .verdict
                .as_ref()
                .map(|verdict| verdict.verdict.as_str()),
            Some("PASS")
        );
        assert_eq!(
            runner
                .calls
                .iter()
                .filter(|(role, _)| role == "implementer")
                .count(),
            1,
            "a read-only verdict repair must never re-run the implementer"
        );

        // The same reader still gives up after the bounded budget.
        let mut runner = FakeRunner::new(vec![ok("IMPL"), ok("prose"), ok("prose"), ok("prose")]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 4);
        assert_eq!(outcome.repairs, MAX_VERDICT_REPAIRS);
        assert_eq!(
            outcome.stopped.as_deref(),
            Some("reviewer verdict unparseable")
        );
        assert!(outcome.verdict.is_none(), "{outcome:?}");
    }

    #[test]
    fn wave_runs_repair_capable_reviewer_before_a_same_wave_writer() {
        let plan = plan(
            vec![
                step("i1", "implementer", "build A", &[]),
                step("i2", "implementer", "build B", &["i1"]),
                step("r1", "reviewer", "audit A", &["i1"]),
            ],
            1,
        );
        let mut runner = FakeRunner::new(vec![
            ok("IMPL-A"),
            ok(&verdict_needs_fix()),
            ok("IMPL-A-REPAIRED"),
            ok(&verdict_pass()),
            ok("IMPL-B"),
        ]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 5, "calls: {:?}", runner.calls);
        // The writer precedes the reviewer in plan order; the sort must still
        // run the repair-capable reviewer first.
        assert_eq!(runner.calls[1].0, "reviewer");
        assert_eq!(runner.calls[2].0, "implementer");
        assert!(
            runner.calls[2].1.contains("build A"),
            "{:?}",
            runner.calls[2]
        );
        assert_eq!(runner.calls[4].0, "implementer");
        assert!(
            runner.calls[4].1.contains("build B"),
            "{:?}",
            runner.calls[4]
        );
        assert!(outcome.stopped.is_none(), "{outcome:?}");
    }

    #[test]
    fn extract_finds_a_plan_inside_prose() {
        let text = "Plan follows.\n\n```morpheus-plan\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"t\"}]}\n```\nThanks.";
        match parse(text) {
            PlanParse::Found(plan) => {
                assert_eq!(plan.goal, "g");
                assert_eq!(plan.steps.len(), 1);
                assert_eq!(plan.max_rounds, 1);
            }
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn extract_accepts_tilde_fences_and_any_case() {
        let text = "~~~MORPHEUS-PLAN\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"t\"}],\"max_rounds\":2}\n~~~";
        match parse(text) {
            PlanParse::Found(plan) => assert_eq!(plan.max_rounds, 2),
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn extract_accepts_crlf_line_endings() {
        let text = "prose\r\n```morpheus-plan\r\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"t\"}]}\r\n```\r\nThanks.";
        match parse(text) {
            PlanParse::Found(plan) => assert_eq!(plan.goal, "g"),
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn extract_accepts_an_unclosed_fence_to_eof() {
        let text =
            "```morpheus-plan\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"t\"}]}";
        match parse(text) {
            PlanParse::Found(plan) => assert_eq!(plan.steps.len(), 1),
            other => panic!("expected Found, got {other:?}"),
        }
    }

    #[test]
    fn extract_returns_absent_without_a_block() {
        assert_eq!(parse("no plan here"), PlanParse::Absent);
    }

    #[test]
    fn a_single_complete_unmarked_plan_is_normalized_but_examples_repair() {
        let plan = r#"{"goal":"g","steps":[{"id":"s1","role":"implementer","task":"t"}]}"#;
        // A whole-reply json fence or bare JSON is transport-equivalent to
        // `morpheus-plan`; normalization must not spend a model repair turn.
        for candidate in [
            plan.to_owned(),
            format!("```json\n{plan}\n```"),
            format!("```\n{plan}\n```"),
            format!("~~~JSON\n{plan}\n~~~"),
        ] {
            match parse(&candidate) {
                PlanParse::Found(plan) => assert_eq!(plan.steps.len(), 1),
                other => panic!("expected Found for {candidate:?}, got {other:?}"),
            }
        }

        // Prose around the same plan is not executed automatically: it enters
        // the repair path so a quoted example can never run.
        for candidate in [
            format!("Here is the plan:\n```json\n{plan}\n```"),
            format!("Plan: {plan}"),
            format!("```json\n{plan}\n```\nThanks!"),
        ] {
            match parse(&candidate) {
                PlanParse::Malformed(message) => {
                    assert!(message.contains("morpheus-plan"), "{message}")
                }
                other => panic!("expected Malformed for {candidate:?}, got {other:?}"),
            }
        }

        // Two plan-shaped blocks are ambiguous.
        match parse(&format!("```json\n{plan}\n```\n```json\n{plan}\n```")) {
            PlanParse::Malformed(message) => assert!(message.contains("multiple"), "{message}"),
            other => panic!("expected multiple-plan Malformed, got {other:?}"),
        }

        assert_eq!(parse(r#"{"steps":[]}"#), PlanParse::Absent);
        assert_eq!(parse("no plan here"), PlanParse::Absent);
    }

    #[test]
    fn extract_rejects_multiple_blocks() {
        let block = "```morpheus-plan\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"t\"}]}\n```";
        match parse(&format!("{block}\n{block}")) {
            PlanParse::Malformed(message) => {
                assert_eq!(message, "multiple morpheus-plan blocks")
            }
            other => panic!("expected Malformed, got {other:?}"),
        }
    }

    #[test]
    fn extract_rejects_bad_json() {
        match parse("```morpheus-plan\nnot json\n```") {
            PlanParse::Malformed(message) => assert!(message.contains("not valid JSON")),
            other => panic!("expected Malformed, got {other:?}"),
        }
    }

    #[test]
    fn extract_rejects_unknown_fields() {
        let text = "```morpheus-plan\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"t\",\"extra\":true}]}\n```";
        match parse(text) {
            PlanParse::Malformed(message) => assert!(message.contains("invalid plan JSON")),
            other => panic!("expected Malformed, got {other:?}"),
        }
    }

    #[test]
    fn strip_removes_only_the_plan_block_and_keeps_prose() {
        let text = "Plan follows.\n\n```morpheus-plan\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"t\"}]}\n```\nThanks.";
        let stripped = strip_plan_blocks(text);
        assert_eq!(stripped, "Plan follows.\n\nThanks.");
        assert!(matches!(extract_plan(&stripped), PlanParse::Absent));
    }

    #[test]
    fn strip_leaves_other_fences_untouched() {
        let text = "before\n```sh\necho hi\n```\n```MORPHEUS-PLAN\n{\"goal\":\"g\",\"steps\":[]}\n```\nafter";
        let stripped = strip_plan_blocks(text);
        assert_eq!(stripped, "before\n```sh\necho hi\n```\nafter");
    }

    #[test]
    fn strip_handles_tilde_fences_and_unclosed_blocks() {
        let text = "intro\n~~~morpheus-plan\n{\"goal\":\"g\",\"steps\":[]}\n~~~\noutro";
        assert_eq!(strip_plan_blocks(text), "intro\noutro");
        // An unclosed plan fence runs to EOF, as `extract_plan` does.
        let unclosed = "intro\n```morpheus-plan\n{\"goal\":\"g\"}";
        assert_eq!(strip_plan_blocks(unclosed), "intro");
    }

    #[test]
    fn strip_of_a_plan_only_reply_is_empty() {
        let text = "```morpheus-plan\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"t\"}]}\n```";
        assert!(strip_plan_blocks(text).is_empty());
    }

    #[test]
    fn validate_rejects_duplicate_ids() {
        let plan = plan(
            vec![
                step("s1", "implementer", "a", &[]),
                step("s1", "implementer", "b", &[]),
            ],
            1,
        );
        let error = validate_plan(&plan, |_| true).unwrap_err();
        assert!(error.contains("duplicate"), "{error}");
    }

    #[test]
    fn validate_rejects_bad_role() {
        let plan = plan(vec![step("s1", "verifier", "a", &[])], 1);
        let error = validate_plan(&plan, |_| true).unwrap_err();
        assert!(error.contains("unknown role"), "{error}");
    }

    #[test]
    fn validate_rejects_missing_target() {
        let plan = simple_plan();
        let error = validate_plan(&plan, |_| false).unwrap_err();
        assert!(
            error.starts_with("[config:missing-target:implementer]"),
            "{error}"
        );
        assert!(error.contains("no implementer target"), "{error}");
    }

    #[test]
    fn graph_mutations_reject_cycles_bad_ids_roles_and_repair_targets_atomically() {
        let base = plan(
            vec![
                step("i", "implementer", "build", &[]),
                reader("r", "legacy review", &[]),
            ],
            1,
        );
        let mut invalid_repair = step("bad", "reviewer", "review", &["i"]);
        invalid_repair.repairs = Some("r".into());
        for (mutation, message) in [
            (
                GraphMutation::AddDependency {
                    step_id: "i".into(),
                    depends_on: "r".into(),
                },
                "cycle",
            ),
            (
                GraphMutation::AddDependency {
                    step_id: "r".into(),
                    depends_on: "i".into(),
                },
                "already depends",
            ),
            (
                GraphMutation::AddStep {
                    step: step("i", "implementer", "duplicate", &[]),
                },
                "duplicate",
            ),
            (
                GraphMutation::AddStep {
                    step: step("o", "orchestrator", "nested", &[]),
                },
                "unknown role",
            ),
            (
                GraphMutation::AddStep {
                    step: invalid_repair,
                },
                "repairs target",
            ),
            (
                GraphMutation::ReportBlocker {
                    step_id: "i".into(),
                    reason: " ".into(),
                },
                "nonempty",
            ),
            (
                GraphMutation::RequestVerification {
                    step_id: "unknown".into(),
                    id: "v".into(),
                    task: "check".into(),
                },
                "unknown step",
            ),
        ] {
            let mut plan = base.clone();
            let mut state = GraphState::default();
            let error =
                validate_mutation(&plan, &state, &mutation, |_| true, |_| true).unwrap_err();
            assert!(error.contains(message), "{error}");
            assert_eq!(
                apply_mutation(&mut plan, &mut state, mutation, |_| true, |_| true).unwrap_err(),
                error
            );
            assert_eq!(plan, base);
            assert_eq!(state, GraphState::default());
        }
    }

    #[test]
    fn graph_budgets_bound_both_growth_and_edits() {
        let mut full = plan(
            (0..MAX_PLAN_STEPS)
                .map(|i| step(&i.to_string(), "implementer", "build", &[]))
                .collect(),
            1,
        );
        let mut state = GraphState::default();
        let extra = GraphMutation::AddStep {
            step: step("extra", "implementer", "build", &[]),
        };
        assert!(
            apply_mutation(&mut full, &mut state, extra, |_| true, |_| true)
                .unwrap_err()
                .contains("steps")
        );
        assert!(state.mutations.is_empty());

        let blocker = GraphMutation::ReportBlocker {
            step_id: "0".into(),
            reason: "missing input".into(),
        };
        for _ in 0..MAX_PLAN_MUTATIONS {
            apply_mutation(&mut full, &mut state, blocker.clone(), |_| true, |_| true).unwrap();
            state.blockers.clear(); // operator retry does not refund an edit
        }
        assert!(
            apply_mutation(&mut full, &mut state, blocker, |_| true, |_| true)
                .unwrap_err()
                .contains("budget")
        );
        assert!(state.blockers.is_empty());
        assert_eq!(state.mutations.len(), MAX_PLAN_MUTATIONS);
    }

    #[test]
    fn decompose_preserves_prerequisites_rewires_fanout_and_reserves_old_id() {
        let mut p = plan(
            vec![
                step("base", "implementer", "prepare", &[]),
                step("parent", "implementer", "build", &["base"]),
                reader("legacy", "implicit", &[]),
                reader("explicit", "explicit", &["base", "parent"]),
            ],
            1,
        );
        let split = GraphMutation::Decompose {
            step_id: "parent".into(),
            substeps: vec![
                step("x", "implementer", "one", &["base"]),
                step("y", "implementer", "two", &["x"]),
            ],
        };
        let mut state = GraphState::default();
        // A rewrite would also mutate the dependent.
        assert!(validate_mutation(&p, &state, &split, |id| id != "explicit", |_| true).is_err());
        apply_mutation(&mut p, &mut state, split, |id| id != "base", |_| true).unwrap();
        assert_eq!(p.steps[1].depends_on, ["base"]);
        assert_eq!(p.steps[2].depends_on, ["x", "base"]);
        assert_eq!(p.steps[3].depends_on, ["x", "y"]);
        assert_eq!(p.steps[4].depends_on, ["base", "x", "y"]);
        let reuse = GraphMutation::AddStep {
            step: step("parent", "implementer", "again", &[]),
        };
        assert!(validate_mutation(&p, &state, &reuse, |_| true, |_| true).is_err());
    }

    #[test]
    fn decomposition_cannot_guess_a_reviewers_repair_target() {
        let split = GraphMutation::Decompose {
            step_id: "s1".into(),
            substeps: vec![
                step("a", "implementer", "a", &[]),
                step("b", "implementer", "b", &[]),
            ],
        };
        let mut p = simple_plan();
        for repairs in [None, Some("s1".to_string())] {
            p.steps[1].repairs = repairs;
            assert!(
                validate_mutation(&p, &GraphState::default(), &split, |_| true, |_| true)
                    .unwrap_err()
                    .contains("repair")
            );
        }
    }

    #[test]
    fn graph_changes_between_waves_use_stable_ids_and_include_a_new_final_wave() {
        #[derive(Clone)]
        struct Dynamic {
            plan: TeamPlan,
            state: GraphState,
            calls: Vec<String>,
        }
        impl PlanRunner for Dynamic {
            fn dispatch(&mut self, _: &str, task: &str, _: u64) -> Result<InProcessDispatchResult> {
                self.calls.push(task.into());
                ok(if task.starts_with("verify") {
                    r#"{"verdict":"PASS","findings":[]}"#
                } else {
                    task
                })
            }

            fn graph_snapshot(&mut self, revision: usize) -> Result<Option<GraphSnapshot>> {
                let changes = match self.calls.len() {
                    1 => vec![
                        GraphMutation::Decompose {
                            step_id: "later".into(),
                            substeps: vec![
                                step("a", "implementer", "A", &[]),
                                step("b", "implementer", "B", &[]),
                            ],
                        },
                        GraphMutation::AddDependency {
                            step_id: "a".into(),
                            depends_on: "b".into(),
                        },
                    ],
                    3 => vec![GraphMutation::RequestVerification {
                        step_id: "a".into(),
                        id: "proof".into(),
                        task: "verify".into(),
                    }],
                    _ => return Ok(None),
                };
                assert_eq!(revision, self.state.mutations.len());
                for mutation in changes {
                    apply_mutation(
                        &mut self.plan,
                        &mut self.state,
                        mutation,
                        |id| id != "first",
                        |_| true,
                    )
                    .unwrap();
                }
                Ok(Some(GraphSnapshot {
                    revision: self.state.mutations.len(),
                    plan: self.plan.clone(),
                    blockers: self.state.blockers.clone(),
                }))
            }
        }
        let p = plan(
            vec![
                step("later", "implementer", "never", &["first"]),
                step("first", "implementer", "first evidence", &[]),
            ],
            1,
        );
        let mut runner = Dynamic {
            plan: p.clone(),
            state: GraphState::default(),
            calls: vec![],
        };
        let outcome = execute_plan(&p, &mut runner, 0);
        assert_eq!(plan_status(&outcome), "pass", "{outcome:?}");
        assert_eq!(
            outcome
                .steps
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            ["first", "b", "a", "proof"]
        );
        assert_eq!(&runner.calls[..3], ["first evidence", "B", "A"]);
        assert!(runner.calls[3].contains("first evidence"));
        let verification = runner.plan.steps.last().unwrap();
        assert!(is_read_only(verification) && !verification.repair);
    }

    #[test]
    fn validate_rejects_cycles() {
        let plan = plan(
            vec![
                step("s1", "implementer", "a", &["s2"]),
                step("s2", "reviewer", "b", &["s1"]),
            ],
            1,
        );
        let error = validate_plan(&plan, |_| true).unwrap_err();
        assert!(error.contains("cycle"), "{error}");
    }

    #[test]
    fn validate_accepts_forward_references() {
        // The reviewer is listed first but depends on an implementer below it.
        let plan = plan(
            vec![
                reader("r1", "audit", &["i1"]),
                step("i1", "implementer", "build", &[]),
            ],
            1,
        );
        validate_plan(&plan, |_| true).unwrap();
    }

    #[test]
    fn execution_orders_a_forward_reference_topologically() {
        let plan = plan(
            vec![
                reader("r1", "audit IT", &["i1"]),
                step("i1", "implementer", "build IT", &[]),
            ],
            1,
        );
        let mut runner = FakeRunner::new(vec![ok("impl"), ok(&verdict_pass())]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 2);
        assert_eq!(runner.calls[0].0, "implementer");
        assert!(runner.calls[1].1.contains("impl"), "{:?}", runner.calls[1]);
        assert_eq!(
            outcome
                .steps
                .iter()
                .map(|step| step.id.as_str())
                .collect::<Vec<_>>(),
            ["i1", "r1"]
        );
        assert!(outcome.stopped.is_none(), "{outcome:?}");
    }

    #[test]
    fn validate_rejects_self_dependency() {
        let plan = plan(vec![step("s1", "implementer", "a", &["s1"])], 1);
        let error = validate_plan(&plan, |_| true).unwrap_err();
        assert!(error.contains("itself"), "{error}");
    }

    #[test]
    fn validate_rejects_unknown_dependency() {
        let plan = plan(
            vec![
                step("i1", "implementer", "a", &[]),
                reader("r1", "b", &["nope"]),
            ],
            1,
        );
        let error = validate_plan(&plan, |_| true).unwrap_err();
        assert!(error.contains("unknown step"), "{error}");
    }

    #[derive(Clone)]
    struct ResumeRunner {
        completed: StepOutcome,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl PlanRunner for ResumeRunner {
        fn dispatch(
            &mut self,
            role: &str,
            _task: &str,
            _timeout_ms: u64,
        ) -> crate::Result<InProcessDispatchResult> {
            self.calls.lock().unwrap().push(role.to_string());
            Ok(InProcessDispatchResult {
                status: "ok".into(),
                output: "{\"verdict\":\"PASS\",\"findings\":[]}".into(),
                is_error: false,
            })
        }

        fn completed_step_outcome(&self, step: &PlanStep) -> Option<StepOutcome> {
            (step.id == "s1").then(|| self.completed.clone())
        }
    }

    #[test]
    fn a_resumed_plan_skips_completed_steps_and_keeps_their_evidence() {
        let completed = StepOutcome {
            id: "s1".into(),
            role: "implementer".into(),
            status: "ok".into(),
            output: "already built".into(),
            is_error: false,
        };
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut runner = ResumeRunner {
            completed: completed.clone(),
            calls: Arc::clone(&calls),
        };
        let plan = plan(
            vec![
                step("s1", "implementer", "build", &[]),
                step("s2", "reviewer", "audit", &["s1"]),
            ],
            1,
        );
        let outcome = execute_plan(&plan, &mut runner, 0);
        assert_eq!(*calls.lock().unwrap(), vec!["reviewer"]);
        assert_eq!(outcome.steps[0], completed);
        assert_eq!(plan_status(&outcome), "pass");
        assert_eq!(outcome.steps.len(), 2);
    }

    #[test]
    fn validate_rejects_read_only_outside_a_reviewer() {
        let plan = plan(
            vec![PlanStep {
                read_only: true,
                ..step("i1", "implementer", "a", &[])
            }],
            1,
        );
        let error = validate_plan(&plan, |_| true).unwrap_err();
        assert!(error.contains("only a reviewer"), "{error}");
    }

    #[test]
    fn validate_rejects_too_many_steps() {
        let steps = (0..=MAX_PLAN_STEPS)
            .map(|index| step(&format!("s{index}"), "implementer", "a", &[]))
            .collect();
        let error = validate_plan(&plan(steps, 1), |_| true).unwrap_err();
        assert!(error.contains("between 1 and 8"), "{error}");
    }

    #[test]
    fn validate_rejects_empty_task() {
        let plan = plan(vec![step("s1", "implementer", "   ", &[])], 1);
        let error = validate_plan(&plan, |_| true).unwrap_err();
        assert!(error.contains("task must not be empty"), "{error}");
    }

    #[test]
    fn validate_rejects_oversized_task() {
        let task = "x".repeat(MAX_PLAN_TASK_BYTES + 1);
        let plan = plan(vec![step("s1", "implementer", &task, &[])], 1);
        let error = validate_plan(&plan, |_| true).unwrap_err();
        assert!(error.contains("exceeds"), "{error}");
    }

    #[test]
    fn validate_rejects_reviewer_before_implementer() {
        let plan = plan(
            vec![
                step("s1", "reviewer", "review", &[]),
                step("s2", "implementer", "implement", &[]),
            ],
            1,
        );
        let error = validate_plan(&plan, |_| true).unwrap_err();
        assert!(error.contains("must follow an implementer"), "{error}");
    }

    #[test]
    fn step_timeout_override_is_applied_and_clamped() {
        let mut first = step("s1", "implementer", "a", &[]);
        assert_eq!(
            step_timeout_ms(&first, DEFAULT_PLAN_STEP_TIMEOUT_MS),
            0,
            "plans are unbounded by default"
        );
        first.timeout_ms = Some(900_000);
        assert_eq!(step_timeout_ms(&first, 300_000), 900_000);
        first.timeout_ms = Some(0);
        assert_eq!(step_timeout_ms(&first, 300_000), 0);
        first.timeout_ms = Some(MAX_PLAN_STEP_TIMEOUT_MS + 1);
        assert_eq!(
            step_timeout_ms(&first, 300_000),
            MAX_PLAN_STEP_TIMEOUT_MS,
            "an over-cap value is clamped, never trusted"
        );
        let plan = plan(vec![first], 1);
        let error = validate_plan(&plan, |_| true).unwrap_err();
        assert!(error.contains("timeout_ms"), "{error}");
    }

    #[test]
    fn validate_rejects_max_rounds_above_cap() {
        assert!(validate_plan(&simple_plan(), |_| true).is_ok());
        let plan = plan(simple_plan().steps, 4);
        let error = validate_plan(&plan, |_| true).unwrap_err();
        assert!(error.contains("max_rounds"), "{error}");
    }

    #[test]
    fn validate_accepts_reviewers_after_an_implementer() {
        let plan = plan(
            vec![
                step("s1", "implementer", "a", &[]),
                step("s2", "reviewer", "b", &["s1"]),
                step("s3", "reviewer", "c", &["s2"]),
            ],
            1,
        );
        assert!(validate_plan(&plan, |_| true).is_ok());
    }

    #[test]
    fn validate_rejects_oversized_ids() {
        let id = "i".repeat(MAX_PLAN_ID_BYTES + 1);
        let plan = plan(vec![step(&id, "implementer", "a", &[])], 1);
        let error = validate_plan(&plan, |_| true).unwrap_err();
        assert!(error.contains("exceeds"), "{error}");
    }

    #[test]
    fn validate_rejects_too_many_dependencies() {
        let dependencies: Vec<String> = (0..=MAX_PLAN_STEPS)
            .map(|index| format!("s{index}"))
            .collect();
        let dependency_refs: Vec<&str> = dependencies.iter().map(String::as_str).collect();
        let plan = plan(vec![step("s1", "implementer", "a", &dependency_refs)], 1);
        let error = validate_plan(&plan, |_| true).unwrap_err();
        assert!(error.contains("too many dependencies"), "{error}");
    }

    #[test]
    fn execute_executes_pairs_after_a_reviewer_pass() {
        let mut plan = plan(
            vec![
                step("i1", "implementer", "first", &[]),
                step("r1", "reviewer", "review first", &["i1"]),
                step("i2", "implementer", "second", &["r1"]),
                step("r2", "reviewer", "review second", &["i2"]),
            ],
            1,
        );
        // r2 transitively reaches both implementers; name the one it repairs.
        plan.steps[3].repairs = Some("i2".into());
        let mut runner = FakeRunner::new(vec![
            ok("impl one"),
            ok(&verdict_pass()),
            ok("impl two"),
            ok(&verdict_pass()),
        ]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 4, "calls: {:?}", runner.calls);
        assert_eq!(
            runner
                .calls
                .iter()
                .map(|(role, _)| role.as_str())
                .collect::<Vec<_>>(),
            ["implementer", "reviewer", "implementer", "reviewer"]
        );
        assert_eq!(outcome.steps.len(), 4);
        assert_eq!(outcome.rounds, 0);
        assert!(outcome.stopped.is_none());
        assert_eq!(
            outcome
                .verdict
                .as_ref()
                .map(|verdict| verdict.verdict.as_str()),
            Some("PASS")
        );
        let rendered = render_results_block(&plan, &outcome);
        assert!(rendered.contains("[step i2 role=implementer"), "{rendered}");
        assert!(rendered.contains("[step r2 role=reviewer"), "{rendered}");
    }

    #[test]
    fn execute_repairs_only_the_pair_that_needs_fix() {
        let mut plan = plan(
            vec![
                step("i1", "implementer", "first task", &[]),
                step("r1", "reviewer", "review first", &["i1"]),
                step("i2", "implementer", "second task", &["r1"]),
                step("r2", "reviewer", "review second", &["i2"]),
            ],
            1,
        );
        plan.steps[3].repairs = Some("i2".into());
        let mut runner = FakeRunner::new(vec![
            ok("impl one"),
            ok(&verdict_pass()),
            ok("impl two"),
            ok(&verdict_needs_fix()),
            ok("impl two repaired"),
            ok(&verdict_pass()),
        ]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 6);
        assert_eq!(runner.calls[4].0, "implementer");
        assert!(
            runner.calls[4].1.contains("second task"),
            "repaired the wrong implementer: {}",
            runner.calls[4].1
        );
        assert!(!runner.calls[4].1.contains("first task"));
        assert!(runner.calls[4].1.contains("[REVIEW FINDINGS]"));
        assert_eq!(runner.calls[5].0, "reviewer");
        assert!(runner.calls[5].1.contains("impl two repaired"));
        assert_eq!(outcome.rounds, 1);
        assert_eq!(
            outcome
                .verdict
                .as_ref()
                .map(|verdict| verdict.verdict.as_str()),
            Some("PASS")
        );
        assert!(outcome.stopped.is_none());
    }

    #[test]
    fn validate_calls_target_exists_once_per_step() {
        use std::cell::Cell;

        let mut plan = plan(
            vec![
                step("i1", "implementer", "a", &[]),
                step("r1", "reviewer", "b", &["i1"]),
                step("i2", "implementer", "c", &["r1"]),
                step("r2", "reviewer", "d", &["i2"]),
            ],
            1,
        );
        plan.steps[3].repairs = Some("i2".into());
        let calls = Cell::new(0);
        validate_plan(&plan, |_| {
            calls.set(calls.get() + 1);
            true
        })
        .unwrap();
        assert_eq!(calls.get(), 4);
    }

    #[test]
    fn reviewer_receives_the_implementer_evidence() {
        let plan = simple_plan();
        let mut runner = FakeRunner::new(vec![ok("EVIDENCE-X"), ok(&verdict_pass())]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 2);
        assert_eq!(runner.calls[1].0, "reviewer");
        assert!(
            runner.calls[1].1.contains("[IMPLEMENTER EVIDENCE]"),
            "reviewer task lacks evidence section: {}",
            runner.calls[1].1
        );
        assert!(
            runner.calls[1].1.contains("EVIDENCE-X"),
            "reviewer task lacks the implementer output: {}",
            runner.calls[1].1
        );
        assert!(
            runner.calls[1].1.len() <= MAX_PLAN_TASK_BYTES,
            "reviewer task is {} bytes (cap {MAX_PLAN_TASK_BYTES})",
            runner.calls[1].1.len()
        );
        assert!(outcome.stopped.is_none());
    }

    #[test]
    fn re_review_uses_only_the_latest_implementer_evidence() {
        let plan = simple_plan();
        let mut runner = FakeRunner::new(vec![
            ok("EVIDENCE-1"),
            ok(&verdict_needs_fix()),
            ok("EVIDENCE-2"),
            ok(&verdict_pass()),
        ]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 4);
        let review_task = &runner.calls[3].1;
        assert!(review_task.contains("EVIDENCE-2"), "{review_task}");
        assert!(
            !review_task.contains("EVIDENCE-1"),
            "re-review must not duplicate the earlier implementer output: {review_task}"
        );
        assert_eq!(
            review_task.matches("[IMPLEMENTER EVIDENCE]").count(),
            1,
            "{review_task}"
        );
        assert!(review_task.len() <= MAX_PLAN_TASK_BYTES);
        assert!(outcome.stopped.is_none());
    }

    #[test]
    fn execute_implementer_then_reviewer_pass() {
        let plan = simple_plan();
        let mut runner = FakeRunner::new(vec![ok("impl done"), ok(&verdict_pass())]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 2);
        assert_eq!(runner.calls[0].0, "implementer");
        assert_eq!(runner.calls[1].0, "reviewer");
        assert_eq!(
            outcome
                .verdict
                .as_ref()
                .map(|verdict| verdict.verdict.as_str()),
            Some("PASS")
        );
        assert_eq!(outcome.rounds, 0);
        assert!(outcome.stopped.is_none());
    }

    #[test]
    fn execute_needs_fix_repairs_once_then_passes() {
        let plan = simple_plan();
        let mut runner = FakeRunner::new(vec![
            ok("impl v1"),
            ok(&verdict_needs_fix()),
            ok("impl v2"),
            ok(&verdict_pass()),
        ]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 4);
        assert_eq!(outcome.rounds, 1);
        assert!(runner.calls[2].1.contains("[REVIEW FINDINGS]"));
        assert!(runner.calls[2].1.contains("src/lib.rs"));
        assert!(runner.calls[3].1.contains("impl v2"));
        assert_eq!(
            outcome
                .verdict
                .as_ref()
                .map(|verdict| verdict.verdict.as_str()),
            Some("PASS")
        );
        assert!(outcome.stopped.is_none());
    }

    #[test]
    fn execute_needs_fix_with_zero_rounds_stops_after_review() {
        let plan = plan(simple_plan().steps, 0);
        let mut runner = FakeRunner::new(vec![ok("impl v1"), ok(&verdict_needs_fix())]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 2);
        assert_eq!(outcome.rounds, 0);
        assert_eq!(
            outcome
                .verdict
                .as_ref()
                .map(|verdict| verdict.verdict.as_str()),
            Some("NEEDS_FIX")
        );
        assert!(outcome.stopped.is_none());
        let rendered = render_results_block(&plan, &outcome);
        assert!(rendered.contains("status=needs_fix"), "{rendered}");
    }

    #[test]
    fn execute_runner_error_stops_without_further_calls() {
        let plan = plan(
            vec![
                step("s1", "implementer", "a", &[]),
                step("s2", "implementer", "b", &[]),
            ],
            1,
        );
        let mut runner = FakeRunner::new(vec![Err(RuntimeError::Tool("boom".to_string()))]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 1);
        assert!(outcome
            .stopped
            .as_deref()
            .is_some_and(|reason| reason.contains("boom")));
        assert!(outcome.steps.is_empty());
    }

    #[test]
    fn execute_accepts_a_json_fenced_verdict() {
        let plan = simple_plan();
        let output = format!("```json\n{}\n```", verdict_pass());
        let mut runner = FakeRunner::new(vec![ok("impl"), ok(&output)]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 2);
        assert_eq!(
            outcome
                .verdict
                .as_ref()
                .map(|verdict| verdict.verdict.as_str()),
            Some("PASS")
        );
    }

    #[test]
    fn execute_clamps_max_rounds_to_the_hard_cap() {
        let plan = plan(simple_plan().steps, 255);
        let mut script = vec![ok("impl 0"), ok(&verdict_needs_fix())];
        for round in 1..=3 {
            script.push(ok(&format!("impl {round}")));
            script.push(ok(&verdict_needs_fix()));
        }
        let mut runner = FakeRunner::new(script);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(outcome.rounds, 3);
        assert_eq!(runner.calls.len(), 8);
        assert_eq!(
            runner
                .calls
                .iter()
                .filter(|(role, _)| role == "reviewer")
                .count(),
            4
        );
        assert!(outcome.stopped.is_none());
    }

    #[test]
    fn execute_bounds_repair_and_review_tasks_before_dispatch() {
        let plan = simple_plan();
        let huge = "é".repeat(MAX_PLAN_TASK_BYTES);
        let mut runner = FakeRunner::new(vec![
            ok("impl v1"),
            ok(&verdict_needs_fix()),
            ok(&huge),
            ok(&verdict_pass()),
        ]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 4);
        for (role, task) in &runner.calls {
            assert!(
                task.len() <= MAX_PLAN_TASK_BYTES,
                "{role} task is {} bytes (cap {MAX_PLAN_TASK_BYTES})",
                task.len()
            );
        }
        assert!(
            runner.calls[3].1.contains("[truncated]"),
            "review task was not truncated"
        );
        assert_eq!(
            outcome
                .verdict
                .as_ref()
                .map(|verdict| verdict.verdict.as_str()),
            Some("PASS")
        );
    }

    #[test]
    fn reviewer_verdict_parses_bare_json() {
        let verdict = parse_reviewer_verdict(&verdict_pass())
            .unwrap()
            .expect("bare JSON verdict");
        assert_eq!(verdict.verdict, "PASS");
    }

    #[test]
    fn reviewer_verdict_ignores_stderr_framing() {
        let output = format!("{}\n[stderr]\nwarning: noisy\n", verdict_pass());
        let verdict = parse_reviewer_verdict(&output)
            .unwrap()
            .expect("verdict before stderr");
        assert_eq!(verdict.verdict, "PASS");
    }

    #[test]
    fn reviewer_verdict_parses_a_fence_before_stderr() {
        let output = format!(
            "```json\n{}\n```\n[stderr]\nsomething went to stderr\n",
            verdict_needs_fix()
        );
        let verdict = parse_reviewer_verdict(&output)
            .unwrap()
            .expect("fenced verdict before stderr");
        assert_eq!(verdict.verdict, "NEEDS_FIX");
        assert_eq!(verdict.findings.len(), 1);
    }

    #[test]
    fn reviewer_verdict_parses_a_prose_wrapped_object() {
        let output = format!("Here is my verdict:\n{}\nThanks.", verdict_pass());
        let verdict = parse_reviewer_verdict(&output)
            .unwrap()
            .expect("prose-wrapped verdict");
        assert_eq!(verdict.verdict, "PASS");
    }

    #[test]
    fn reviewer_verdict_ignores_the_dispatch_header() {
        let output = format!(
            "[dispatch reviewer · opencode / model · ok]\n{}",
            verdict_pass()
        );
        let verdict = parse_reviewer_verdict(&output)
            .unwrap()
            .expect("verdict after dispatch header");
        assert_eq!(verdict.verdict, "PASS");
    }

    #[test]
    fn reviewer_pass_without_findings_parses_as_empty() {
        let verdict = parse_reviewer_verdict(r#"{"verdict":"PASS"}"#)
            .unwrap()
            .expect("no findings field");
        assert_eq!(verdict.verdict, "PASS");
        assert!(verdict.findings.is_empty());
    }

    #[test]
    fn reviewer_verdict_rejects_prose_without_a_verdict() {
        assert!(parse_reviewer_verdict("looks fine to me, ship it")
            .unwrap()
            .is_none());
    }

    #[test]
    fn reviewer_verdict_rejects_two_distinct_fenced_verdicts() {
        let output = format!(
            "```json\n{}\n```\n```json\n{}\n```",
            verdict_pass(),
            verdict_needs_fix()
        );
        assert_eq!(
            parse_reviewer_verdict(&output).unwrap_err(),
            "ambiguous reviewer verdict"
        );
    }

    #[test]
    fn reviewer_verdict_rejects_an_example_then_the_real_verdict() {
        let output = format!(
            "Example output: {}\nActual verdict:\n{}",
            verdict_pass(),
            verdict_needs_fix()
        );
        assert_eq!(
            parse_reviewer_verdict(&output).unwrap_err(),
            "ambiguous reviewer verdict"
        );
    }

    #[test]
    fn reviewer_verdict_accepts_duplicate_identical_verdicts() {
        let output = format!("```json\n{}\n```\nAlso: {}", verdict_pass(), verdict_pass());
        let verdict = parse_reviewer_verdict(&output)
            .unwrap()
            .expect("one distinct verdict");
        assert_eq!(verdict.verdict, "PASS");
    }

    #[test]
    fn reviewer_verdict_accepts_one_fence() {
        let output = format!("```json\n{}\n```", verdict_needs_fix());
        let verdict = parse_reviewer_verdict(&output)
            .unwrap()
            .expect("one fenced verdict");
        assert_eq!(verdict.verdict, "NEEDS_FIX");
    }

    #[test]
    fn truncate_text_never_exceeds_the_budget() {
        let rendered = truncate_text("abcdef", 4, "[very long marker]");
        assert!(rendered.len() <= 4);
        let rendered = truncate_text("abcdef", 0, "marker");
        assert!(rendered.is_empty());
    }

    #[test]
    fn render_reports_failed_over_a_stale_needs_fix_verdict() {
        let plan = simple_plan();
        let mut runner = FakeRunner::new(vec![
            ok("impl v1"),
            ok(&verdict_needs_fix()),
            failed("repair exploded"),
        ]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 3);
        assert!(outcome.steps.iter().any(|step| step.is_error));
        assert_eq!(
            outcome
                .verdict
                .as_ref()
                .map(|verdict| verdict.verdict.as_str()),
            Some("NEEDS_FIX")
        );
        let rendered = render_results_block(&plan, &outcome);
        assert!(rendered.contains("status=failed"), "{rendered}");
        assert!(!rendered.contains("status=needs_fix"), "{rendered}");
    }

    #[test]
    fn plan_status_treats_a_stopped_dispatch_as_failed() {
        let no_error_step = StepOutcome {
            id: "s1".to_string(),
            role: "implementer".to_string(),
            status: "ok".to_string(),
            output: String::new(),
            is_error: false,
        };
        let outcome = PlanOutcome {
            goal: "g".to_string(),
            steps: vec![no_error_step],
            rounds: 0,
            repairs: 0,
            verdict: None,
            stopped: Some("dispatch \"s1\" failed: child exited".to_string()),
        };
        assert_eq!(plan_status(&outcome), "failed");

        let blocked = PlanOutcome {
            goal: "g".to_string(),
            steps: Vec::new(),
            rounds: 0,
            repairs: 0,
            verdict: None,
            stopped: Some("reviewer verdict unparseable".to_string()),
        };
        assert_eq!(plan_status(&blocked), "blocked");

        // No step and no stop is not a pass: there is no evidence of work.
        let empty = PlanOutcome {
            goal: "g".to_string(),
            steps: Vec::new(),
            rounds: 0,
            repairs: 0,
            verdict: None,
            stopped: None,
        };
        assert_eq!(plan_status(&empty), "failed");
        let mut empty_pass = empty.clone();
        empty_pass.verdict = Some(ReviewerVerdict {
            verdict: "PASS".to_string(),
            findings: Vec::new(),
        });
        assert_eq!(plan_status(&empty_pass), "failed");

        let mut needs_fix = outcome.clone();
        needs_fix.stopped = None;
        needs_fix.verdict = Some(ReviewerVerdict {
            verdict: "NEEDS_FIX".to_string(),
            findings: Vec::new(),
        });
        assert_eq!(plan_status(&needs_fix), "needs_fix");

        let mut passed = needs_fix.clone();
        passed.verdict = Some(ReviewerVerdict {
            verdict: "PASS".to_string(),
            findings: Vec::new(),
        });
        assert_eq!(plan_status(&passed), "pass");

        // Execution without a reviewer is not a reviewed pass.
        let mut unreviewed = outcome.clone();
        unreviewed.stopped = None;
        unreviewed.verdict = None;
        assert_eq!(plan_status(&unreviewed), "unverified");
    }

    #[test]
    fn reviewer_verdict_format_is_repaired_without_rerunning_the_implementer() {
        let plan = simple_plan();
        let mut runner = FakeRunner::new(vec![
            ok("impl"),
            ok("Looks fine to me."),
            ok("Still prose, no JSON."),
            ok(&verdict_pass()),
        ]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(outcome.repairs, 2);
        assert_eq!(
            outcome
                .verdict
                .as_ref()
                .map(|verdict| verdict.verdict.as_str()),
            Some("PASS")
        );
        assert_eq!(
            runner
                .calls
                .iter()
                .filter(|(role, _)| role == "implementer")
                .count(),
            1,
            "a verdict-format repair must not re-run the implementer"
        );
        assert_eq!(
            runner
                .calls
                .iter()
                .filter(|(role, _)| role == "reviewer")
                .count(),
            3,
            "initial reviewer plus two repairs"
        );
        let rendered = render_results_block(&plan, &outcome);
        assert!(rendered.contains("repairs=2"), "{rendered}");
    }

    #[test]
    fn reviewer_verdict_repair_gives_up_after_the_cap() {
        let plan = simple_plan();
        let mut runner = FakeRunner::new(vec![ok("impl"), ok("prose"), ok("prose"), ok("prose")]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(outcome.repairs, MAX_VERDICT_REPAIRS);
        assert_eq!(
            outcome.stopped.as_deref(),
            Some("reviewer verdict unparseable")
        );
        assert_eq!(
            runner
                .calls
                .iter()
                .filter(|(role, _)| role == "reviewer")
                .count(),
            3
        );
        // The raw reviewer output is preserved on the last step.
        assert_eq!(
            outcome.steps.last().map(|step| step.output.as_str()),
            Some("prose")
        );
    }

    #[test]
    fn a_real_reviewer_failure_is_not_retried_as_a_format_repair() {
        for status in ["timed_out", "failed", "cancelled"] {
            let plan = simple_plan();
            let mut runner = FakeRunner::new(vec![
                ok("impl"),
                Ok(InProcessDispatchResult {
                    status: status.to_string(),
                    output: format!("[{status}]"),
                    is_error: true,
                }),
            ]);
            let outcome = execute_plan(&plan, &mut runner, 1_000);
            assert_eq!(
                runner.calls.len(),
                2,
                "{status} must not consume a verdict-repair attempt"
            );
            assert_eq!(outcome.repairs, 0);
            let expected = if status == "cancelled" {
                "cancelled".to_string()
            } else {
                format!("step \"s2\" failed with status \"{status}\"")
            };
            assert_eq!(outcome.stopped.as_deref(), Some(expected.as_str()));
        }
    }

    #[test]
    fn a_non_barricade_refusal_is_not_retried_as_a_format_repair() {
        let plan = simple_plan();
        let mut runner = FakeRunner::new(vec![
            ok("impl"),
            Ok(InProcessDispatchResult {
                status: "refused".to_string(),
                output: "refused toolset_not_granted: the reviewer may not write".to_string(),
                is_error: true,
            }),
        ]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(runner.calls.len(), 2);
        assert_eq!(outcome.repairs, 0);
        assert_eq!(
            outcome.stopped.as_deref(),
            Some("step \"s2\" failed with status \"refused\"")
        );
    }

    #[test]
    fn each_reviewer_gets_its_own_verdict_repair_budget() {
        let mut plan = plan(
            vec![
                step("s1", "implementer", "first", &[]),
                step("s2", "reviewer", "review first", &["s1"]),
                step("s3", "implementer", "second", &["s2"]),
                step("s4", "reviewer", "review second", &["s3"]),
            ],
            1,
        );
        plan.steps[3].repairs = Some("s3".into());
        let mut runner = FakeRunner::new(vec![
            ok("impl one"),
            ok("prose one"),
            ok("prose one"),
            ok(&verdict_pass()),
            ok("impl two"),
            ok("prose two"),
            ok("prose two"),
            ok(&verdict_pass()),
        ]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(outcome.repairs, 4, "two repairs for each reviewer");
        assert_eq!(
            outcome
                .verdict
                .as_ref()
                .map(|verdict| verdict.verdict.as_str()),
            Some("PASS")
        );
        assert!(outcome.stopped.is_none(), "{outcome:?}");
        assert_eq!(
            runner
                .calls
                .iter()
                .filter(|(role, _)| role == "reviewer")
                .count(),
            6
        );
        assert_eq!(
            runner
                .calls
                .iter()
                .filter(|(role, _)| role == "implementer")
                .count(),
            2
        );
    }

    #[test]
    fn ambiguous_reviewer_verdict_is_repaired_then_blocked() {
        let plan = simple_plan();
        let ambiguous = format!("Verdicts:\n{}\n{}", verdict_pass(), verdict_needs_fix());
        let mut runner = FakeRunner::new(vec![
            ok("impl"),
            ok(&ambiguous),
            ok(&ambiguous),
            ok(&ambiguous),
        ]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(outcome.repairs, MAX_VERDICT_REPAIRS);
        assert_eq!(
            outcome.stopped.as_deref(),
            Some("ambiguous reviewer verdict")
        );
        assert_eq!(
            runner
                .calls
                .iter()
                .filter(|(role, _)| role == "reviewer")
                .count(),
            3
        );
    }

    #[test]
    fn verdict_repair_suffix_names_the_attempt_and_forbids_prose() {
        let suffix = verdict_repair_suffix(2);
        assert!(suffix.contains("EXACTLY ONE JSON object"));
        assert!(suffix.contains("No prose, no examples"));
        assert!(suffix.contains("attempt 2/2"));
    }

    #[test]
    fn render_budgets_each_step_output() {
        let plan = simple_plan();
        let outcome = PlanOutcome {
            goal: plan.goal.clone(),
            steps: (0..4)
                .map(|index| StepOutcome {
                    id: format!("s{index}"),
                    role: "implementer".to_string(),
                    status: "ok".to_string(),
                    output: "z".repeat(MAX_PLAN_RESULT_BYTES),
                    is_error: false,
                })
                .collect(),
            rounds: 0,
            repairs: 0,
            verdict: None,
            stopped: None,
        };
        let rendered = render_results_block(&plan, &outcome);
        assert!(rendered.len() <= MAX_PLAN_RESULT_BYTES);
        assert!(rendered.contains("[step output truncated]"), "{rendered}");
        assert!(rendered.ends_with("[plan result truncated]"));
    }

    #[test]
    fn render_keeps_findings_when_step_outputs_are_huge() {
        let plan = simple_plan();
        let outcome = PlanOutcome {
            goal: plan.goal.clone(),
            steps: (0..4)
                .map(|index| StepOutcome {
                    id: format!("s{index}"),
                    role: "implementer".to_string(),
                    status: "ok".to_string(),
                    output: "z".repeat(MAX_PLAN_RESULT_BYTES),
                    is_error: false,
                })
                .collect(),
            rounds: 1,
            repairs: 0,
            verdict: parse_verdict_json(&verdict_needs_fix()),
            stopped: None,
        };
        let rendered = render_results_block(&plan, &outcome);
        assert!(rendered.len() <= MAX_PLAN_RESULT_BYTES);
        assert!(rendered.contains("findings="), "{rendered}");
        assert!(rendered.contains("src/lib.rs"), "findings were dropped");
        assert!(rendered.contains("[plan result truncated]"), "{rendered}");
    }

    #[test]
    fn render_caps_a_huge_goal_and_keeps_the_tail() {
        let mut plan = simple_plan();
        plan.goal = "g".repeat(MAX_PLAN_GOAL_BYTES);
        let outcome = PlanOutcome {
            goal: plan.goal.clone(),
            steps: vec![StepOutcome {
                id: "s1".to_string(),
                role: "implementer".to_string(),
                status: "ok".to_string(),
                output: "done".to_string(),
                is_error: false,
            }],
            rounds: 0,
            repairs: 0,
            verdict: parse_verdict_json(&verdict_needs_fix()),
            stopped: None,
        };
        let rendered = render_results_block(&plan, &outcome);
        assert!(rendered.len() <= MAX_PLAN_RESULT_BYTES);
        assert!(rendered.contains("goal="), "{rendered}");
        assert!(rendered.contains("[truncated]"), "{rendered}");
        assert!(rendered.contains("findings="), "tail was dropped");
        assert!(rendered.contains("src/lib.rs"), "findings were dropped");
    }

    #[test]
    fn render_caps_a_huge_step_status_and_keeps_the_tail() {
        let plan = simple_plan();
        let outcome = PlanOutcome {
            goal: plan.goal.clone(),
            steps: vec![StepOutcome {
                id: "s1".to_string(),
                role: "implementer".to_string(),
                status: "s".repeat(MAX_PLAN_RESULT_BYTES),
                output: "done".to_string(),
                is_error: false,
            }],
            rounds: 0,
            repairs: 0,
            verdict: parse_verdict_json(&verdict_pass()),
            stopped: None,
        };
        let rendered = render_results_block(&plan, &outcome);
        assert!(rendered.len() <= MAX_PLAN_RESULT_BYTES);
        assert!(
            rendered.contains("[step s1 role=implementer status="),
            "{rendered}"
        );
        assert!(rendered.contains("[truncated]"), "{rendered}");
        assert!(rendered.contains("verdict=PASS"), "tail was dropped");
    }

    #[test]
    fn render_caps_a_huge_stopped_reason_and_keeps_the_tail() {
        let plan = simple_plan();
        let outcome = PlanOutcome {
            goal: plan.goal.clone(),
            steps: Vec::new(),
            rounds: 0,
            repairs: 0,
            verdict: parse_verdict_json(&verdict_needs_fix()),
            stopped: Some("x".repeat(MAX_PLAN_RESULT_BYTES)),
        };
        let rendered = render_results_block(&plan, &outcome);
        assert!(rendered.len() <= MAX_PLAN_RESULT_BYTES);
        assert!(rendered.contains("stopped="), "{rendered}");
        assert!(rendered.contains("[truncated]"), "{rendered}");
        assert!(rendered.contains("findings="), "tail was dropped");
        assert!(rendered.contains("src/lib.rs"), "findings were dropped");
    }

    #[test]
    fn render_bounds_many_findings_with_huge_fields() {
        let plan = simple_plan();
        let findings: Vec<ReviewerFinding> = (0..100)
            .map(|index| ReviewerFinding {
                file: "f".repeat(4096),
                line: index,
                severity: "s".repeat(128),
                invariant: "i".repeat(4096),
                repro: "r".repeat(8192),
                priority: None,
                confidence: None,
                suggestion: None,
            })
            .collect();
        let outcome = PlanOutcome {
            goal: plan.goal.clone(),
            steps: Vec::new(),
            rounds: 0,
            repairs: 0,
            verdict: Some(ReviewerVerdict {
                verdict: "NEEDS_FIX".to_string(),
                findings,
            }),
            stopped: None,
        };
        let rendered = render_results_block(&plan, &outcome);
        assert!(rendered.len() <= MAX_PLAN_RESULT_BYTES);
        assert!(rendered.contains("findings=100"), "{rendered}");
        assert!(rendered.contains("findings_note="), "{rendered}");
        let json_line = rendered
            .lines()
            .find(|line| line.starts_with("[{") && line.contains("\"file\""))
            .expect("findings JSON line");
        assert!(
            json_line.len() <= MAX_PLAN_FINDINGS_BYTES,
            "findings JSON is {} bytes",
            json_line.len()
        );
    }

    #[test]
    fn render_contains_goal_steps_verdict_and_stopped() {
        let plan = simple_plan();
        let outcome = PlanOutcome {
            goal: plan.goal.clone(),
            steps: vec![StepOutcome {
                id: "s1".to_string(),
                role: "implementer".to_string(),
                status: "ok".to_string(),
                output: "did the work".to_string(),
                is_error: false,
            }],
            rounds: 0,
            repairs: 0,
            verdict: None,
            stopped: Some("reviewer verdict unparseable".to_string()),
        };
        let rendered = render_results_block(&plan, &outcome);
        assert!(rendered.contains("goal=ship the slice"), "{rendered}");
        assert!(rendered.contains("[step s1 role=implementer status=ok]"));
        assert!(rendered.contains("did the work"));
        assert!(rendered.contains("stopped=reviewer verdict unparseable"));
    }

    #[test]
    fn render_includes_verdict_and_findings() {
        let plan = simple_plan();
        let outcome = PlanOutcome {
            goal: plan.goal.clone(),
            steps: Vec::new(),
            rounds: 1,
            repairs: 0,
            verdict: parse_verdict_json(&verdict_needs_fix()),
            stopped: None,
        };
        let rendered = render_results_block(&plan, &outcome);
        assert!(rendered.contains("status=needs_fix"), "{rendered}");
        assert!(
            rendered.contains("verdict=NEEDS_FIX findings=1"),
            "{rendered}"
        );
        assert!(rendered.contains("src/lib.rs"), "{rendered}");
    }

    #[test]
    fn render_truncates_on_a_char_boundary() {
        let plan = simple_plan();
        let outcome = PlanOutcome {
            goal: plan.goal.clone(),
            steps: vec![StepOutcome {
                id: "s1".to_string(),
                role: "implementer".to_string(),
                status: "ok".to_string(),
                output: "é".repeat(MAX_PLAN_RESULT_BYTES),
                is_error: false,
            }],
            rounds: 0,
            repairs: 0,
            verdict: None,
            stopped: None,
        };
        let rendered = render_results_block(&plan, &outcome);
        assert!(rendered.len() <= MAX_PLAN_RESULT_BYTES);
        assert!(rendered.ends_with("[plan result truncated]"));
    }

    #[test]
    fn protocol_prompt_is_self_contained_and_bounded() {
        assert!(PLAN_PROTOCOL_PROMPT.contains("morpheus-plan"));
        assert!(PLAN_PROTOCOL_PROMPT.len() < 2048);
    }

    /// The planner is a reader: the protocol must promise the read-only fs
    /// tools it is actually granted, and must never claim it has no tools.
    #[test]
    fn protocol_prompt_states_the_read_only_tool_contract() {
        assert!(
            !PLAN_PROTOCOL_PROMPT.contains("No tools are available"),
            "{PLAN_PROTOCOL_PROMPT}"
        );
        assert!(
            PLAN_PROTOCOL_PROMPT.contains("read-only file tools (read, grep, glob, ls)"),
            "{PLAN_PROTOCOL_PROMPT}"
        );
        assert!(
            PLAN_PROTOCOL_PROMPT.contains("do not write, edit, or run shell"),
            "{PLAN_PROTOCOL_PROMPT}"
        );
        // The delegation contract itself is unchanged.
        for rule in ["max_rounds", "max_parallel", "depends_on", "read_only"] {
            assert!(PLAN_PROTOCOL_PROMPT.contains(rule), "{rule}");
        }
        assert!(matches!(
            extract_plan(PLAN_PROTOCOL_PROMPT),
            PlanParse::Found(_)
        ));
    }

    #[test]
    fn protocol_prompt_example_parses_as_a_plan() {
        match extract_plan(PLAN_PROTOCOL_PROMPT) {
            PlanParse::Found(plan) => {
                assert_eq!(plan.steps.len(), 2);
                assert_eq!(plan.steps[0].role, "implementer");
                assert_eq!(plan.steps[1].role, "reviewer");
            }
            other => panic!("protocol prompt example did not parse: {other:?}"),
        }
    }

    #[test]
    fn parse_structured_plan_args_validates_schema_and_dag() {
        let schema = plan_tool_schema();
        assert_eq!(schema["type"], "object");
        assert!(schema["properties"]["steps"].is_object());

        let valid = serde_json::json!({
            "goal": "ship structured plan",
            "steps": [
                {"id": "s1", "role": "implementer", "task": "edit code"},
                {"id": "s2", "role": "reviewer", "task": "review code", "depends_on": ["s1"]}
            ]
        });
        let parsed =
            parse_structured_plan_args(&valid, |r| matches!(r, "implementer" | "reviewer"))
                .expect("valid structured plan");
        assert_eq!(parsed.steps.len(), 2);
        assert!(!parsed.isolated_worktrees);

        let cyclic = serde_json::json!({
            "goal": "cycle",
            "steps": [
                {"id": "s1", "role": "implementer", "task": "a", "depends_on": ["s2"]},
                {"id": "s2", "role": "implementer", "task": "b", "depends_on": ["s1"]}
            ]
        });
        let err = parse_structured_plan_args(&cyclic, |_| true).unwrap_err();
        assert!(err.contains("cycle"), "{err}");
    }

    #[test]
    fn isolated_worktrees_run_parallel_writers_and_detect_integration_conflicts() {
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct WorktreeTestRunner {
            fail_integrate_on: Option<String>,
            integrated: Arc<Mutex<Vec<(String, String)>>>,
            active: Arc<Mutex<usize>>,
            max_active: Arc<Mutex<usize>>,
        }

        impl PlanRunner for WorktreeTestRunner {
            fn dispatch(
                &mut self,
                _role: &str,
                _task: &str,
                _timeout_ms: u64,
            ) -> Result<InProcessDispatchResult> {
                {
                    let mut cur = self.active.lock().unwrap();
                    *cur += 1;
                    let mut peak = self.max_active.lock().unwrap();
                    *peak = (*peak).max(*cur);
                }
                std::thread::sleep(std::time::Duration::from_millis(40));
                {
                    let mut cur = self.active.lock().unwrap();
                    *cur -= 1;
                }
                ok("implemented in worktree")
            }

            fn supports_worktree_isolation(&self) -> bool {
                true
            }

            fn with_worktree(
                &self,
                step_id: &str,
            ) -> std::result::Result<(Self, Option<String>), String> {
                Ok((self.clone(), Some(format!("wt-{step_id}"))))
            }

            fn integrate_worktree(
                &mut self,
                step_id: &str,
                worktree_id: &str,
            ) -> std::result::Result<(), String> {
                if self.fail_integrate_on.as_deref() == Some(step_id) {
                    return Err("overlapping edit in src/lib.rs".into());
                }
                self.integrated
                    .lock()
                    .unwrap()
                    .push((step_id.to_string(), worktree_id.to_string()));
                Ok(())
            }
        }

        let mut p = plan(
            vec![
                step("w1", "implementer", "edit module A", &[]),
                step("w2", "implementer", "edit module B", &[]),
            ],
            1,
        );
        p.isolated_worktrees = true;

        // Happy path: both writers execute concurrently and integrate in plan order.
        let mut runner = WorktreeTestRunner {
            fail_integrate_on: None,
            integrated: Arc::new(Mutex::new(Vec::new())),
            active: Arc::new(Mutex::new(0)),
            max_active: Arc::new(Mutex::new(0)),
        };
        let outcome = execute_plan(&p, &mut runner, 0);
        assert!(outcome.stopped.is_none(), "{outcome:?}");
        assert_eq!(*runner.max_active.lock().unwrap(), 2);
        assert_eq!(
            *runner.integrated.lock().unwrap(),
            vec![
                ("w1".to_string(), "wt-w1".to_string()),
                ("w2".to_string(), "wt-w2".to_string())
            ]
        );

        // Conflict path: integration conflict stops cleanly and names the step.
        let mut conflict_runner = WorktreeTestRunner {
            fail_integrate_on: Some("w2".into()),
            integrated: Arc::new(Mutex::new(Vec::new())),
            active: Arc::new(Mutex::new(0)),
            max_active: Arc::new(Mutex::new(0)),
        };
        let conflict = execute_plan(&p, &mut conflict_runner, 0);
        assert!(
            conflict
                .stopped
                .as_deref()
                .unwrap_or("")
                .contains("worktree integration conflict in step w2"),
            "{conflict:?}"
        );
        assert_eq!(plan_status(&conflict), "blocked");
    }

    #[test]
    fn worktree_wave_lifecycle_rolls_back_without_recording_completed_and_preserves_conflict() {
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct LifecycleRunner {
            fail_integrate_on: Option<String>,
            events: Arc<Mutex<Vec<String>>>,
            completed: Arc<Mutex<Vec<String>>>,
            discarded: Arc<Mutex<Vec<String>>>,
        }

        impl PlanRunner for LifecycleRunner {
            fn dispatch(
                &mut self,
                _role: &str,
                _task: &str,
                _timeout_ms: u64,
            ) -> Result<InProcessDispatchResult> {
                ok("implemented")
            }

            fn supports_worktree_isolation(&self) -> bool {
                true
            }

            fn begin_worktree_wave(&mut self) -> std::result::Result<(), String> {
                self.events.lock().unwrap().push("begin".into());
                Ok(())
            }

            fn with_worktree(
                &self,
                step_id: &str,
            ) -> std::result::Result<(Self, Option<String>), String> {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("prepare:{step_id}"));
                Ok((self.clone(), Some(format!("wt-{step_id}"))))
            }

            fn integrate_worktree(
                &mut self,
                step_id: &str,
                _worktree_id: &str,
            ) -> std::result::Result<(), String> {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("integrate:{step_id}"));
                if self.fail_integrate_on.as_deref() == Some(step_id) {
                    return Err(
                        "conflicting path(s): shared.rs (already changed by step w1)".into(),
                    );
                }
                Ok(())
            }

            fn rollback_worktree_wave(&mut self) -> std::result::Result<(), String> {
                self.events.lock().unwrap().push("rollback".into());
                Ok(())
            }

            fn discard_worktree(&mut self, _step_id: &str, worktree_id: &str) {
                self.discarded.lock().unwrap().push(worktree_id.to_string());
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("discard:{worktree_id}"));
            }

            fn finish_worktree_wave(&mut self) {
                self.events.lock().unwrap().push("finish".into());
            }

            fn record_step_completed(&mut self, step: &PlanStep, _outcome: &StepOutcome) {
                self.completed.lock().unwrap().push(step.id.clone());
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("completed:{}", step.id));
            }
        }

        let mut p = plan(
            vec![
                step("w1", "implementer", "edit A", &[]),
                step("w2", "implementer", "edit B", &[]),
                step("w3", "implementer", "edit C", &[]),
            ],
            1,
        );
        p.isolated_worktrees = true;

        let mut runner = LifecycleRunner {
            fail_integrate_on: Some("w2".into()),
            events: Arc::new(Mutex::new(Vec::new())),
            completed: Arc::new(Mutex::new(Vec::new())),
            discarded: Arc::new(Mutex::new(Vec::new())),
        };
        let outcome = execute_plan(&p, &mut runner, 0);
        assert_eq!(plan_status(&outcome), "blocked");
        assert!(
            outcome
                .stopped
                .as_deref()
                .unwrap_or("")
                .contains("worktree integration conflict in step w2"),
            "{outcome:?}"
        );
        // Rolled-back steps must NEVER be recorded completed.
        assert!(
            runner.completed.lock().unwrap().is_empty(),
            "rolled-back steps must not be recorded completed: {:?}",
            runner.completed.lock().unwrap()
        );
        // Conflicted w2 worktree is preserved; unintegrated sibling w3 is discarded.
        assert_eq!(*runner.discarded.lock().unwrap(), vec!["wt-w3".to_string()]);
        let events = runner.events.lock().unwrap().clone();
        assert_eq!(events.first().map(String::as_str), Some("begin"));
        assert!(events.contains(&"rollback".to_string()), "{events:?}");
        assert_eq!(events.last().map(String::as_str), Some("finish"));

        // Verify failure stops report "failed" while conflicts report "blocked".
        assert!(is_failure_stop("parallel worktree step failed"));
        assert!(is_failure_stop("worktree setup failed: no HEAD"));
        assert!(is_failure_stop("worktree setup failed for step w1: boom"));
        assert!(!is_failure_stop(
            "worktree integration conflict in step w2: conflict"
        ));
    }

    #[test]
    fn isolated_worktree_implementers_followed_by_independent_read_only_reviewer_passes() {
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct TwoWaveRunner {
            read_only: bool,
            integrated: Arc<Mutex<Vec<String>>>,
            completed: Arc<Mutex<Vec<String>>>,
            reviewer_saw_read_only: Arc<Mutex<bool>>,
            reviewer_task: Arc<Mutex<String>>,
            finished_waves: Arc<Mutex<usize>>,
        }

        impl PlanRunner for TwoWaveRunner {
            fn dispatch(
                &mut self,
                role: &str,
                task: &str,
                _timeout_ms: u64,
            ) -> Result<InProcessDispatchResult> {
                if role == "reviewer" {
                    *self.reviewer_saw_read_only.lock().unwrap() = self.read_only;
                    *self.reviewer_task.lock().unwrap() = task.to_string();
                    ok(&verdict_pass())
                } else {
                    ok(&format!("implemented:{task}"))
                }
            }

            fn supports_read_only(&self) -> bool {
                true
            }

            fn set_read_only(&mut self, read_only: bool) {
                self.read_only = read_only;
            }

            fn supports_worktree_isolation(&self) -> bool {
                true
            }

            fn with_worktree(
                &self,
                step_id: &str,
            ) -> std::result::Result<(Self, Option<String>), String> {
                Ok((self.clone(), Some(format!("wt-{step_id}"))))
            }

            fn integrate_worktree(
                &mut self,
                step_id: &str,
                _worktree_id: &str,
            ) -> std::result::Result<(), String> {
                self.integrated.lock().unwrap().push(step_id.to_string());
                Ok(())
            }

            fn finish_worktree_wave(&mut self) {
                *self.finished_waves.lock().unwrap() += 1;
            }

            fn record_step_completed(&mut self, step: &PlanStep, _outcome: &StepOutcome) {
                self.completed.lock().unwrap().push(step.id.clone());
            }
        }

        let mut r1 = step("r1", "reviewer", "verify integrated modules", &["w1", "w2"]);
        r1.read_only = true;
        r1.repair = false;
        let mut p = plan(
            vec![
                step("w1", "implementer", "build module alpha", &[]),
                step("w2", "implementer", "build module beta", &[]),
                r1,
            ],
            1,
        );
        p.isolated_worktrees = true;

        let mut runner = TwoWaveRunner {
            read_only: false,
            integrated: Arc::new(Mutex::new(Vec::new())),
            completed: Arc::new(Mutex::new(Vec::new())),
            reviewer_saw_read_only: Arc::new(Mutex::new(false)),
            reviewer_task: Arc::new(Mutex::new(String::new())),
            finished_waves: Arc::new(Mutex::new(0)),
        };

        let outcome = execute_plan(&p, &mut runner, 0);
        assert!(outcome.stopped.is_none(), "{outcome:?}");
        assert_eq!(plan_status(&outcome), "pass");
        assert_eq!(
            outcome.verdict.as_ref().map(|v| v.verdict.as_str()),
            Some("PASS")
        );
        assert_eq!(
            *runner.integrated.lock().unwrap(),
            vec!["w1".to_string(), "w2".to_string()]
        );
        assert_eq!(
            *runner.completed.lock().unwrap(),
            vec!["w1".to_string(), "w2".to_string(), "r1".to_string()]
        );
        assert_eq!(*runner.finished_waves.lock().unwrap(), 1);
        assert!(*runner.reviewer_saw_read_only.lock().unwrap());
        let rev_task = runner.reviewer_task.lock().unwrap().clone();
        assert!(
            rev_task.contains("implemented:build module alpha"),
            "{rev_task}"
        );
        assert!(
            rev_task.contains("implemented:build module beta"),
            "{rev_task}"
        );
    }

    #[test]
    fn isolated_worktree_wave_does_not_consume_repair_rounds() {
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct RepairAfterWorktreeRunner {
            dispatches: Arc<Mutex<Vec<(String, String)>>>,
            review_calls: Arc<Mutex<usize>>,
        }

        impl PlanRunner for RepairAfterWorktreeRunner {
            fn dispatch(
                &mut self,
                _role: &str,
                _task: &str,
                _timeout_ms: u64,
            ) -> Result<InProcessDispatchResult> {
                unreachable!("dispatch_step handles all steps")
            }

            fn dispatch_step(
                &mut self,
                step: &PlanStep,
                task: &str,
                _timeout_ms: u64,
            ) -> Result<InProcessDispatchResult> {
                self.dispatches
                    .lock()
                    .unwrap()
                    .push((step.id.clone(), task.to_string()));
                if step.role == "reviewer" {
                    let mut calls = self.review_calls.lock().unwrap();
                    *calls += 1;
                    if *calls == 1 {
                        ok(&verdict_needs_fix())
                    } else {
                        ok(&verdict_pass())
                    }
                } else {
                    ok(&format!("done:{}:{}", step.id, task))
                }
            }

            fn supports_worktree_isolation(&self) -> bool {
                true
            }

            fn with_worktree(
                &self,
                step_id: &str,
            ) -> std::result::Result<(Self, Option<String>), String> {
                Ok((self.clone(), Some(format!("wt-{step_id}"))))
            }

            fn integrate_worktree(
                &mut self,
                _step_id: &str,
                _worktree_id: &str,
            ) -> std::result::Result<(), String> {
                Ok(())
            }
        }

        let mut r1 = step("r1", "reviewer", "verify wave 1", &["w1", "w2"]);
        r1.repair = true;
        r1.repairs = Some("w1".to_string());
        let mut p = plan(
            vec![
                step("w1", "implementer", "build module alpha", &[]),
                step("w2", "implementer", "build module beta", &[]),
                r1,
            ],
            1,
        );
        p.isolated_worktrees = true;

        let mut runner = RepairAfterWorktreeRunner {
            dispatches: Arc::new(Mutex::new(Vec::new())),
            review_calls: Arc::new(Mutex::new(0)),
        };
        let outcome = execute_plan(&p, &mut runner, 0);
        assert!(outcome.stopped.is_none(), "{outcome:?}");
        assert_eq!(
            outcome.rounds, 1,
            "only the single repair cycle should count"
        );
        assert_eq!(plan_status(&outcome), "pass");
        assert_eq!(
            outcome.verdict.as_ref().map(|v| v.verdict.as_str()),
            Some("PASS")
        );
        assert_eq!(*runner.review_calls.lock().unwrap(), 2);

        let dispatches = runner.dispatches.lock().unwrap().clone();
        let w1_calls: Vec<&str> = dispatches
            .iter()
            .filter(|(id, _)| id == "w1")
            .map(|(_, task)| task.as_str())
            .collect();
        let w2_calls = dispatches.iter().filter(|(id, _)| id == "w2").count();
        assert_eq!(w1_calls.len(), 2, "w1 should run once + be repaired once");
        assert!(
            w1_calls[1].contains("[REVIEW FINDINGS]"),
            "second w1 dispatch should be a repair task: {:?}",
            w1_calls[1]
        );
        assert_eq!(w2_calls, 1, "w2 should not be re-run");
    }

    /// Deterministic SplitMix64 PRNG (zero external dependencies) for seeded
    /// Phase Eight property tests (RELY-001).
    struct SplitMix64(u64);

    impl SplitMix64 {
        fn new(seed: u64) -> Self {
            Self(seed)
        }

        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }

        fn gen_range(&mut self, upper: usize) -> usize {
            if upper <= 1 {
                0
            } else {
                (self.next_u64() as usize) % upper
            }
        }

        fn gen_bool(&mut self, num: u64, den: u64) -> bool {
            (self.next_u64() % den) < num
        }
    }

    fn plan_has_cycle(plan: &TeamPlan) -> bool {
        let mut by_id = BTreeMap::new();
        for (i, s) in plan.steps.iter().enumerate() {
            by_id.insert(s.id.as_str(), i);
        }
        let n = plan.steps.len();
        let mut state = vec![0u8; n]; // 0 = unvisited, 1 = visiting, 2 = done
        fn dfs(u: usize, plan: &TeamPlan, by_id: &BTreeMap<&str, usize>, state: &mut [u8]) -> bool {
            state[u] = 1;
            for dep in &plan.steps[u].depends_on {
                if let Some(&v) = by_id.get(dep.as_str()) {
                    if state[v] == 1 || (state[v] == 0 && dfs(v, plan, by_id, state)) {
                        return true;
                    }
                }
            }
            state[u] = 2;
            false
        }
        for i in 0..n {
            if state[i] == 0 && dfs(i, plan, &by_id, &mut state) {
                return true;
            }
        }
        false
    }

    fn plan_has_duplicate_ids(plan: &TeamPlan) -> bool {
        let mut seen = std::collections::BTreeSet::new();
        plan.steps.iter().any(|s| !seen.insert(s.id.as_str()))
    }

    #[derive(Clone)]
    struct DeterministicPassRunner {
        order: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl DeterministicPassRunner {
        fn new() -> Self {
            Self {
                order: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }

        fn order(&self) -> Vec<String> {
            self.order.lock().unwrap().clone()
        }
    }

    impl PlanRunner for DeterministicPassRunner {
        fn dispatch(
            &mut self,
            role: &str,
            _task: &str,
            _timeout_ms: u64,
        ) -> Result<InProcessDispatchResult> {
            if role == "reviewer" {
                ok(&verdict_pass())
            } else {
                ok("ok")
            }
        }

        fn dispatch_step(
            &mut self,
            step: &PlanStep,
            _task: &str,
            _timeout_ms: u64,
        ) -> Result<InProcessDispatchResult> {
            self.order.lock().unwrap().push(step.id.clone());
            if step.role == "reviewer" {
                ok(&verdict_pass())
            } else {
                ok(&format!("ok:{}", step.id))
            }
        }
    }

    #[test]
    fn property_random_dags_enforce_invariants_and_execute_without_deadlock() {
        let mut rng = SplitMix64::new(0x5eed_cafe_1234_5678);
        let roles = ["implementer", "reviewer"];
        let has_role = |r: &str| matches!(r, "implementer" | "reviewer");

        let mut accepted = 0usize;
        let mut rejected_cycles = 0usize;
        let mut rejected_dups = 0usize;
        let mut rejected_oversize = 0usize;

        for case in 0..250 {
            // Mix valid-sized and oversized plans (1..=10 steps).
            let count = if case % 10 == 0 {
                MAX_PLAN_STEPS + 1 + rng.gen_range(2)
            } else {
                1 + rng.gen_range(MAX_PLAN_STEPS)
            };
            let force_dup = case % 13 == 0 && count >= 2;
            let allow_back_edges = case % 3 == 0;

            let mut steps = Vec::with_capacity(count);
            for i in 0..count {
                let id = if force_dup && i == count - 1 {
                    "s0".to_string()
                } else {
                    format!("s{i}")
                };
                let role = roles[rng.gen_range(roles.len())];
                let mut s = step(&id, role, &format!("task {case}-{i}"), &[]);
                if role == "reviewer" {
                    // Use read_only on ~half of reviewers to test both repair & read-only paths.
                    let ro = rng.gen_bool(1, 2);
                    s.read_only = ro;
                    s.repair = !ro;
                }
                for j in 0..count {
                    let candidate = format!("s{j}");
                    if allow_back_edges {
                        if rng.gen_bool(1, 4) && !s.depends_on.contains(&candidate) {
                            s.depends_on.push(candidate);
                        }
                    } else if j < i && rng.gen_bool(1, 3) {
                        s.depends_on.push(candidate);
                    }
                }
                steps.push(s);
            }

            // If a repair-capable reviewer has >1 transitive implementer dep, sometimes set
            // `repairs` to a valid transitive implementer so we get plenty of accepted DAGs too.
            let candidate = plan(steps, 1);
            let has_cycle = plan_has_cycle(&candidate);
            let has_dup = plan_has_duplicate_ids(&candidate);
            let oversize = candidate.steps.len() > MAX_PLAN_STEPS;

            let verdict = validate_plan(&candidate, has_role);
            if has_cycle {
                assert!(
                    verdict.is_err(),
                    "case {case}: validate_plan accepted a cyclic graph: {candidate:?}"
                );
                rejected_cycles += 1;
            }
            if has_dup {
                assert!(
                    verdict.is_err(),
                    "case {case}: validate_plan accepted duplicate step IDs: {candidate:?}"
                );
                rejected_dups += 1;
            }
            if oversize {
                assert!(
                    verdict.is_err(),
                    "case {case}: validate_plan accepted >{MAX_PLAN_STEPS} steps"
                );
                rejected_oversize += 1;
            }

            if verdict.is_ok() {
                accepted += 1;
                let mut runner = DeterministicPassRunner::new();
                let outcome = execute_plan(&candidate, &mut runner, 0);
                assert!(
                    outcome.stopped.is_none(),
                    "case {case}: accepted DAG stopped unexpectedly: {outcome:?}"
                );
                // Every step must have executed at least once, and every explicit
                // dependency must have run before its dependent.
                let executed_order = runner.order();
                for s in &candidate.steps {
                    let pos = executed_order
                        .iter()
                        .position(|id| id == &s.id)
                        .unwrap_or_else(|| {
                            panic!("case {case}: step {} never executed (deadlock?)", s.id)
                        });
                    for dep in &s.depends_on {
                        let dep_pos = executed_order
                            .iter()
                            .position(|id| id == dep)
                            .expect("dependency executed");
                        assert!(
                            dep_pos < pos,
                            "case {case}: dependency {dep} ran after {}",
                            s.id
                        );
                    }
                }
            }
        }

        assert!(
            accepted >= 50,
            "expected >=50 accepted random DAGs, got {accepted}"
        );
        assert!(
            rejected_cycles > 0,
            "expected cyclic graphs to be exercised"
        );
        assert!(
            rejected_dups > 0,
            "expected duplicate-ID graphs to be exercised"
        );
        assert!(oversize_count_ok(rejected_oversize));
    }

    fn oversize_count_ok(n: usize) -> bool {
        n > 0
    }

    #[test]
    fn property_random_graph_mutations_preserve_all_safety_invariants() {
        let mut rng = SplitMix64::new(0xdead_beef_9876_5432);
        let has_role = |r: &str| matches!(r, "implementer" | "reviewer");

        let mut total_applied = 0usize;
        let mut rejected_completed_edits = 0usize;
        let mut rejected_budget_overflow = 0usize;

        for trial in 0..80 {
            let mut p = plan(
                vec![step("s0", "implementer", "seed implementer", &[]), {
                    let mut r = step("r0", "reviewer", "seed reviewer", &["s0"]);
                    r.read_only = true;
                    r.repair = false;
                    r
                }],
                1,
            );
            assert!(validate_plan(&p, has_role).is_ok());
            let mut graph = GraphState::default();
            let mut completed = std::collections::BTreeSet::new();
            let mut next_id = 1usize;

            // Mark s0 completed on half the trials so mutations target completed steps too.
            if trial % 2 == 0 {
                completed.insert("s0".to_string());
            }

            // Attempt up to 40 mutations per trial (exceeding MAX_PLAN_MUTATIONS = 32).
            for _ in 0..40 {
                let ids: Vec<String> = p.steps.iter().map(|s| s.id.clone()).collect();
                let target_idx = rng.gen_range(ids.len());
                let target_id = ids[target_idx].clone();
                let mutation = match rng.gen_range(5) {
                    0 => {
                        let id = if rng.gen_bool(1, 5) {
                            // Deliberately collide with an existing ID.
                            ids[rng.gen_range(ids.len())].clone()
                        } else {
                            let id = format!("m{next_id}");
                            next_id += 1;
                            id
                        };
                        let role = if rng.gen_bool(1, 2) {
                            "implementer"
                        } else {
                            "reviewer"
                        };
                        let mut s = step(&id, role, "added step", &[]);
                        if role == "reviewer" {
                            s.read_only = true;
                            s.repair = false;
                        }
                        if rng.gen_bool(1, 2) {
                            s.depends_on.push(ids[rng.gen_range(ids.len())].clone());
                        }
                        GraphMutation::AddStep { step: s }
                    }
                    1 => {
                        let dep = ids[rng.gen_range(ids.len())].clone();
                        GraphMutation::AddDependency {
                            step_id: target_id.clone(),
                            depends_on: dep,
                        }
                    }
                    2 => {
                        let id_a = format!("d{}a", next_id);
                        let id_b = format!("d{}b", next_id);
                        next_id += 1;
                        let ro = p.steps[target_idx].read_only;
                        let role = if ro { "reviewer" } else { "implementer" };
                        let mut a = step(&id_a, role, "sub a", &[]);
                        let mut b = step(&id_b, role, "sub b", &[&id_a]);
                        if ro {
                            a.read_only = true;
                            a.repair = false;
                            b.read_only = true;
                            b.repair = false;
                        }
                        GraphMutation::Decompose {
                            step_id: target_id.clone(),
                            substeps: vec![a, b],
                        }
                    }
                    3 => GraphMutation::ReportBlocker {
                        step_id: target_id.clone(),
                        reason: "blocked by external dep".into(),
                    },
                    _ => {
                        let vid = format!("v{next_id}");
                        next_id += 1;
                        GraphMutation::RequestVerification {
                            step_id: target_id.clone(),
                            id: vid,
                            task: "verify step".into(),
                        }
                    }
                };

                let targets_completed = match &mutation {
                    GraphMutation::AddDependency { step_id, .. }
                    | GraphMutation::Decompose { step_id, .. }
                    | GraphMutation::ReportBlocker { step_id, .. } => completed.contains(step_id),
                    _ => false,
                };
                let budget_full = graph.mutations.len() >= MAX_PLAN_MUTATIONS;

                let is_pending = |id: &str| !completed.contains(id);
                let check = validate_mutation(&p, &graph, &mutation, is_pending, has_role);
                if targets_completed {
                    assert!(
                        check.is_err(),
                        "trial {trial}: validate_mutation accepted edit to completed step: {mutation:?}"
                    );
                    rejected_completed_edits += 1;
                }
                if budget_full {
                    assert!(
                        check.is_err(),
                        "trial {trial}: validate_mutation exceeded MAX_PLAN_MUTATIONS"
                    );
                    rejected_budget_overflow += 1;
                }

                let prev_plan = p.clone();
                let prev_graph = graph.clone();
                let res = apply_mutation(&mut p, &mut graph, mutation, is_pending, has_role);
                assert_eq!(check.is_ok(), res.is_ok());
                if res.is_ok() {
                    total_applied += 1;
                    assert!(p.steps.len() <= MAX_PLAN_STEPS);
                    assert!(graph.mutations.len() <= MAX_PLAN_MUTATIONS);
                    assert!(!plan_has_cycle(&p));
                    assert!(!plan_has_duplicate_ids(&p));
                    assert!(validate_plan(&p, has_role).is_ok());
                } else {
                    assert_eq!(p, prev_plan, "rejected mutation must not mutate plan");
                    assert_eq!(graph, prev_graph, "rejected mutation must not mutate graph");
                }
            }

            // Every accepted mutated graph executes cleanly without panic or deadlock.
            let mut runner = DeterministicPassRunner::new();
            let outcome = execute_plan(&p, &mut runner, 0);
            assert!(
                outcome.stopped.is_none(),
                "trial {trial}: accepted mutated graph stopped unexpectedly: {outcome:?}"
            );
        }

        assert!(
            total_applied >= 100,
            "expected >=100 applied mutations, got {total_applied}"
        );
        assert!(
            rejected_completed_edits > 0,
            "expected completed-step edits to be rejected"
        );

        // Explicitly saturate the 32-mutation budget and prove the 33rd is rejected.
        let mut p = plan(vec![step("s0", "implementer", "work", &[])], 1);
        let mut graph = GraphState::default();
        for i in 0..MAX_PLAN_MUTATIONS {
            graph.mutations.push(GraphMutation::ReportBlocker {
                step_id: format!("hist-{i}"),
                reason: "historical".into(),
            });
        }
        let extra = GraphMutation::AddStep {
            step: step("s_overflow", "implementer", "too many mutations", &[]),
        };
        if validate_mutation(&p, &graph, &extra, |_| true, has_role).is_err() {
            rejected_budget_overflow += 1;
        }
        assert!(
            rejected_budget_overflow > 0,
            "33rd mutation must be rejected"
        );
        assert!(
            apply_mutation(&mut p, &mut graph, extra, |_| true, has_role).is_err(),
            "apply_mutation must reject 33rd mutation"
        );
    }
}
