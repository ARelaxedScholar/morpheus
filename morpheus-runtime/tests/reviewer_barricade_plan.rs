//! Harness-level simulation of reviewer dispatch through the artifact barricade.
//!
//! The runner below behaves like a real child reviewer: every reviewer reply
//! goes through `barricade::evaluate_artifact` with the production
//! `reviewer_verdict` schema. A refused reply comes back exactly as a child
//! reports it (`status="refused"`, `is_error=true`), so these tests exercise the
//! same recovery path a subprocess dispatch uses.

use morpheus_runtime::barricade;
use morpheus_runtime::plan::{
    execute_plan, plan_has_error, plan_status, PlanOutcome, PlanRunner, StepOutcome, TeamPlan,
    MAX_VERDICT_REPAIRS,
};
use morpheus_runtime::tools::InProcessDispatchResult;
use serde_json::json;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct RunnerState {
    reviewer_replies: VecDeque<String>,
    calls: Vec<(String, String)>,
    read_only_flags: Vec<bool>,
}

/// A reviewer dispatches through the real barricade; an implementer succeeds.
#[derive(Clone, Default)]
struct BarricadeRunner {
    state: Arc<Mutex<RunnerState>>,
    read_only: bool,
    read_only_support: bool,
}

impl BarricadeRunner {
    fn with_replies(replies: &[&str]) -> Self {
        let runner = Self::default();
        runner
            .state
            .lock()
            .unwrap()
            .reviewer_replies
            .extend(replies.iter().map(|reply| reply.to_string()));
        runner
    }

    fn read_only_runner(replies: &[&str]) -> Self {
        Self {
            read_only_support: true,
            ..Self::with_replies(replies)
        }
    }

    fn calls(&self) -> Vec<(String, String)> {
        self.state.lock().unwrap().calls.clone()
    }

    fn reviewer_dispatches(&self) -> usize {
        self.calls()
            .iter()
            .filter(|(role, _)| role == "reviewer")
            .count()
    }

    fn implementer_dispatches(&self) -> usize {
        self.calls()
            .iter()
            .filter(|(role, _)| role == "implementer")
            .count()
    }

    fn reviewer_read_only_flags(&self) -> Vec<bool> {
        let state = self.state.lock().unwrap();
        state
            .calls
            .iter()
            .zip(state.read_only_flags.iter())
            .filter(|((role, _), _)| role == "reviewer")
            .map(|(_, flag)| *flag)
            .collect()
    }
}

impl PlanRunner for BarricadeRunner {
    fn dispatch(
        &mut self,
        role: &str,
        task: &str,
        _timeout_ms: u64,
    ) -> morpheus_runtime::Result<InProcessDispatchResult> {
        let mut state = self.state.lock().unwrap();
        state.calls.push((role.to_string(), task.to_string()));
        state.read_only_flags.push(self.read_only);
        if role != "reviewer" {
            return Ok(InProcessDispatchResult {
                status: "ok".to_string(),
                output: "implemented".to_string(),
                is_error: false,
            });
        }
        let raw = state
            .reviewer_replies
            .pop_front()
            .unwrap_or_else(|| "no verdict".to_string());
        match barricade::evaluate_artifact(&raw, Some("reviewer_verdict"), true) {
            Ok(outcome) => Ok(InProcessDispatchResult {
                status: "ok".to_string(),
                output: serde_json::to_string(&outcome.value.expect("canonical verdict"))
                    .expect("serialize verdict"),
                is_error: false,
            }),
            Err(error) => Ok(InProcessDispatchResult {
                status: "refused".to_string(),
                output: error.to_string(),
                is_error: true,
            }),
        }
    }

    fn supports_read_only(&self) -> bool {
        self.read_only_support
    }

    fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }
}

fn plan_with_steps(steps: Vec<serde_json::Value>) -> TeamPlan {
    serde_json::from_value(json!({
        "goal": "verify the slice",
        "steps": steps,
        "max_rounds": 1
    }))
    .expect("valid plan")
}

fn implementer() -> serde_json::Value {
    json!({"id": "i1", "role": "implementer", "task": "implement"})
}

fn reviewer(id: &str, depends_on: &str) -> serde_json::Value {
    json!({"id": id, "role": "reviewer", "task": "review", "depends_on": [depends_on]})
}

fn reader(id: &str, depends_on: &str) -> serde_json::Value {
    json!({
        "id": id,
        "role": "reviewer",
        "task": "review",
        "depends_on": [depends_on],
        "read_only": true
    })
}

fn verdict_of(outcome: &PlanOutcome) -> Option<&str> {
    outcome
        .verdict
        .as_ref()
        .map(|verdict| verdict.verdict.as_str())
}

fn reviewer_step(outcome: &PlanOutcome) -> &StepOutcome {
    outcome
        .steps
        .iter()
        .find(|step| step.role == "reviewer")
        .expect("reviewer step")
}

/// (a) Prose around exactly one verdict object is transport decoration.
#[test]
fn prose_wrapped_json_verdict_passes_and_returns_canonical_json() {
    let plan = plan_with_steps(vec![implementer(), reviewer("r1", "i1")]);
    let mut runner = BarricadeRunner::with_replies(&[
        "Here is my verdict:\n```json\n{\"verdict\":\"PASS\",\"findings\":[]}\n```\nThanks!",
    ]);
    let outcome = execute_plan(&plan, &mut runner, 1_000);
    assert_eq!(plan_status(&outcome), "pass", "{outcome:?}");
    assert_eq!(verdict_of(&outcome), Some("PASS"));
    assert_eq!(outcome.repairs, 0);
    assert_eq!(runner.reviewer_dispatches(), 1);
    let value: serde_json::Value =
        serde_json::from_str(&reviewer_step(&outcome).output).expect("canonical JSON");
    assert_eq!(value, json!({"verdict": "PASS", "findings": []}));
}

/// (b) Missing `findings` on PASS and missing `repro` on a finding are valid.
#[test]
fn pass_without_findings_and_findings_without_repro_pass_cleanly() {
    let plan = plan_with_steps(vec![implementer(), reviewer("r1", "i1")]);
    let mut runner = BarricadeRunner::with_replies(&[r#"{"verdict":"PASS"}"#]);
    let outcome = execute_plan(&plan, &mut runner, 1_000);
    assert_eq!(plan_status(&outcome), "pass", "{outcome:?}");
    assert_eq!(outcome.repairs, 0);
    assert!(outcome
        .verdict
        .as_ref()
        .is_some_and(|verdict| verdict.findings.is_empty()));

    let plan = plan_with_steps(vec![implementer(), reviewer("r1", "i1")]);
    let mut runner = BarricadeRunner::with_replies(&[
        r#"{"verdict":"PASS","findings":[{"file":"src/lib.rs","line":"7","severity":"low","invariant":"bounded"}]}"#,
    ]);
    let outcome = execute_plan(&plan, &mut runner, 1_000);
    assert_eq!(plan_status(&outcome), "pass", "{outcome:?}");
    assert_eq!(outcome.repairs, 0);
    let finding = &outcome.verdict.as_ref().expect("verdict").findings[0];
    assert_eq!(finding.line, 7);
    assert_eq!(finding.repro, "");
}

/// (c) Pure prose is refused, repaired automatically, and the retry passes.
#[test]
fn pure_prose_triggers_verdict_repair_and_then_passes() {
    let plan = plan_with_steps(vec![implementer(), reviewer("r1", "i1")]);
    let mut runner = BarricadeRunner::with_replies(&[
        "Looks good to me.",
        r#"{"verdict":"PASS","findings":[]}"#,
    ]);
    let outcome = execute_plan(&plan, &mut runner, 1_000);
    assert_eq!(plan_status(&outcome), "pass", "{outcome:?}");
    assert_eq!(verdict_of(&outcome), Some("PASS"));
    assert_eq!(outcome.repairs, 1);
    assert_eq!(runner.reviewer_dispatches(), 2);
    assert_eq!(
        runner.implementer_dispatches(),
        1,
        "a verdict repair must not re-run the implementer"
    );
    assert!(!plan_has_error(&outcome), "{outcome:?}");
    // The refused attempt is kept as evidence, and the repaired PASS is last.
    assert_eq!(outcome.steps.len(), 3, "{:?}", outcome.steps);
    assert!(outcome.steps[1].is_error);
    assert!(!outcome.steps[2].is_error);

    // The repair task names the exact refusal.
    let calls = runner.calls();
    let repair_task = &calls.last().expect("repair dispatch").1;
    assert!(
        repair_task.contains("[REVIEWER BARRICADE REFUSAL]"),
        "{repair_task}"
    );
    assert!(
        repair_task.contains("artifact contains raw prose outside JSON"),
        "{repair_task}"
    );
}

/// (d) Persistent invalid output fails after the bounded repair budget.
#[test]
fn persistent_invalid_output_fails_after_the_repair_budget() {
    let plan = plan_with_steps(vec![implementer(), reviewer("r1", "i1")]);
    let mut runner = BarricadeRunner::with_replies(&["prose", "prose", "prose"]);
    let outcome = execute_plan(&plan, &mut runner, 1_000);
    assert_eq!(outcome.repairs, MAX_VERDICT_REPAIRS);
    assert_eq!(runner.reviewer_dispatches(), 3);
    assert_eq!(plan_status(&outcome), "failed", "{outcome:?}");
    assert!(outcome.verdict.is_none());
    let stopped = outcome.stopped.as_deref().unwrap_or_default();
    assert!(
        stopped.contains("artifact contains raw prose outside JSON"),
        "{stopped}"
    );
}

/// (e) Ambiguous/conflicting verdicts are refused and cannot be repaired.
#[test]
fn conflicting_verdicts_are_refused() {
    let plan = plan_with_steps(vec![implementer(), reviewer("r1", "i1")]);
    let conflicting =
        "Two readings:\n{\"verdict\":\"PASS\"}\n{\"verdict\":\"NEEDS_FIX\",\"findings\":[]}";
    let mut runner = BarricadeRunner::with_replies(&[conflicting, conflicting, conflicting]);
    let outcome = execute_plan(&plan, &mut runner, 1_000);
    assert_eq!(outcome.repairs, MAX_VERDICT_REPAIRS);
    assert_eq!(plan_status(&outcome), "failed", "{outcome:?}");
    let stopped = outcome.stopped.as_deref().unwrap_or_default();
    assert!(stopped.contains("ambiguous reviewer verdict"), "{stopped}");
}

/// (f) A malformed verdict beside a valid PASS poisons the whole artifact.
#[test]
fn a_pass_beside_an_invalid_verdict_is_refused_and_cannot_be_repaired() {
    for raw in [
        r#"{"verdict":"PASS"} {"verdict":"NEEDS_FIX","findings":[{"file":"","severity":"high","invariant":"x"}]}"#,
        r#"{"verdict":"PASS"} {"verdict":"MAYBE"}"#,
    ] {
        let error = match barricade::evaluate_artifact(raw, Some("reviewer_verdict"), true) {
            Ok(_) => panic!("accepted a PASS beside an invalid verdict: {raw}"),
            Err(error) => error,
        };
        assert_eq!(
            error.refusal_reason(),
            Some(morpheus_core::RefusalReason::MalformedBarricadeArtifact),
            "{raw}: {error}"
        );

        let plan = plan_with_steps(vec![implementer(), reviewer("r1", "i1")]);
        let mut runner = BarricadeRunner::with_replies(&[raw, raw, raw]);
        let outcome = execute_plan(&plan, &mut runner, 1_000);
        assert_eq!(outcome.repairs, MAX_VERDICT_REPAIRS, "{raw}: {outcome:?}");
        assert_eq!(plan_status(&outcome), "failed", "{raw}: {outcome:?}");
        assert!(outcome.verdict.is_none(), "{raw}: {outcome:?}");
        assert_eq!(
            runner.reviewer_dispatches(),
            MAX_VERDICT_REPAIRS as usize + 1,
            "every refused attempt is followed by a bounded repair: {raw}"
        );
    }
}

/// A read-only reviewer gets the same verdict-format recovery and still runs
/// under the read-only flag.
#[test]
fn a_read_only_reviewer_recovers_its_verdict_without_writing() {
    let plan = plan_with_steps(vec![implementer(), reader("r1", "i1")]);
    let mut runner =
        BarricadeRunner::read_only_runner(&["prose", r#"{"verdict":"PASS","findings":[]}"#]);
    let outcome = execute_plan(&plan, &mut runner, 1_000);
    assert_eq!(plan_status(&outcome), "pass", "{outcome:?}");
    assert_eq!(outcome.repairs, 1);
    assert_eq!(runner.reviewer_dispatches(), 2);
    assert_eq!(
        runner.reviewer_read_only_flags(),
        vec![true, true],
        "every reader dispatch, including the repair, must be read-only"
    );
}

/// A parallel read-only wave recovers per reader and records each verdict.
#[test]
fn parallel_readers_recover_refused_verdicts() {
    let plan = plan_with_steps(vec![implementer(), reader("r1", "i1"), reader("r2", "i1")]);
    let mut runner = BarricadeRunner::read_only_runner(&[
        "prose",
        "prose",
        r#"{"verdict":"PASS","findings":[]}"#,
        r#"{"verdict":"PASS","findings":[]}"#,
    ]);
    let outcome = execute_plan(&plan, &mut runner, 1_000);
    assert_eq!(plan_status(&outcome), "pass", "{outcome:?}");
    assert_eq!(outcome.repairs, 2);
    assert_eq!(runner.reviewer_dispatches(), 4);
    assert_eq!(runner.reviewer_read_only_flags(), vec![true; 4]);
    assert_eq!(verdict_of(&outcome), Some("PASS"));
    assert!(!plan_has_error(&outcome), "{outcome:?}");
}
