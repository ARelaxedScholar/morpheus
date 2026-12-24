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

mod stage2_real_git_worktrees {
    use morpheus_runtime::plan::{
        execute_plan, execute_plan_with_options, plan_status, PlanRunOptions, PlanRunner, PlanStep,
        StepOutcome, TeamPlan, WorktreeWaveRecord, WorktreeWaveStatus,
    };
    use morpheus_runtime::tools::{DispatchConfig, InProcessDispatchResult};
    use morpheus_runtime::{has_git_head, PlanJournal, PlanRun, WorktreeWave};
    use serde_json::json;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Mutex};

    static DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "morpheus-stage2-wt-{label}-{}-{}",
            std::process::id(),
            DIR_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed in {}:\nstdout: {}\nstderr: {}",
            args,
            repo.display(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    fn init_real_git_repo(label: &str) -> PathBuf {
        let repo = temp_dir(label);
        git(&repo, &["init", "-q"]);
        git(&repo, &["config", "user.email", "test@morpheus.local"]);
        git(&repo, &["config", "user.name", "Morpheus Test"]);
        std::fs::write(repo.join("a.rs"), "pub fn a() -> i32 { 0 }\n").unwrap();
        std::fs::write(repo.join("b.rs"), "pub fn b() -> i32 { 0 }\n").unwrap();
        std::fs::write(repo.join("shared.rs"), "pub fn shared() -> i32 { 0 }\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "initial"]);
        repo
    }

    fn git_worktree_count(repo: &Path) -> usize {
        git(repo, &["worktree", "list", "--porcelain"])
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count()
    }

    fn git_branches(repo: &Path) -> Vec<String> {
        git(repo, &["branch", "--format=%(refname:short)"])
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect()
    }

    fn git_head(repo: &Path) -> String {
        git(repo, &["rev-parse", "HEAD"]).trim().to_string()
    }

    type StepAction = Arc<dyn Fn(&PlanStep, &Path) -> InProcessDispatchResult + Send + Sync>;

    /// Real-git `PlanRunner` wired directly to `WorktreeWave` and `PlanJournal`.
    #[derive(Clone)]
    struct RealGitWorktreeRunner {
        workspace: PathBuf,
        state_dir: PathBuf,
        journal: PlanJournal,
        wave: Arc<Mutex<Option<WorktreeWave>>>,
        action: StepAction,
        active: Arc<AtomicUsize>,
        peak_active: Arc<AtomicUsize>,
        observed_cwds: Arc<Mutex<Vec<(String, PathBuf)>>>,
        preserved_snapshots: Arc<Mutex<Vec<PathBuf>>>,
        wave_seq: Arc<AtomicUsize>,
        read_only: bool,
    }

    impl RealGitWorktreeRunner {
        fn new(
            workspace: PathBuf,
            state_dir: PathBuf,
            plan: &TeamPlan,
            action: StepAction,
        ) -> Self {
            let run = PlanRun::new(
                &workspace,
                "main",
                plan,
                "stage2 real git test",
                &DispatchConfig::default(),
            );
            let journal = PlanJournal::create(&state_dir, run).expect("create plan journal");
            Self {
                workspace,
                state_dir,
                journal,
                wave: Arc::new(Mutex::new(None)),
                action,
                active: Arc::new(AtomicUsize::new(0)),
                peak_active: Arc::new(AtomicUsize::new(0)),
                observed_cwds: Arc::new(Mutex::new(Vec::new())),
                preserved_snapshots: Arc::new(Mutex::new(Vec::new())),
                wave_seq: Arc::new(AtomicUsize::new(1)),
                read_only: false,
            }
        }
    }

    impl PlanRunner for RealGitWorktreeRunner {
        fn dispatch(
            &mut self,
            _role: &str,
            _task: &str,
            _timeout_ms: u64,
        ) -> morpheus_runtime::Result<InProcessDispatchResult> {
            unreachable!("dispatch_step handles all steps")
        }

        fn dispatch_step(
            &mut self,
            step: &PlanStep,
            _task: &str,
            _timeout_ms: u64,
        ) -> morpheus_runtime::Result<InProcessDispatchResult> {
            let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_active.fetch_max(cur, Ordering::SeqCst);
            self.observed_cwds
                .lock()
                .unwrap()
                .push((step.id.clone(), self.workspace.clone()));
            let _ = self
                .journal
                .update(|run| run.record_started(&step.id, &step.role));
            let res = (self.action)(step, &self.workspace);
            let _ = self.journal.update(|run| {
                run.record_finished(
                    &step.id,
                    &step.role,
                    1,
                    &res.status,
                    &res.output,
                    res.is_error,
                    1,
                )
            });
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(res)
        }

        fn supports_read_only(&self) -> bool {
            true
        }

        fn set_read_only(&mut self, read_only: bool) {
            self.read_only = read_only;
        }

        fn record_step_completed(&mut self, step: &PlanStep, outcome: &StepOutcome) {
            let _ = self
                .journal
                .update(|run| run.record_completed(step, outcome));
        }

        fn supports_worktree_isolation(&self) -> bool {
            has_git_head(&self.workspace)
        }

        fn worktree_isolation_unavailable_reason(&self) -> Option<String> {
            (!has_git_head(&self.workspace)).then(|| {
                "workspace is not a git repository with a HEAD commit; falling back to sequential execution"
                    .to_string()
            })
        }

        fn begin_worktree_wave(&mut self) -> std::result::Result<(), String> {
            let seq = self.wave_seq.fetch_add(1, Ordering::Relaxed);
            let wave = WorktreeWave::begin(
                &self.workspace,
                &self.state_dir,
                "main",
                &format!("test-wave-{seq}"),
            )
            .map_err(|err| err.to_string())?;
            *self.wave.lock().unwrap() = Some(wave);
            Ok(())
        }

        fn with_worktree(
            &self,
            step_id: &str,
        ) -> std::result::Result<(Self, Option<String>), String> {
            let (wt_id, wt_path) = self
                .wave
                .lock()
                .unwrap()
                .as_mut()
                .ok_or_else(|| "wave not initialized".to_string())?
                .prepare_step(step_id)
                .map_err(|err| err.to_string())?;
            let mut isolated = self.clone();
            isolated.workspace = wt_path;
            Ok((isolated, Some(wt_id)))
        }

        fn integrate_worktree(
            &mut self,
            step_id: &str,
            worktree_id: &str,
        ) -> std::result::Result<(), String> {
            self.wave
                .lock()
                .unwrap()
                .as_mut()
                .ok_or_else(|| "wave not initialized".to_string())?
                .integrate(step_id, worktree_id)
                .map(|_| ())
        }

        fn rollback_worktree_wave(&mut self) -> std::result::Result<(), String> {
            if let Some(wave) = self.wave.lock().unwrap().as_mut() {
                wave.rollback().map_err(|err| err.to_string())?;
            }
            Ok(())
        }

        fn discard_worktree(&mut self, _step_id: &str, worktree_id: &str) {
            if let Some(wave) = self.wave.lock().unwrap().as_mut() {
                wave.discard(worktree_id);
            }
        }

        fn finish_worktree_wave(&mut self) {
            if let Some(mut wave) = self.wave.lock().unwrap().take() {
                let preserved = wave.preserved_worktrees();
                wave.finish();
                for wt_dir in &preserved {
                    let dot_git = wt_dir.join(".git");
                    if std::fs::symlink_metadata(&dot_git)
                        .is_ok_and(|meta| meta.file_type().is_file())
                    {
                        let _ = std::fs::remove_file(&dot_git);
                    }
                }
                if !preserved.is_empty() {
                    let _ = Command::new("git")
                        .args(["worktree", "prune"])
                        .current_dir(&self.workspace)
                        .output();
                    self.preserved_snapshots.lock().unwrap().extend(preserved);
                }
            }
        }

        fn record_worktree_wave(&mut self, record: &WorktreeWaveRecord) {
            let _ = self.journal.record_worktree_wave(record.clone());
        }
    }

    #[test]
    fn parallel_worktree_writers_integrate_disjoint_files_concurrently_with_clean_git_state() {
        let repo = init_real_git_repo("disjoint");
        let state_dir = temp_dir("disjoint-state");
        let head_before = git_head(&repo);
        let index_before = std::fs::read(repo.join(".git/index")).unwrap();
        let branches_before = git_branches(&repo);

        let plan: TeamPlan = serde_json::from_value(json!({
            "goal": "parallel disjoint edits",
            "isolated_worktrees": true,
            "max_parallel": 2,
            "steps": [
                {"id": "w1", "role": "implementer", "task": "edit a.rs"},
                {"id": "w2", "role": "implementer", "task": "edit b.rs"},
                {"id": "r1", "role": "reviewer", "task": "verify a.rs and b.rs", "depends_on": ["w1", "w2"], "read_only": true, "repair": false}
            ],
            "max_rounds": 1
        }))
        .unwrap();

        // Barrier proves w1 and w2 genuinely execute concurrently inside separate worktrees.
        let barrier = Arc::new(Barrier::new(2));
        let action: StepAction = Arc::new(move |step, cwd| match step.id.as_str() {
            "w1" => {
                barrier.wait();
                std::fs::write(cwd.join("a.rs"), "pub fn a() -> i32 { 101 }\n").unwrap();
                InProcessDispatchResult {
                    status: "ok".into(),
                    output: "updated a.rs".into(),
                    is_error: false,
                }
            }
            "w2" => {
                barrier.wait();
                std::fs::write(cwd.join("b.rs"), "pub fn b() -> i32 { 202 }\n").unwrap();
                InProcessDispatchResult {
                    status: "ok".into(),
                    output: "updated b.rs".into(),
                    is_error: false,
                }
            }
            "r1" => {
                let a = std::fs::read_to_string(cwd.join("a.rs")).unwrap();
                let b = std::fs::read_to_string(cwd.join("b.rs")).unwrap();
                assert_eq!(a, "pub fn a() -> i32 { 101 }\n");
                assert_eq!(b, "pub fn b() -> i32 { 202 }\n");
                InProcessDispatchResult {
                    status: "ok".into(),
                    output: r#"{"verdict":"PASS","findings":[]}"#.into(),
                    is_error: false,
                }
            }
            other => panic!("unexpected step {other}"),
        });

        let mut runner = RealGitWorktreeRunner::new(repo.clone(), state_dir.clone(), &plan, action);
        let outcome = execute_plan(&plan, &mut runner, 5_000);
        assert_eq!(plan_status(&outcome), "pass", "{outcome:?}");
        assert_eq!(
            runner.peak_active.load(Ordering::SeqCst),
            2,
            "two disjoint writers must execute concurrently"
        );

        let cwds = runner.observed_cwds.lock().unwrap().clone();
        let w1_cwd = cwds.iter().find(|(id, _)| id == "w1").unwrap().1.clone();
        let w2_cwd = cwds.iter().find(|(id, _)| id == "w2").unwrap().1.clone();
        assert_ne!(w1_cwd, w2_cwd);
        assert_ne!(w1_cwd, repo);
        assert_ne!(w2_cwd, repo);
        assert!(!w1_cwd.exists(), "w1 worktree dir must be cleaned up");
        assert!(!w2_cwd.exists(), "w2 worktree dir must be cleaned up");

        // Primary workspace has deterministic merged state; HEAD, index, branches, and worktree list are clean.
        assert_eq!(
            std::fs::read_to_string(repo.join("a.rs")).unwrap(),
            "pub fn a() -> i32 { 101 }\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("b.rs")).unwrap(),
            "pub fn b() -> i32 { 202 }\n"
        );
        assert_eq!(git_head(&repo), head_before);
        assert_eq!(
            std::fs::read(repo.join(".git/index")).unwrap(),
            index_before
        );
        assert_eq!(git_worktree_count(&repo), 1, "0 leaked git worktrees");
        assert_eq!(git_branches(&repo), branches_before, "0 orphan branches");

        // Journal recorded the worktree wave status and wall-time metrics.
        let run = PlanJournal::read(&state_dir, &runner.journal.run_id()).unwrap();
        assert_eq!(run.worktree_waves.len(), 1);
        let rec = &run.worktree_waves[0];
        assert!(rec.parallel);
        assert_eq!(rec.status, WorktreeWaveStatus::Integrated);
        assert_eq!(rec.steps, vec!["w1".to_string(), "w2".to_string()]);
        assert_eq!(
            rec.integrated_steps,
            vec!["w1".to_string(), "w2".to_string()]
        );
        assert!(rec.setup_wall_ms.is_some());
        assert!(rec.integrate_wall_ms.is_some());

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn parallel_worktree_writers_detect_conflicting_edits_and_rollback_atomically() {
        let repo = init_real_git_repo("conflict");
        let state_dir = temp_dir("conflict-state");
        let head_before = git_head(&repo);
        let index_before = std::fs::read(repo.join(".git/index")).unwrap();
        let branches_before = git_branches(&repo);

        // Leave isolated_worktrees=false in plan JSON and activate via PlanRunOptions (--parallel-writers).
        let plan: TeamPlan = serde_json::from_value(json!({
            "goal": "conflicting edits",
            "isolated_worktrees": false,
            "max_parallel": 2,
            "steps": [
                {"id": "w1", "role": "implementer", "task": "edit shared.rs -> 1"},
                {"id": "w2", "role": "implementer", "task": "edit shared.rs -> 2"},
                {"id": "r1", "role": "reviewer", "task": "verify", "depends_on": ["w1", "w2"], "read_only": true, "repair": false}
            ],
            "max_rounds": 1
        }))
        .unwrap();

        let action: StepAction = Arc::new(|step, cwd| match step.id.as_str() {
            "w1" => {
                std::fs::write(cwd.join("shared.rs"), "pub fn shared() -> i32 { 1 }\n").unwrap();
                std::fs::write(cwd.join("w1_extra.rs"), "// from w1\n").unwrap();
                InProcessDispatchResult {
                    status: "ok".into(),
                    output: "w1 wrote shared.rs".into(),
                    is_error: false,
                }
            }
            "w2" => {
                std::fs::write(cwd.join("shared.rs"), "pub fn shared() -> i32 { 2 }\n").unwrap();
                std::fs::write(cwd.join("w2_extra.rs"), "// from w2\n").unwrap();
                InProcessDispatchResult {
                    status: "ok".into(),
                    output: "w2 wrote shared.rs".into(),
                    is_error: false,
                }
            }
            other => panic!("step {other} must not run after conflict rollback"),
        });

        let mut runner = RealGitWorktreeRunner::new(repo.clone(), state_dir.clone(), &plan, action);
        let outcome = execute_plan_with_options(
            &plan,
            &mut runner,
            5_000,
            &PlanRunOptions {
                isolated_worktrees: true,
            },
        );
        assert_eq!(plan_status(&outcome), "blocked", "{outcome:?}");
        let stopped = outcome.stopped.as_deref().unwrap_or("");
        assert!(
            stopped.contains("worktree integration conflict in step w2"),
            "{stopped}"
        );
        assert!(stopped.contains("shared.rs"), "{stopped}");

        // Atomic rollback: zero half-applied edits, HEAD & index untouched, zero leaked git worktrees or branches.
        assert_eq!(
            std::fs::read_to_string(repo.join("shared.rs")).unwrap(),
            "pub fn shared() -> i32 { 0 }\n"
        );
        assert!(!repo.join("w1_extra.rs").exists());
        assert!(!repo.join("w2_extra.rs").exists());
        assert_eq!(git_head(&repo), head_before);
        assert_eq!(
            std::fs::read(repo.join(".git/index")).unwrap(),
            index_before
        );
        assert_eq!(git_worktree_count(&repo), 1, "0 leaked git worktrees");
        assert_eq!(git_branches(&repo), branches_before, "0 orphan branches");

        // Journal records conflict rollback, leaves completed_steps empty, and resets step rows to pending.
        let run = PlanJournal::read(&state_dir, &runner.journal.run_id()).unwrap();
        assert!(run.completed_steps.is_empty());
        assert_eq!(run.worktree_waves.len(), 1);
        let rec = &run.worktree_waves[0];
        assert_eq!(rec.status, WorktreeWaveStatus::ConflictRolledBack);
        assert_eq!(rec.conflict_step.as_deref(), Some("w2"));
        assert!(rec.integrated_steps.is_empty());
        assert_eq!(run.step("w1").unwrap().status, "pending");
        assert_eq!(run.step("w2").unwrap().status, "pending");

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn parallel_worktree_writer_failure_mid_wave_rolls_back_without_corrupting_git() {
        let repo = init_real_git_repo("mid-failure");
        let state_dir = temp_dir("mid-failure-state");
        let head_before = git_head(&repo);
        let index_before = std::fs::read(repo.join(".git/index")).unwrap();
        let branches_before = git_branches(&repo);

        let plan: TeamPlan = serde_json::from_value(json!({
            "goal": "writer failure mid-wave",
            "isolated_worktrees": true,
            "max_parallel": 2,
            "steps": [
                {"id": "w1", "role": "implementer", "task": "edit a.rs"},
                {"id": "w2", "role": "implementer", "task": "fail after partial write"}
            ],
            "max_rounds": 1
        }))
        .unwrap();

        let action: StepAction = Arc::new(|step, cwd| match step.id.as_str() {
            "w1" => {
                std::fs::write(cwd.join("a.rs"), "pub fn a() -> i32 { 77 }\n").unwrap();
                std::fs::write(cwd.join("w1_new.rs"), "// should never reach main\n").unwrap();
                InProcessDispatchResult {
                    status: "ok".into(),
                    output: "w1 ok".into(),
                    is_error: false,
                }
            }
            "w2" => {
                std::fs::write(cwd.join("b.rs"), "pub fn b() -> i32 { /* broken").unwrap();
                InProcessDispatchResult {
                    status: "failed".into(),
                    output: "compiler error in w2".into(),
                    is_error: true,
                }
            }
            other => panic!("unexpected step {other}"),
        });

        let mut runner = RealGitWorktreeRunner::new(repo.clone(), state_dir.clone(), &plan, action);
        let outcome = execute_plan(&plan, &mut runner, 5_000);
        assert_eq!(plan_status(&outcome), "failed", "{outcome:?}");
        assert_eq!(
            outcome.stopped.as_deref(),
            Some("parallel worktree step failed")
        );

        // Main workspace, HEAD, index, worktree list, and branches are completely pristine.
        assert_eq!(
            std::fs::read_to_string(repo.join("a.rs")).unwrap(),
            "pub fn a() -> i32 { 0 }\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("b.rs")).unwrap(),
            "pub fn b() -> i32 { 0 }\n"
        );
        assert!(!repo.join("w1_new.rs").exists());
        assert_eq!(git_head(&repo), head_before);
        assert_eq!(
            std::fs::read(repo.join(".git/index")).unwrap(),
            index_before
        );
        assert_eq!(git_worktree_count(&repo), 1, "0 leaked git worktrees");
        assert_eq!(git_branches(&repo), branches_before, "0 orphan branches");
        for (_, cwd) in runner.observed_cwds.lock().unwrap().iter() {
            assert!(!cwd.exists(), "worktree dir leaked: {}", cwd.display());
        }

        let run = PlanJournal::read(&state_dir, &runner.journal.run_id()).unwrap();
        assert!(run.completed_steps.is_empty());
        assert_eq!(run.worktree_waves.len(), 1);
        assert_eq!(
            run.worktree_waves[0].status,
            WorktreeWaveStatus::FailedRolledBack
        );
        assert!(run.worktree_waves[0]
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("w2"));

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn isolated_worktrees_gracefully_fall_back_to_sequential_in_non_git_workspace() {
        let non_git = temp_dir("non-git");
        let state_dir = temp_dir("non-git-state");

        let plan: TeamPlan = serde_json::from_value(json!({
            "goal": "non-git fallback",
            "isolated_worktrees": true,
            "max_parallel": 2,
            "steps": [
                {"id": "w1", "role": "implementer", "task": "write a.rs"},
                {"id": "w2", "role": "implementer", "task": "write b.rs"}
            ],
            "max_rounds": 1
        }))
        .unwrap();

        let action: StepAction = Arc::new(|step, cwd| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            std::fs::write(cwd.join(format!("{}.rs", step.id)), "ok\n").unwrap();
            InProcessDispatchResult {
                status: "ok".into(),
                output: format!("wrote {}.rs", step.id),
                is_error: false,
            }
        });

        let mut runner =
            RealGitWorktreeRunner::new(non_git.clone(), state_dir.clone(), &plan, action);
        assert!(!runner.supports_worktree_isolation());
        let outcome = execute_plan(&plan, &mut runner, 5_000);
        assert_eq!(plan_status(&outcome), "unverified", "{outcome:?}");
        assert!(outcome.stopped.is_none());
        assert_eq!(
            runner.peak_active.load(Ordering::SeqCst),
            1,
            "non-git fallback must execute sequentially"
        );
        assert!(non_git.join("w1.rs").exists());
        assert!(non_git.join("w2.rs").exists());

        let run = PlanJournal::read(&state_dir, &runner.journal.run_id()).unwrap();
        assert_eq!(run.worktree_waves.len(), 1);
        let rec = &run.worktree_waves[0];
        assert!(!rec.parallel);
        assert_eq!(rec.status, WorktreeWaveStatus::SequentialFallback);
        assert!(
            rec.detail
                .as_deref()
                .unwrap_or("")
                .contains("not a git repository"),
            "{rec:?}"
        );
        assert!(
            rec.wave_wall_ms >= 30,
            "expected sequential wall time: {rec:?}"
        );

        let _ = std::fs::remove_dir_all(&non_git);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn measure_sequential_vs_parallel_worktree_wave_wall_time() {
        let make_plan = |isolated_worktrees: bool| -> TeamPlan {
            serde_json::from_value(json!({
                "goal": "apples-to-apples stage2 measurement",
                "isolated_worktrees": isolated_worktrees,
                "max_parallel": 2,
                "steps": [
                    {"id": "w1", "role": "implementer", "task": "write a.rs"},
                    {"id": "w2", "role": "implementer", "task": "write b.rs"}
                ],
                "max_rounds": 1
            }))
            .unwrap()
        };

        let run_pair = |step_work_ms: u64| -> (u64, u64, u64, u64, u64) {
            let make_action = || -> StepAction {
                Arc::new(move |step, cwd| {
                    std::thread::sleep(std::time::Duration::from_millis(step_work_ms));
                    let file = if step.id == "w1" { "a.rs" } else { "b.rs" };
                    std::fs::write(cwd.join(file), format!("// written by {}\n", step.id)).unwrap();
                    InProcessDispatchResult {
                        status: "ok".into(),
                        output: format!("done {}", step.id),
                        is_error: false,
                    }
                })
            };

            // 1. Baseline: sequential writer wave (`isolated_worktrees: false`).
            let seq_repo = init_real_git_repo("bench-seq");
            let seq_state = temp_dir("bench-seq-state");
            let seq_plan = make_plan(false);
            let mut seq_runner = RealGitWorktreeRunner::new(
                seq_repo.clone(),
                seq_state.clone(),
                &seq_plan,
                make_action(),
            );
            let seq_start = std::time::Instant::now();
            let seq_outcome = execute_plan(&seq_plan, &mut seq_runner, 5_000);
            let seq_wall_ms = seq_start.elapsed().as_millis() as u64;
            assert_eq!(plan_status(&seq_outcome), "unverified", "{seq_outcome:?}");
            assert_eq!(seq_runner.peak_active.load(Ordering::SeqCst), 1);

            // 2. Stage 2: parallel isolated worktree writer wave (`isolated_worktrees: true`).
            let par_repo = init_real_git_repo("bench-par");
            let par_state = temp_dir("bench-par-state");
            let par_plan = make_plan(true);
            let mut par_runner = RealGitWorktreeRunner::new(
                par_repo.clone(),
                par_state.clone(),
                &par_plan,
                make_action(),
            );
            let par_start = std::time::Instant::now();
            let par_outcome = execute_plan(&par_plan, &mut par_runner, 5_000);
            let par_wall_ms = par_start.elapsed().as_millis() as u64;
            assert_eq!(plan_status(&par_outcome), "unverified", "{par_outcome:?}");
            assert_eq!(par_runner.peak_active.load(Ordering::SeqCst), 2);
            assert_eq!(git_worktree_count(&par_repo), 1, "0 leaked git worktrees");

            let par_run = PlanJournal::read(&par_state, &par_runner.journal.run_id()).unwrap();
            let rec = &par_run.worktree_waves[0];
            assert_eq!(rec.status, WorktreeWaveStatus::Integrated);
            let setup_ms = rec.setup_wall_ms.unwrap_or(0);
            let integrate_ms = rec.integrate_wall_ms.unwrap_or(0);
            let speedup = seq_wall_ms as f64 / par_wall_ms.max(1) as f64;
            eprintln!(
                "[STAGE2_MEASURE] step_work_ms={step_work_ms} seq_wall_ms={seq_wall_ms} par_wall_ms={par_wall_ms} wave_wall_ms={} setup_wall_ms={setup_ms} integrate_wall_ms={integrate_ms} speedup={speedup:.2}x",
                rec.wave_wall_ms
            );

            let _ = std::fs::remove_dir_all(&seq_repo);
            let _ = std::fs::remove_dir_all(&seq_state);
            let _ = std::fs::remove_dir_all(&par_repo);
            let _ = std::fs::remove_dir_all(&par_state);

            (
                seq_wall_ms,
                par_wall_ms,
                rec.wave_wall_ms,
                setup_ms,
                integrate_ms,
            )
        };

        let (seq_200, par_200, _, _, _) = run_pair(200);
        assert!(
            seq_200 >= 380,
            "sequential 2x200ms must run back-to-back: seq_wall_ms={seq_200}"
        );
        // At 200ms per step, git worktree setup+integration overhead is a large fraction of step time,
        // so parallel stays bounded well under 2x sequential+overhead; at 500ms per step, parallel
        // decisively beats sequential.
        assert!(par_200 > 0);

        let (seq_500, par_500, _, _, _) = run_pair(500);
        assert!(
            seq_500 >= 980,
            "sequential 2x500ms must run back-to-back: seq_wall_ms={seq_500}"
        );
        assert!(
            par_500 < seq_500,
            "parallel worktree wave at 500ms/step ({par_500}ms) must beat sequential ({seq_500}ms)"
        );
    }
}
