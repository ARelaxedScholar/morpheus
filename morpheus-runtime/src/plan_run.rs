//! Durable orchestration runs.
//!
//! A plan step runs in an isolated child process, but the **plan run** is not
//! bounded by that process. This module persists the plan, per-step
//! status, attempts, completed outcomes and the final result under the profile
//! store, so a timeout, terminal close, or process restart can be resumed with
//! `morpheus plan resume <id>` (or `/plan resume` in the TUI) instead of
//! re-planning or repeating work.
//!
//! The store is deliberately plain JSON on disk, not a daemon or event-sourced
//! service. Writes are atomic (temp file + rename), so a crash leaves either
//! the previous snapshot or the new one.

use crate::adapters::PermissionPosture;
use crate::error::{Result, RuntimeError};
use crate::plan::{plan_status, PlanOutcome, PlanStep, StepOutcome, TeamPlan};
use crate::sessions::{inherited_session_root, SessionLineageRecord};
use crate::tools::{DispatchConfig, DispatchTarget};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Bump when the on-disk shape changes incompatibly.
pub const PLAN_RUN_VERSION: u32 = 1;

/// Stable workspace key used by the journal and the resume lookup.
pub fn normalize_workspace(workspace: &Path) -> String {
    std::fs::canonicalize(workspace)
        .unwrap_or_else(|_| workspace.to_path_buf())
        .display()
        .to_string()
}

/// One attempt's output kept in the durable record. Larger output remains in
/// the step result; this is for the "what happened last time" view.
const MAX_ATTEMPT_OUTPUT_BYTES: usize = 64 * 1024;
/// Keep only the newest few attempts per step.
const MAX_STEP_ATTEMPTS: usize = 6;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanRunTarget {
    pub harness: String,
    pub model: String,
    #[serde(default)]
    pub provider: Option<String>,
}

impl From<&DispatchTarget> for PlanRunTarget {
    fn from(target: &DispatchTarget) -> Self {
        Self {
            harness: target.harness.clone(),
            model: target.model.clone(),
            provider: target.provider.clone(),
        }
    }
}

impl From<&PlanRunTarget> for DispatchTarget {
    fn from(target: &PlanRunTarget) -> Self {
        Self {
            harness: target.harness.clone(),
            model: target.model.clone(),
            provider: target.provider.clone(),
        }
    }
}

/// Serializable subset of [`DispatchConfig`]. Observers and mailboxes are
/// intentionally not persisted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanRunRoster {
    pub implementer: Option<PlanRunTarget>,
    pub reviewer: Option<PlanRunTarget>,
    pub tab: String,
    pub permission: String,
    pub timeout_ms: u64,
    pub read_only: bool,
}

impl PlanRunRoster {
    pub fn from_dispatch(config: &DispatchConfig) -> Self {
        Self {
            implementer: config.implementer.as_ref().map(PlanRunTarget::from),
            reviewer: config.reviewer.as_ref().map(PlanRunTarget::from),
            tab: config.tab.clone(),
            permission: config
                .permission
                .map(PermissionPosture::label)
                .unwrap_or("ask")
                .to_string(),
            timeout_ms: config.timeout_ms,
            read_only: config.read_only,
        }
    }

    pub fn to_dispatch(&self) -> DispatchConfig {
        DispatchConfig {
            implementer: self.implementer.as_ref().map(DispatchTarget::from),
            reviewer: self.reviewer.as_ref().map(DispatchTarget::from),
            tab: self.tab.clone(),
            permission: PermissionPosture::parse(&self.permission),
            timeout_ms: self.timeout_ms,
            read_only: self.read_only,
            binary: None,
            monitor: None,
            steers: None,
        }
    }
}

/// Explicit orchestration lifecycle state machine (Master Plan §4.1).
///
/// Every state has a defined meaning, entry/exit condition, and visible label.
/// Invalid transitions are rejected deterministically by [`Self::can_transition_to`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum OrchestrationPhase {
    Planning,
    Validating,
    Repairing,
    AwaitingApproval,
    #[default]
    Executing,
    Reviewing,
    Synthesizing,
    Completed,
    Blocked,
    Cancelled,
    Failed,
}

impl OrchestrationPhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Planning => "planning",
            Self::Validating => "validating",
            Self::Repairing => "repairing",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Executing => "executing",
            Self::Reviewing => "reviewing",
            Self::Synthesizing => "synthesizing",
            Self::Completed => "completed",
            Self::Blocked => "blocked",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Failed)
    }

    pub fn can_transition_to(self, next: Self) -> bool {
        if self == next {
            return true;
        }
        match self {
            Self::Planning => matches!(
                next,
                Self::Validating | Self::Blocked | Self::Cancelled | Self::Failed
            ),
            Self::Validating => matches!(
                next,
                Self::Repairing
                    | Self::AwaitingApproval
                    | Self::Executing
                    | Self::Blocked
                    | Self::Cancelled
                    | Self::Failed
            ),
            Self::Repairing => matches!(
                next,
                Self::Validating | Self::Blocked | Self::Cancelled | Self::Failed
            ),
            Self::AwaitingApproval => matches!(
                next,
                Self::Executing | Self::Planning | Self::Cancelled | Self::Blocked
            ),
            Self::Executing => matches!(
                next,
                Self::Reviewing
                    | Self::Synthesizing
                    | Self::Completed
                    | Self::Blocked
                    | Self::Cancelled
                    | Self::Failed
            ),
            Self::Reviewing => matches!(
                next,
                Self::Executing
                    | Self::Synthesizing
                    | Self::Completed
                    | Self::Blocked
                    | Self::Cancelled
                    | Self::Failed
            ),
            Self::Synthesizing => {
                matches!(next, Self::Completed | Self::Cancelled | Self::Failed)
            }
            Self::Blocked => matches!(
                next,
                Self::Planning
                    | Self::Validating
                    | Self::Executing
                    | Self::Cancelled
                    | Self::Failed
            ),
            // Terminal states may only re-enter Executing/Reviewing on explicit resume/retry.
            Self::Cancelled | Self::Failed => matches!(next, Self::Executing | Self::Planning),
            Self::Completed => false,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PlanRunStatus {
    /// Started and not yet finished. A stale `Running` row is resumable.
    #[default]
    Running,
    /// A bounded child was interrupted; the run can continue.
    Interrupted,
    /// Every step finished with a passing plan status.
    Completed,
    /// A step failed or the plan was blocked. Still resumable.
    Failed,
    /// The operator cancelled it. Still resumable if the operator changes mind.
    Cancelled,
}

impl PlanRunStatus {
    pub fn is_resumable(self) -> bool {
        !matches!(self, Self::Completed)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Interrupted => "interrupted",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanAttempt {
    pub started_at_unix_ms: u64,
    pub duration_ms: u64,
    pub status: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanRunStep {
    pub id: String,
    pub role: String,
    /// Last observed status (`pending`, `running`, the child status, or
    /// `completed`).
    pub status: String,
    pub attempts: Vec<PlanAttempt>,
}

impl PlanRunStep {
    fn new(step: &PlanStep) -> Self {
        Self {
            id: step.id.clone(),
            role: step.role.clone(),
            status: "pending".to_string(),
            attempts: Vec::new(),
        }
    }
}

/// A durable plan run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlanRun {
    pub version: u32,
    pub id: String,
    pub created_at_unix_ms: u64,
    pub updated_at_unix_ms: u64,
    pub workspace: String,
    pub tab: String,
    /// Absent for primary tabs and older journals. The run's tab is then the root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_conversation_id: Option<String>,
    pub original_prompt: String,
    pub plan: TeamPlan,
    pub roster: PlanRunRoster,
    pub status: PlanRunStatus,
    /// Explicit orchestration lifecycle phase (Master Plan §4.1).
    #[serde(default)]
    pub phase: OrchestrationPhase,
    pub steps: Vec<PlanRunStep>,
    /// Successful step outcomes a resumed execution may skip.
    #[serde(default)]
    pub completed_steps: Vec<StepOutcome>,
    /// Latest complete plan outcome, when one was reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<PlanOutcome>,
}

impl PlanRun {
    pub fn new(
        workspace: &Path,
        tab: &str,
        plan: &TeamPlan,
        original_prompt: &str,
        config: &DispatchConfig,
    ) -> Self {
        let now = crate::now_unix_ms();
        let digest = crate::sha256_hex(
            format!(
                "{}:{}:{}:{}",
                now,
                workspace.display(),
                plan.goal,
                original_prompt
            )
            .as_bytes(),
        );
        let id = format!("plan-{now}-{}", &digest[..8]);
        Self {
            version: PLAN_RUN_VERSION,
            id,
            created_at_unix_ms: now,
            updated_at_unix_ms: now,
            workspace: normalize_workspace(workspace),
            tab: tab.to_string(),
            root_conversation_id: None,
            original_prompt: original_prompt.to_string(),
            plan: plan.clone(),
            roster: PlanRunRoster::from_dispatch(config),
            status: PlanRunStatus::Running,
            phase: OrchestrationPhase::Executing,
            steps: plan.steps.iter().map(PlanRunStep::new).collect(),
            completed_steps: Vec::new(),
            outcome: None,
        }
    }

    /// Resolve once, before saving, so resumed plans keep their original root.
    pub fn with_session_root(mut self, state_dir: &Path, host: &str) -> Self {
        self.root_conversation_id = inherited_session_root(state_dir, host, &self.tab);
        self
    }

    fn touch(&mut self) {
        self.updated_at_unix_ms = crate::now_unix_ms();
    }

    pub fn goal(&self) -> &str {
        &self.plan.goal
    }

    pub fn step(&self, id: &str) -> Option<&PlanRunStep> {
        self.steps.iter().find(|step| step.id == id)
    }

    pub fn completed_outcome(&self, id: &str) -> Option<StepOutcome> {
        self.completed_steps
            .iter()
            .find(|step| step.id == id)
            .cloned()
    }

    pub fn transition_phase(&mut self, next: OrchestrationPhase) -> Result<()> {
        if !self.phase.can_transition_to(next) {
            return Err(RuntimeError::InvalidProfile(format!(
                "invalid orchestration phase transition: {} -> {}",
                self.phase.label(),
                next.label()
            )));
        }
        self.phase = next;
        self.touch();
        Ok(())
    }

    pub fn record_started(&mut self, id: &str, role: &str) {
        if let Some(step) = self.steps.iter_mut().find(|step| step.id == id) {
            step.status = "running".to_string();
        } else {
            self.steps.push(PlanRunStep {
                id: id.to_string(),
                role: role.to_string(),
                status: "running".to_string(),
                attempts: Vec::new(),
            });
        }
        self.status = PlanRunStatus::Running;
        self.phase = if role == "reviewer" {
            OrchestrationPhase::Reviewing
        } else {
            OrchestrationPhase::Executing
        };
        self.touch();
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_finished(
        &mut self,
        id: &str,
        role: &str,
        started_at_unix_ms: u64,
        status: &str,
        output: &str,
        is_error: bool,
        duration_ms: u64,
    ) {
        let step = if let Some(step) = self.steps.iter_mut().find(|step| step.id == id) {
            step
        } else {
            self.steps.push(PlanRunStep {
                id: id.to_string(),
                role: role.to_string(),
                status: "pending".to_string(),
                attempts: Vec::new(),
            });
            self.steps.last_mut().expect("just pushed")
        };
        step.status = status.to_string();
        step.attempts.push(PlanAttempt {
            started_at_unix_ms,
            duration_ms,
            status: status.to_string(),
            is_error,
            output: truncate_attempt_output(output),
        });
        if step.attempts.len() > MAX_STEP_ATTEMPTS {
            let drop = step.attempts.len() - MAX_STEP_ATTEMPTS;
            step.attempts.drain(..drop);
        }
        self.touch();
    }

    /// Mark a step as safely complete for resume purposes. Callers only do
    /// this for non-reviewer success or a reviewer PASS; a NEEDS_FIX reviewer
    /// must be re-run on resume.
    pub fn record_completed(&mut self, step: &PlanStep, outcome: &StepOutcome) {
        self.completed_steps.retain(|done| done.id != outcome.id);
        self.completed_steps.push(outcome.clone());
        if let Some(run_step) = self.steps.iter_mut().find(|run| run.id == step.id) {
            run_step.status = "completed".to_string();
        }
        self.touch();
    }

    pub fn finish(&mut self, outcome: &PlanOutcome, cancelled: bool) {
        self.outcome = Some(outcome.clone());
        self.status = if cancelled {
            PlanRunStatus::Cancelled
        } else if matches!(plan_status(outcome), "pass" | "unverified") {
            // Every step executed. `unverified` is an honest outcome label
            // (no reviewer ran), not an interrupted run to resume.
            PlanRunStatus::Completed
        } else {
            PlanRunStatus::Failed
        };
        self.phase = match self.status {
            PlanRunStatus::Completed => OrchestrationPhase::Completed,
            PlanRunStatus::Cancelled => OrchestrationPhase::Cancelled,
            PlanRunStatus::Failed => OrchestrationPhase::Failed,
            PlanRunStatus::Running | PlanRunStatus::Interrupted => OrchestrationPhase::Blocked,
        };
        self.touch();
    }

    pub fn mark_interrupted(&mut self) {
        if self.status == PlanRunStatus::Running {
            self.status = PlanRunStatus::Interrupted;
        }
        self.touch();
    }

    /// Reset `step_id` and any step that transitively depends on it (via
    /// `depends_on` or `repairs`) so the run can be resumed and those steps
    /// re-executed. Earlier independent completed steps stay cached.
    pub fn reset_step_for_retry(&mut self, step_id: &str) -> Result<Vec<String>> {
        if !self.plan.steps.iter().any(|step| step.id == step_id) {
            return Err(RuntimeError::InvalidProfile(format!(
                "step {step_id:?} not found in plan run {}",
                self.id
            )));
        }
        let mut reset: std::collections::HashSet<String> = std::collections::HashSet::new();
        reset.insert(step_id.to_string());
        loop {
            let mut added = false;
            for step in &self.plan.steps {
                if reset.contains(&step.id) {
                    continue;
                }
                let depends = step.depends_on.iter().any(|dep| reset.contains(dep))
                    || step
                        .repairs
                        .as_deref()
                        .is_some_and(|target| reset.contains(target));
                if depends {
                    reset.insert(step.id.clone());
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
        self.completed_steps
            .retain(|done| !reset.contains(&done.id));
        for run_step in &mut self.steps {
            if reset.contains(&run_step.id) {
                run_step.status = "pending".to_string();
            }
        }
        self.outcome = None;
        self.status = PlanRunStatus::Interrupted;
        self.touch();
        let ordered: Vec<String> = self
            .plan
            .steps
            .iter()
            .filter(|step| reset.contains(&step.id))
            .map(|step| step.id.clone())
            .collect();
        Ok(ordered)
    }

    pub fn summary(&self) -> PlanRunSummary {
        PlanRunSummary {
            id: self.id.clone(),
            goal: self.plan.goal.clone(),
            workspace: self.workspace.clone(),
            status: self.status,
            updated_at_unix_ms: self.updated_at_unix_ms,
            steps: self.steps.len(),
            completed: self.completed_steps.len(),
            attempts: self.steps.iter().map(|step| step.attempts.len()).sum(),
        }
    }

    fn validate_id(id: &str) -> Result<()> {
        if id.is_empty()
            || !id
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        {
            return Err(RuntimeError::InvalidProfile(format!(
                "invalid plan run id {id:?}"
            )));
        }
        Ok(())
    }
}

/// Small, cheap row for `morpheus plan list` and the TUI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanRunSummary {
    pub id: String,
    pub goal: String,
    pub workspace: String,
    pub status: PlanRunStatus,
    pub updated_at_unix_ms: u64,
    pub steps: usize,
    pub completed: usize,
    pub attempts: usize,
}

/// A loaded run plus its on-disk path. Cloneable so a background runner and
/// the TUI can both observe it.
#[derive(Clone)]
pub struct PlanJournal {
    path: PathBuf,
    run: Arc<Mutex<PlanRun>>,
}

impl std::fmt::Debug for PlanJournal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlanJournal")
            .field("path", &self.path)
            .field("id", &self.run_id())
            .finish()
    }
}

impl PlanJournal {
    /// `state_dir` is the profile store (`engine.state_dir()`); runs live in
    /// `<state_dir>/plans/<id>.json`.
    pub fn plans_dir(state_dir: &Path) -> PathBuf {
        state_dir.join("plans")
    }

    pub fn create(state_dir: &Path, run: PlanRun) -> Result<Self> {
        PlanRun::validate_id(&run.id)?;
        let dir = Self::plans_dir(state_dir);
        std::fs::create_dir_all(&dir)?;
        let journal = Self {
            path: dir.join(format!("{}.json", run.id)),
            run: Arc::new(Mutex::new(run)),
        };
        journal.save()?;
        Ok(journal)
    }

    pub fn load(state_dir: &Path, id: &str) -> Result<Self> {
        PlanRun::validate_id(id)?;
        let path = Self::plans_dir(state_dir).join(format!("{id}.json"));
        let bytes = std::fs::read(&path).map_err(|error| {
            RuntimeError::InvalidProfile(format!("read plan run {}: {error}", path.display()))
        })?;
        let mut run: PlanRun = serde_json::from_slice(&bytes).map_err(|error| {
            RuntimeError::InvalidProfile(format!("parse plan run {}: {error}", path.display()))
        })?;
        if run.version != PLAN_RUN_VERSION {
            return Err(RuntimeError::InvalidProfile(format!(
                "plan run {id} uses schema v{} (this build expects v{PLAN_RUN_VERSION})",
                run.version
            )));
        }
        // A run recorded as Running belongs to a process that is not this one.
        // Treat it as interrupted so a resume is explicit.
        if run.status == PlanRunStatus::Running {
            run.mark_interrupted();
        }
        let journal = Self {
            path,
            run: Arc::new(Mutex::new(run)),
        };
        journal.save()?;
        Ok(journal)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn run_id(&self) -> String {
        self.run
            .lock()
            .map(|run| run.id.clone())
            .unwrap_or_default()
    }

    pub fn step_lineage(&self, id: &str, role: &str) -> SessionLineageRecord {
        let run = self.run.lock().unwrap_or_else(|poison| poison.into_inner());
        SessionLineageRecord::delegated(
            &run.tab,
            run.root_conversation_id.as_deref(),
            role,
            Some(id),
            Some(&run.id),
        )
    }

    pub fn snapshot(&self) -> PlanRun {
        self.run
            .lock()
            .map(|run| run.clone())
            .unwrap_or_else(|poison| poison.into_inner().clone())
    }

    pub fn completed_outcome(&self, id: &str) -> Option<StepOutcome> {
        self.run
            .lock()
            .map(|run| run.completed_outcome(id))
            .unwrap_or(None)
    }

    pub fn update<F>(&self, update: F) -> Result<()>
    where
        F: FnOnce(&mut PlanRun),
    {
        {
            let mut run = self.run.lock().unwrap_or_else(|poison| poison.into_inner());
            update(&mut run);
        }
        self.save()
    }

    /// Reset `step_id` and its transitive dependents to pending, persist the
    /// journal atomically, and return the ordered list of reset step ids.
    pub fn reset_step_for_retry(&self, step_id: &str) -> Result<Vec<String>> {
        let reset = {
            let mut run = self.run.lock().unwrap_or_else(|poison| poison.into_inner());
            run.reset_step_for_retry(step_id)?
        };
        self.save()?;
        Ok(reset)
    }

    pub fn save(&self) -> Result<()> {
        let run = self
            .run
            .lock()
            .map(|run| run.clone())
            .unwrap_or_else(|poison| poison.into_inner().clone());
        let bytes = serde_json::to_vec_pretty(&run)?;
        let parent = self
            .path
            .parent()
            .ok_or_else(|| RuntimeError::InvalidProfile("plan run path has no parent".into()))?;
        std::fs::create_dir_all(parent)?;
        let tmp = parent.join(format!(".{}.tmp", run.id));
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    pub fn list(state_dir: &Path) -> Result<Vec<PlanRunSummary>> {
        let dir = Self::plans_dir(state_dir);
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut runs = Vec::new();
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let Ok(run) = serde_json::from_slice::<PlanRun>(&bytes) else {
                continue;
            };
            runs.push(run.summary());
        }
        runs.sort_by_key(|run| std::cmp::Reverse(run.updated_at_unix_ms));
        Ok(runs)
    }

    /// Newest resumable run for one workspace. Used by the TUI startup hint and
    /// `/plan resume` without an explicit id.
    pub fn latest_resumable(state_dir: &Path, workspace: &Path) -> Option<PlanRunSummary> {
        let workspace = normalize_workspace(workspace);
        Self::list(state_dir)
            .ok()?
            .into_iter()
            .find(|run| run.status.is_resumable() && run.workspace == workspace)
    }
}

fn truncate_attempt_output(output: &str) -> String {
    if output.len() <= MAX_ATTEMPT_OUTPUT_BYTES {
        return output.to_string();
    }
    let mut end = MAX_ATTEMPT_OUTPUT_BYTES;
    while end > 0 && !output.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &output[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{PlanStep, TeamPlan};

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "morpheus-plan-run-{label}-{}-{}",
            std::process::id(),
            crate::now_unix_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn plan() -> TeamPlan {
        TeamPlan {
            goal: "ship it".into(),
            steps: vec![PlanStep {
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
            max_parallel: 4,
            isolated_worktrees: false,
        }
    }

    #[test]
    fn resumed_run_keeps_its_root_and_separates_same_role_steps() {
        let dir = temp_dir("lineage");
        let parent = SessionLineageRecord::delegated("original", None, "implementer", None, None);
        let tab = parent.agent_id.as_deref().unwrap();
        let engine = crate::MorpheusEngine::open(&dir, "host", tab).unwrap();
        parent.record_child(&engine, "implementer").unwrap();
        let run = PlanRun::new(&dir, tab, &plan(), "audit", &DispatchConfig::default())
            .with_session_root(&dir, "host");
        let journal = PlanJournal::create(&dir, run).unwrap();
        let first = journal.step_lineage("red/team", "reviewer");
        let second = journal.step_lineage("red-team", "reviewer");
        assert_ne!(first.agent_id, second.agent_id);
        assert!(!first.agent_id.as_deref().unwrap().contains('/'));
        assert_eq!(first.task_id.as_deref(), Some("red/team"));
        assert_eq!(first.parent_conversation_id.as_deref(), Some(tab));
        assert_eq!(first.root_conversation_id.as_deref(), Some("original"));
        assert_eq!(first.run_id.as_deref(), Some(journal.run_id().as_str()));
        std::fs::remove_file(crate::morpheus_transcript_path(&dir, "host", tab)).unwrap();
        let resumed = PlanJournal::load(&dir, &journal.run_id()).unwrap();
        assert_eq!(resumed.step_lineage("red/team", "reviewer"), first);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn journal_round_trips_and_marks_completed_steps() {
        let dir = temp_dir("roundtrip");
        let config = DispatchConfig::default();
        let plan = plan();
        let run = PlanRun::new(&dir, "main", &plan, "do it", &config);
        let id = run.id.clone();
        let journal = PlanJournal::create(&dir, run).unwrap();
        journal
            .update(|run| run.record_started("s1", "implementer"))
            .unwrap();
        journal
            .update(|run| run.record_finished("s1", "implementer", 1, "ok", "partial", false, 10))
            .unwrap();
        let completed = StepOutcome {
            id: "s1".into(),
            role: "implementer".into(),
            status: "ok".into(),
            output: "done".into(),
            is_error: false,
        };
        journal
            .update(|run| run.record_completed(&plan.steps[0], &completed))
            .unwrap();

        let loaded = PlanJournal::load(&dir, &id).unwrap();
        let snapshot = loaded.snapshot();
        assert_eq!(snapshot.status, PlanRunStatus::Interrupted);
        assert_eq!(snapshot.completed_outcome("s1"), Some(completed));
        assert_eq!(snapshot.steps[0].attempts.len(), 1);
        assert_eq!(PlanJournal::list(&dir).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn completed_runs_are_not_resumable() {
        let run = PlanRun::new(
            &PathBuf::from("/tmp/ws"),
            "main",
            &plan(),
            "p",
            &DispatchConfig::default(),
        );
        let mut summary = run.summary();
        summary.status = PlanRunStatus::Completed;
        assert!(!summary.status.is_resumable());
        assert!(PlanRunStatus::Failed.is_resumable());
    }

    #[test]
    fn reset_step_for_retry_clears_target_and_dependents_only() {
        let dir = crate::test_support::temp_dir("plan-retry");
        let mut p = plan();
        p.steps.push(PlanStep {
            id: "s2".into(),
            role: "reviewer".into(),
            task: "review s1".into(),
            timeout_ms: None,
            depends_on: vec!["s1".into()],
            read_only: false,
            repair: true,
            repairs: None,
        });
        p.steps.push(PlanStep {
            id: "s0".into(),
            role: "implementer".into(),
            task: "independent".into(),
            timeout_ms: None,
            depends_on: Vec::new(),
            read_only: false,
            repair: true,
            repairs: None,
        });
        let run = PlanRun::new(&dir, "main", &p, "do it", &DispatchConfig::default());
        let journal = PlanJournal::create(&dir, run).unwrap();
        for step in &p.steps {
            let out = StepOutcome {
                id: step.id.clone(),
                role: step.role.clone(),
                status: "ok".into(),
                output: "done".into(),
                is_error: false,
            };
            journal
                .update(|run| run.record_completed(step, &out))
                .unwrap();
        }
        let reset = journal.reset_step_for_retry("s1").unwrap();
        assert_eq!(reset, vec!["s1", "s2"]);
        let snap = journal.snapshot();
        assert_eq!(snap.status, PlanRunStatus::Interrupted);
        assert!(snap.completed_outcome("s0").is_some());
        assert!(snap.completed_outcome("s1").is_none());
        assert!(snap.completed_outcome("s2").is_none());
        assert_eq!(snap.step("s1").unwrap().status, "pending");
        assert_eq!(snap.step("s2").unwrap().status, "pending");
        assert_eq!(snap.step("s0").unwrap().status, "completed");
        assert!(journal.reset_step_for_retry("missing").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn orchestration_phase_state_machine_enforces_valid_transitions() {
        assert!(OrchestrationPhase::Planning.can_transition_to(OrchestrationPhase::Validating));
        assert!(OrchestrationPhase::Validating.can_transition_to(OrchestrationPhase::Repairing));
        assert!(OrchestrationPhase::Repairing.can_transition_to(OrchestrationPhase::Validating));
        assert!(
            OrchestrationPhase::Validating.can_transition_to(OrchestrationPhase::AwaitingApproval)
        );
        assert!(
            OrchestrationPhase::AwaitingApproval.can_transition_to(OrchestrationPhase::Executing)
        );
        assert!(OrchestrationPhase::Executing.can_transition_to(OrchestrationPhase::Reviewing));
        assert!(OrchestrationPhase::Reviewing.can_transition_to(OrchestrationPhase::Synthesizing));
        assert!(OrchestrationPhase::Synthesizing.can_transition_to(OrchestrationPhase::Completed));
        assert!(OrchestrationPhase::Completed.is_terminal());
        assert!(!OrchestrationPhase::Completed.can_transition_to(OrchestrationPhase::Executing));
        assert!(!OrchestrationPhase::Planning.can_transition_to(OrchestrationPhase::Completed));

        let mut run = PlanRun::new(
            &PathBuf::from("/tmp/ws"),
            "main",
            &plan(),
            "p",
            &DispatchConfig::default(),
        );
        assert_eq!(run.phase, OrchestrationPhase::Executing);
        run.transition_phase(OrchestrationPhase::Reviewing).unwrap();
        assert_eq!(run.phase, OrchestrationPhase::Reviewing);
        assert!(run.transition_phase(OrchestrationPhase::Planning).is_err());
    }
}
