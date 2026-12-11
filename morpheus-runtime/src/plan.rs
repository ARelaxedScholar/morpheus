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
use crate::error::Result;
use crate::tools::InProcessDispatchResult;
use serde::{Deserialize, Serialize};

/// Maximum number of steps in one plan.
pub const MAX_PLAN_STEPS: usize = 8;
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
/// Hard cap on the number of extra repair cycles.
const HARD_MAX_PLAN_ROUNDS: u8 = 3;
/// Reviewer verdict-format repair attempts before the plan is blocked.
pub const MAX_VERDICT_REPAIRS: u8 = 2;

/// One ordered step in a team plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanStep {
    pub id: String,
    pub role: String,
    pub task: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

/// A strict orchestrator plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamPlan {
    pub goal: String,
    pub steps: Vec<PlanStep>,
    #[serde(default = "default_max_rounds")]
    pub max_rounds: u8,
}

fn default_max_rounds() -> u8 {
    DEFAULT_PLAN_MAX_ROUNDS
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepOutcome {
    pub id: String,
    pub role: String,
    pub status: String,
    pub output: String,
    pub is_error: bool,
}

/// The full outcome of executing a plan.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanOutcome {
    pub goal: String,
    pub steps: Vec<StepOutcome>,
    pub rounds: u8,
    /// Reviewer verdict-format repairs issued (implementer was not re-run).
    pub repairs: u8,
    pub verdict: Option<ReviewerVerdict>,
    pub stopped: Option<String>,
}

/// Dependency-injected dispatcher used by [`execute_plan`].
///
/// Implementations may run a role in-process, spawn a child binary, or return
/// scripted results in tests. `execute_plan` never talks to a model directly.
pub trait PlanRunner {
    fn dispatch(
        &mut self,
        role: &str,
        task: &str,
        timeout_ms: u64,
    ) -> Result<InProcessDispatchResult>;

    /// Whether the plan has been cancelled. Checked before every dispatch, so a
    /// cancelled plan never starts another child.
    fn is_cancelled(&self) -> bool {
        false
    }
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
/// Prose outside the fence is ignored. Zero blocks is [`PlanParse::Absent`],
/// more than one is malformed, and a body that is not one strict JSON
/// `TeamPlan` is malformed.
pub fn extract_plan(text: &str) -> PlanParse {
    let blocks: Vec<FencedBlock> = fenced_blocks(text)
        .into_iter()
        .filter(|block| block.info.eq_ignore_ascii_case("morpheus-plan"))
        .collect();
    match blocks.len() {
        0 => PlanParse::Absent,
        1 => match barricade::parse_structured(&blocks[0].body) {
            Some(value) => match serde_json::from_value::<TeamPlan>(value) {
                Ok(plan) => PlanParse::Found(plan),
                Err(error) => PlanParse::Malformed(short_json_error(&error)),
            },
            None => PlanParse::Malformed("plan block is not valid JSON".to_string()),
        },
        _ => PlanParse::Malformed("multiple morpheus-plan blocks".to_string()),
    }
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
    }

    if has_dependency_cycle(plan) {
        return Err("plan dependency cycle".to_string());
    }

    for (index, step) in plan.steps.iter().enumerate() {
        for dependency in &step.depends_on {
            let Some(dependency_index) = plan
                .steps
                .iter()
                .position(|candidate| &candidate.id == dependency)
            else {
                return Err(format!(
                    "plan step {:?} depends on unknown step {dependency:?}",
                    step.id
                ));
            };
            if dependency_index >= index {
                return Err(format!(
                    "plan step {:?} must depend only on earlier steps in a sequential plan",
                    step.id
                ));
            }
        }
    }

    if !plan.steps.iter().any(|step| step.role == "implementer") {
        return Err("plan must contain at least one implementer step".to_string());
    }

    for (index, step) in plan.steps.iter().enumerate() {
        if step.role != "reviewer" {
            continue;
        }
        if !plan.steps[..index]
            .iter()
            .any(|candidate| candidate.role == "implementer")
        {
            return Err(format!(
                "reviewer step {:?} must follow an implementer step",
                step.id
            ));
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
        for dependency in &plan.steps[index].depends_on {
            if let Some(dependency_index) = plan
                .steps
                .iter()
                .position(|candidate| &candidate.id == dependency)
            {
                if visit(plan, dependency_index, state) {
                    return true;
                }
            }
        }
        state[index] = 2;
        false
    }

    let mut state = vec![0u8; plan.steps.len()];
    (0..plan.steps.len()).any(|index| visit(plan, index, &mut state))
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

#[derive(Deserialize)]
struct RawReviewerVerdict {
    verdict: String,
    #[serde(default)]
    findings: Vec<ReviewerFinding>,
}

fn verdict_from_value(value: serde_json::Value) -> Option<ReviewerVerdict> {
    if !value
        .get("verdict")
        .is_some_and(|verdict| verdict.is_string())
    {
        return None;
    }
    let raw: RawReviewerVerdict = serde_json::from_value(value).ok()?;
    matches!(raw.verdict.as_str(), "PASS" | "NEEDS_FIX").then_some(ReviewerVerdict {
        verdict: raw.verdict,
        findings: raw.findings,
    })
}

fn parse_verdict_json(raw: &str) -> Option<ReviewerVerdict> {
    verdict_from_value(barricade::parse_structured(raw)?)
}

/// Scan prose for every JSON object carrying an accepted string verdict.
fn scan_verdict_objects(text: &str) -> Vec<ReviewerVerdict> {
    let mut verdicts = Vec::new();
    let mut offset = 0;
    while offset < text.len() {
        let rest = &text[offset..];
        let Some(relative) = rest.find('{') else {
            break;
        };
        let start = offset + relative;
        let mut stream =
            serde_json::Deserializer::from_str(&text[start..]).into_iter::<serde_json::Value>();
        match stream.next() {
            Some(Ok(value)) => {
                if let Some(verdict) = verdict_from_value(value) {
                    verdicts.push(verdict);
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
    verdicts
}

fn verdict_key(verdict: &ReviewerVerdict) -> (String, String) {
    (
        verdict.verdict.clone(),
        serde_json::to_string(&verdict.findings).unwrap_or_default(),
    )
}

/// Parse a reviewer output from real dispatch framing.
///
/// The whole framing-stripped text wins when it is exactly one verdict object.
/// Otherwise every ```json fence object and every brace-scanned object with a
/// string verdict is collected. Zero distinct candidates means no verdict;
/// more than one distinct candidate is an explicit ambiguity error. Only
/// `PASS` and `NEEDS_FIX` are accepted, and findings may be absent.
fn parse_reviewer_verdict(output: &str) -> std::result::Result<Option<ReviewerVerdict>, String> {
    let text = strip_dispatch_framing(output);
    if let Some(verdict) = parse_verdict_json(text) {
        return Ok(Some(verdict));
    }

    let mut candidates = Vec::new();
    for block in fenced_blocks(text) {
        if block.info.eq_ignore_ascii_case("json") {
            if let Some(verdict) = parse_verdict_json(block.body.trim()) {
                candidates.push(verdict);
            }
        }
    }
    candidates.extend(scan_verdict_objects(text));

    let mut seen: Vec<(String, String)> = Vec::new();
    let mut distinct: Vec<ReviewerVerdict> = Vec::new();
    for candidate in candidates {
        let key = verdict_key(&candidate);
        if !seen.contains(&key) {
            seen.push(key);
            distinct.push(candidate);
        }
    }
    match distinct.len() {
        0 => Ok(None),
        1 => Ok(distinct.pop()),
        _ => Err("ambiguous reviewer verdict".to_string()),
    }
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

/// The most recent completed implementer output, which is the evidence the
/// team contract requires the reviewer to audit.
fn latest_implementer_evidence(outcome: &PlanOutcome) -> Option<&str> {
    outcome
        .steps
        .iter()
        .rev()
        .find(|step| step.role == "implementer")
        .map(|step| step.output.as_str())
}

/// Append the implementer evidence to a reviewer task within the task budget.
///
/// Both the base task and the evidence are truncated independently so the
/// final string can never exceed [`MAX_PLAN_TASK_BYTES`]. Re-reviews pass the
/// latest implementer outcome, so there is exactly one evidence section.
fn reviewer_task_with_evidence(base_task: &str, evidence: Option<&str>) -> String {
    let Some(evidence) = evidence else {
        return truncate_plan_task(base_task);
    };
    let base_budget = MAX_PLAN_TASK_BYTES.saturating_sub(IMPLEMENTER_EVIDENCE_HEADER.len());
    let base = truncate_text(base_task, base_budget, TASK_TRUNCATION_MARKER);
    let evidence_budget =
        MAX_PLAN_TASK_BYTES.saturating_sub(base.len() + IMPLEMENTER_EVIDENCE_HEADER.len());
    let evidence = truncate_text(evidence, evidence_budget, TASK_TRUNCATION_MARKER);
    format!("{base}{IMPLEMENTER_EVIDENCE_HEADER}{evidence}")
}

/// The exact suffix appended to a reviewer task for a verdict-format repair.
/// Keeping the wording here means every caller (and test) sees one string.
pub fn verdict_repair_suffix(attempt: u8) -> String {
    format!(
        "Return EXACTLY ONE JSON object: {{\"verdict\":\"PASS\"|\"NEEDS_FIX\",\"findings\":[...]}}. No prose, no examples. Automatic repair attempt {attempt}/{MAX_VERDICT_REPAIRS}."
    )
}

/// Append the verdict-repair suffix without exceeding the task cap. The base
/// task is truncated first, so the instructions always survive.
fn reviewer_task_with_repair(base: &str, attempt: u8) -> String {
    let suffix = format!("\n\n{}", verdict_repair_suffix(attempt));
    let base_budget = MAX_PLAN_TASK_BYTES.saturating_sub(suffix.len());
    let base = truncate_text(base, base_budget, TASK_TRUNCATION_MARKER);
    format!("{base}{suffix}")
}

/// Execute a plan in strict vector order. Dependencies are validated as
/// earlier-only, so no scheduler is needed.
///
/// A runner error or `is_error` step stops the whole plan. A reviewer `PASS`
/// records the verdict and advances to the next step. `NEEDS_FIX` re-runs the
/// nearest preceding implementer with the findings, then re-runs the reviewer,
/// at most `max_rounds` times; if it still needs fixing, the plan stops before
/// later steps.
pub fn execute_plan<R: PlanRunner>(
    plan: &TeamPlan,
    runner: &mut R,
    timeout_ms: u64,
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

    let mut index = 0;
    'plan: while index < plan.steps.len() {
        if runner.is_cancelled() {
            outcome.stopped = Some("cancelled".to_string());
            break;
        }
        let step = &plan.steps[index];
        let initial_task = if step.role == "reviewer" {
            reviewer_task_with_evidence(&step.task, latest_implementer_evidence(&outcome))
        } else {
            truncate_plan_task(&step.task)
        };
        let mut result = match runner.dispatch(&step.role, &initial_task, timeout_ms) {
            Ok(result) => result,
            Err(error) => {
                outcome.stopped = Some(format!("dispatch {:?} failed: {error}", step.id));
                break;
            }
        };
        outcome.steps.push(step_outcome(step, &result));
        if result.is_error {
            outcome.stopped = Some(if result.status == "cancelled" {
                "cancelled".to_string()
            } else {
                format!("step {:?} failed with status {:?}", step.id, result.status)
            });
            break;
        }
        if step.role != "reviewer" {
            index += 1;
            continue;
        }

        // The task that produced `result`; a verdict-format repair appends the
        // suffix to this same reviewer task (never the implementer).
        let mut review_base = initial_task.clone();
        // Local to this reviewer encounter: a later reviewer step gets its own
        // two repair attempts even if this one used both. `outcome.repairs`
        // stays the aggregate reported to the operator.
        let mut verdict_repairs = 0u8;

        loop {
            let verdict = match parse_reviewer_verdict(&result.output) {
                Ok(Some(verdict)) => verdict,
                other => {
                    let reason = match other {
                        Ok(None) => "reviewer verdict unparseable".to_string(),
                        Err(reason) => reason,
                        Ok(Some(_)) => {
                            // Defensive: a successful parse cannot land here,
                            // but stop gracefully instead of panicking.
                            outcome.stopped = Some("reviewer verdict parse error".to_string());
                            break 'plan;
                        }
                    };
                    if verdict_repairs >= MAX_VERDICT_REPAIRS {
                        outcome.stopped = Some(reason);
                        break 'plan;
                    }
                    let attempt = verdict_repairs.saturating_add(1);
                    let repair_task = reviewer_task_with_repair(&review_base, attempt);
                    if runner.is_cancelled() {
                        outcome.stopped = Some("cancelled".to_string());
                        break 'plan;
                    }
                    result = match runner.dispatch("reviewer", &repair_task, timeout_ms) {
                        Ok(result) => result,
                        Err(error) => {
                            outcome.stopped =
                                Some(format!("dispatch {:?} failed: {error}", step.id));
                            break 'plan;
                        }
                    };
                    verdict_repairs = attempt;
                    outcome.repairs = outcome.repairs.saturating_add(1);
                    outcome.steps.push(StepOutcome {
                        id: step.id.clone(),
                        role: "reviewer".to_string(),
                        status: result.status.clone(),
                        output: result.output.clone(),
                        is_error: result.is_error,
                    });
                    if result.is_error {
                        outcome.stopped = Some(if result.status == "cancelled" {
                            "cancelled".to_string()
                        } else {
                            format!("step {:?} failed with status {:?}", step.id, result.status)
                        });
                        break 'plan;
                    }
                    continue;
                }
            };
            outcome.verdict = Some(verdict.clone());
            if verdict.verdict == "PASS" {
                index += 1;
                break;
            }
            if outcome.rounds >= max_rounds {
                break 'plan;
            }

            let Some(implementer_position) = outcome
                .steps
                .iter()
                .rposition(|step| step.role == "implementer")
            else {
                outcome.stopped = Some("no implementer step to re-run".to_string());
                break 'plan;
            };
            let implementer_id = outcome.steps[implementer_position].id.clone();
            let implementer_task = plan
                .steps
                .iter()
                .find(|candidate| candidate.id == implementer_id)
                .map(|candidate| candidate.task.as_str())
                .unwrap_or_default();
            // Bound components before formatting so a huge reviewer findings
            // blob can never build a full over-cap string.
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
                break 'plan;
            }
            let repair = match runner.dispatch("implementer", &repair_task, timeout_ms) {
                Ok(result) => result,
                Err(error) => {
                    outcome.stopped = Some(format!("dispatch {implementer_id:?} failed: {error}"));
                    break 'plan;
                }
            };
            let implementer_output = repair.output.clone();
            outcome.steps.push(StepOutcome {
                id: implementer_id.clone(),
                role: "implementer".to_string(),
                status: repair.status.clone(),
                output: repair.output,
                is_error: repair.is_error,
            });
            if repair.is_error {
                outcome.stopped = Some(if repair.status == "cancelled" {
                    "cancelled".to_string()
                } else {
                    format!(
                        "step {implementer_id:?} failed with status {:?}",
                        repair.status
                    )
                });
                break 'plan;
            }
            outcome.rounds = outcome.rounds.saturating_add(1);

            let review_task = reviewer_task_with_evidence(&step.task, Some(&implementer_output));
            review_base = review_task.clone();
            if runner.is_cancelled() {
                outcome.stopped = Some("cancelled".to_string());
                break 'plan;
            }
            result = match runner.dispatch("reviewer", &review_task, timeout_ms) {
                Ok(result) => result,
                Err(error) => {
                    outcome.stopped = Some(format!("dispatch {:?} failed: {error}", step.id));
                    break 'plan;
                }
            };
            outcome.steps.push(StepOutcome {
                id: step.id.clone(),
                role: "reviewer".to_string(),
                status: result.status.clone(),
                output: result.output.clone(),
                is_error: result.is_error,
            });
            if result.is_error {
                outcome.stopped = Some(if result.status == "cancelled" {
                    "cancelled".to_string()
                } else {
                    format!("step {:?} failed with status {:?}", step.id, result.status)
                });
                break 'plan;
            }
        }
    }

    outcome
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
        || reason.starts_with("dispatch ")
        || reason.contains(" failed with status ")
}

/// Status precedence: failed, then blocked, then needs_fix, then pass.
///
/// Public so the CLI can map one plan status to exit codes and tone without
/// re-deriving the precedence (a stopped dispatch is `failed`, not merely
/// `blocked`).
pub fn plan_status(outcome: &PlanOutcome) -> &'static str {
    let has_error = outcome.steps.iter().any(|step| step.is_error);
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
        });
    }
    (bounded, truncated)
}

/// Self-contained instruction block telling a harness-less orchestrator how to
/// emit a plan instead of calling a `dispatch` tool it does not have.
pub const PLAN_PROTOCOL_PROMPT: &str = "\
[MORPHEUS PLAN PROTOCOL]
No tools are available to you. Do not attempt tool calls. To delegate work, emit exactly ONE fenced block:

```morpheus-plan
{\"goal\":\"what the plan achieves\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"self-contained implementation task\",\"depends_on\":[]},{\"id\":\"s2\",\"role\":\"reviewer\",\"task\":\"audit the implementation and tests\",\"depends_on\":[\"s1\"]}],\"max_rounds\":1}
```

Rules:
- If the request needs no delegation, or you need clarification, answer normally with NO plan block.
- The block contains one strict JSON object: goal, steps, max_rounds. No other keys, no prose inside the block.
- 1 to 8 steps. Steps execute in order.
- role is \"implementer\" or \"reviewer\". At least one implementer is required; a reviewer must come after an implementer.
- Each step needs a unique id, a self-contained task, and depends_on naming earlier ids only.
- max_rounds (default 1, max 3) bounds implementer/reviewer repair cycles after a reviewer NEEDS_FIX verdict.
- Prose outside the block is ignored. Morpheus executes the plan deterministically and returns the results.
";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RuntimeError;
    use std::collections::VecDeque;

    fn step(id: &str, role: &str, task: &str, depends_on: &[&str]) -> PlanStep {
        PlanStep {
            id: id.to_string(),
            role: role.to_string(),
            task: task.to_string(),
            depends_on: depends_on.iter().map(|id| id.to_string()).collect(),
        }
    }

    fn plan(steps: Vec<PlanStep>, max_rounds: u8) -> TeamPlan {
        TeamPlan {
            goal: "ship the slice".to_string(),
            steps,
            max_rounds,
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

    struct FakeRunner {
        calls: Vec<(String, String)>,
        script: VecDeque<crate::Result<InProcessDispatchResult>>,
    }

    impl FakeRunner {
        fn new(script: Vec<crate::Result<InProcessDispatchResult>>) -> Self {
            Self {
                calls: Vec::new(),
                script: script.into(),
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
            self.script.pop_front().unwrap_or_else(|| {
                Ok(InProcessDispatchResult {
                    status: "ok".to_string(),
                    output: String::new(),
                    is_error: false,
                })
            })
        }
    }

    /// Cancels itself after the first dispatch, modelling a TUI/kill flag set
    /// while step 1 is running.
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
    fn validate_rejects_forward_dependencies() {
        let plan = plan(
            vec![
                step("s1", "implementer", "a", &["s2"]),
                step("s2", "reviewer", "b", &[]),
            ],
            1,
        );
        let error = validate_plan(&plan, |_| true).unwrap_err();
        assert!(error.contains("earlier steps"), "{error}");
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
        let plan = plan(
            vec![
                step("i1", "implementer", "first", &[]),
                step("r1", "reviewer", "review first", &["i1"]),
                step("i2", "implementer", "second", &["r1"]),
                step("r2", "reviewer", "review second", &["i2"]),
            ],
            1,
        );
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
        let plan = plan(
            vec![
                step("i1", "implementer", "first task", &[]),
                step("r1", "reviewer", "review first", &["i1"]),
                step("i2", "implementer", "second task", &["r1"]),
                step("r2", "reviewer", "review second", &["i2"]),
            ],
            1,
        );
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

        let plan = plan(
            vec![
                step("i1", "implementer", "a", &[]),
                step("r1", "reviewer", "b", &["i1"]),
                step("i2", "implementer", "c", &["r1"]),
                step("r2", "reviewer", "d", &["i2"]),
            ],
            1,
        );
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
    fn each_reviewer_gets_its_own_verdict_repair_budget() {
        let plan = plan(
            vec![
                step("s1", "implementer", "first", &[]),
                step("s2", "reviewer", "review first", &["s1"]),
                step("s3", "implementer", "second", &["s2"]),
                step("s4", "reviewer", "review second", &["s3"]),
            ],
            1,
        );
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
        assert!(PLAN_PROTOCOL_PROMPT.len() < 1536);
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
}
