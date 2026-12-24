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
use crate::plan::{
    apply_mutation, direct_dependency_indices, plan_status, GraphMutation, GraphSnapshot,
    GraphState, PlanOutcome, PlanStep, StepOutcome, TeamPlan,
};
pub use crate::plan::{WorktreeWaveRecord, WorktreeWaveStatus};
use crate::sessions::{inherited_session_root, SessionLineageRecord};
use crate::tools::{DispatchConfig, DispatchTarget};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Write;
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
}

impl From<&DispatchTarget> for PlanRunTarget {
    fn from(target: &DispatchTarget) -> Self {
        Self {
            harness: target.harness.clone(),
            model: target.model.clone(),
            provider: target.provider.clone(),
            base_url: target.base_url.clone(),
            api_key_env: target.api_key_env.clone(),
        }
    }
}

impl From<&PlanRunTarget> for DispatchTarget {
    fn from(target: &PlanRunTarget) -> Self {
        Self {
            harness: target.harness.clone(),
            model: target.model.clone(),
            provider: target.provider.clone(),
            base_url: target.base_url.clone(),
            api_key_env: target.api_key_env.clone(),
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
    #[serde(default)]
    pub sandbox_mode: crate::SandboxMode,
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
            sandbox_mode: crate::SandboxMode::Off,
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
            ..DispatchConfig::default()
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
    #[serde(flatten)]
    pub graph: GraphState,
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
    /// Stage 2 parallel worktree wave execution telemetry and integration status.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worktree_waves: Vec<WorktreeWaveRecord>,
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
            graph: GraphState::default(),
            roster: PlanRunRoster::from_dispatch(config),
            status: PlanRunStatus::Running,
            phase: OrchestrationPhase::Executing,
            steps: plan.steps.iter().map(PlanRunStep::new).collect(),
            completed_steps: Vec::new(),
            outcome: None,
            worktree_waves: Vec::new(),
        }
    }

    /// Resolve once, before saving, so resumed plans keep their original root.
    pub fn with_session_root(mut self, state_dir: &Path, host: &str) -> Self {
        self.root_conversation_id = inherited_session_root(state_dir, host, &self.tab);
        self
    }

    /// Persist the active sandbox posture on the durable roster so resumed
    /// plans never silently downgrade sandboxing.
    pub fn with_sandbox_mode(mut self, mode: crate::SandboxMode) -> Self {
        self.roster.sandbox_mode = mode;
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

    /// Update the definitions and run rows together. Existing attempts and
    /// cached evidence belong to stable IDs, never to positions in the plan.
    pub fn apply_mutation(&mut self, mutation: GraphMutation) -> Result<()> {
        let roster = &self.roster;
        if matches!(mutation, GraphMutation::RequestVerification { .. })
            && !roster
                .reviewer
                .as_ref()
                .is_some_and(|target| crate::supports_native_read_only(&target.harness))
        {
            return Err(RuntimeError::InvalidProfile(
                "independent verification requires a reviewer with enforced read-only mode".into(),
            ));
        }
        apply_mutation(
            &mut self.plan,
            &mut self.graph,
            mutation,
            |id| {
                self.steps
                    .iter()
                    .any(|s| s.id == id && s.status == "pending")
                    && !self.completed_steps.iter().any(|s| s.id == id)
            },
            |role| match role {
                "implementer" => roster.implementer.is_some(),
                "reviewer" => roster.reviewer.is_some(),
                _ => false,
            },
        )
        .map_err(RuntimeError::InvalidProfile)?;
        let mut old = std::mem::take(&mut self.steps);
        self.steps = self
            .plan
            .steps
            .iter()
            .map(|step| {
                let mut row = old
                    .iter()
                    .position(|s| s.id == step.id)
                    .map(|index| old.swap_remove(index))
                    .unwrap_or_else(|| PlanRunStep::new(step));
                if self.graph.blockers.contains_key(&step.id) {
                    row.status = "blocked".into();
                }
                row
            })
            .collect();
        self.outcome = None;
        // Extending a finished run never launches work. Resume is explicit.
        if self.status == PlanRunStatus::Completed {
            self.status = PlanRunStatus::Interrupted;
            self.phase = OrchestrationPhase::Blocked;
        }
        self.touch();
        Ok(())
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
        let attempt = PlanAttempt {
            started_at_unix_ms,
            duration_ms,
            status: status.to_string(),
            is_error,
            output: truncate_attempt_output(output),
        };
        if let Some(step) = self.steps.iter_mut().find(|step| step.id == id) {
            step.status = status.to_string();
            step.attempts.push(attempt);
            if step.attempts.len() > MAX_STEP_ATTEMPTS {
                let drop = step.attempts.len() - MAX_STEP_ATTEMPTS;
                step.attempts.drain(..drop);
            }
        } else {
            self.steps.push(PlanRunStep {
                id: id.to_string(),
                role: role.to_string(),
                status: status.to_string(),
                attempts: vec![attempt],
            });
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

    /// Record telemetry, integration status, and wall-time for one Stage 2
    /// worktree wave. When a wave is rolled back due to conflict, mid-wave
    /// failure, or cancellation, any uncompleted step in that wave returns to
    /// `"pending"` (while preserving its attempt history) so post-conflict
    /// graph mutation and resume see accurate state.
    pub fn record_worktree_wave(&mut self, record: WorktreeWaveRecord) {
        if matches!(
            record.status,
            WorktreeWaveStatus::ConflictRolledBack
                | WorktreeWaveStatus::FailedRolledBack
                | WorktreeWaveStatus::Cancelled
        ) {
            for step_id in &record.steps {
                let is_completed = self.completed_steps.iter().any(|done| &done.id == step_id);
                if !is_completed && !self.graph.blockers.contains_key(step_id) {
                    if let Some(run_step) = self.steps.iter_mut().find(|run| &run.id == step_id) {
                        run_step.status = "pending".to_string();
                    }
                }
            }
        }
        self.worktree_waves.push(record);
        self.touch();
    }

    pub fn finish(&mut self, outcome: &PlanOutcome, cancelled: bool) {
        self.outcome = Some(outcome.clone());
        self.status = if cancelled {
            PlanRunStatus::Cancelled
        } else if matches!(plan_status(outcome), "pass" | "unverified") {
            // A follow-up can commit between the final wave check and finish.
            // Preserve the same resumable state as a post-completion addition.
            if self
                .plan
                .steps
                .iter()
                .any(|step| !outcome.steps.iter().any(|s| s.id == step.id))
            {
                self.outcome = None;
                PlanRunStatus::Interrupted
            } else {
                PlanRunStatus::Completed
            }
        } else {
            PlanRunStatus::Failed
        };
        self.phase = match self.status {
            PlanRunStatus::Completed => OrchestrationPhase::Completed,
            PlanRunStatus::Cancelled => OrchestrationPhase::Cancelled,
            PlanRunStatus::Failed if !self.graph.blockers.is_empty() => OrchestrationPhase::Blocked,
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
            for (index, step) in self.plan.steps.iter().enumerate() {
                if reset.contains(&step.id) {
                    continue;
                }
                let depends = direct_dependency_indices(&self.plan, index)
                    .into_iter()
                    .any(|dep| reset.contains(&self.plan.steps[dep].id))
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
        // Only an explicit retry of the blocked task releases its blocker.
        self.graph.blockers.remove(step_id);
        self.completed_steps
            .retain(|done| !reset.contains(&done.id));
        for run_step in &mut self.steps {
            if reset.contains(&run_step.id) && !self.graph.blockers.contains_key(&run_step.id) {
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

    /// Observe a run without taking ownership or changing a live runner's status.
    pub fn read(state_dir: &Path, id: &str) -> Result<PlanRun> {
        PlanRun::validate_id(id)?;
        let path = Self::plans_dir(state_dir).join(format!("{id}.json"));
        Self::read_path(&path, id)
    }

    fn read_path(path: &Path, id: &str) -> Result<PlanRun> {
        let bytes = std::fs::read(path).map_err(|error| {
            RuntimeError::InvalidProfile(format!("read plan run {}: {error}", path.display()))
        })?;
        let run: PlanRun = serde_json::from_slice(&bytes).map_err(|error| {
            RuntimeError::InvalidProfile(format!("parse plan run {}: {error}", path.display()))
        })?;
        if run.id != id {
            return Err(RuntimeError::InvalidProfile(format!(
                "plan run id mismatch for {id}"
            )));
        }
        if run.version != PLAN_RUN_VERSION {
            return Err(RuntimeError::InvalidProfile(format!(
                "plan run {id} uses schema v{} (this build expects v{PLAN_RUN_VERSION})",
                run.version
            )));
        }
        Ok(run)
    }

    /// Open a handle without changing a running plan. Inspection and mutation
    /// must not claim the run or mark a live worker interrupted.
    pub fn open(state_dir: &Path, id: &str) -> Result<Self> {
        let run = Self::read(state_dir, id)?;
        Ok(Self {
            path: Self::plans_dir(state_dir).join(format!("{id}.json")),
            run: Arc::new(Mutex::new(run)),
        })
    }

    pub fn load(state_dir: &Path, id: &str) -> Result<Self> {
        let journal = Self::open(state_dir, id)?;
        if journal.run.lock().unwrap_or_else(|e| e.into_inner()).status == PlanRunStatus::Running {
            journal.update(PlanRun::mark_interrupted)?;
        }
        Ok(journal)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn agent_store(&self) -> Result<crate::agents::AgentStore> {
        // Both constructors place journals under <profile>/plans/<run>.json.
        let profile = self.path.parent().and_then(Path::parent).ok_or_else(|| {
            RuntimeError::InvalidProfile("plan journal has no profile directory".into())
        })?;
        Ok(crate::agents::AgentStore::new(profile))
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

    /// Readers see one complete snapshot via atomic rename. The lock must
    /// outlive replacement of the JSON inode, so lock the containing directory.
    fn lock_store(&self) -> Result<File> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| RuntimeError::InvalidProfile("plan run path has no parent".into()))?;
        let dir = File::open(parent)?;
        dir.lock()?;
        Ok(dir)
    }

    fn transact<T>(&self, change: impl FnOnce(&mut PlanRun) -> Result<T>) -> Result<T> {
        let mut cached = self.run.lock().unwrap_or_else(|poison| poison.into_inner());
        let dir = self.lock_store()?;
        // Another process may have edited the graph while a child ran. Always
        // merge the next receipt into the latest committed run under the lock.
        let mut run = Self::read_path(&self.path, &cached.id)?;
        let result = change(&mut run)?;
        self.write(&run)?;
        *cached = run;
        dir.sync_all()?;
        Ok(result)
    }

    pub fn update<F>(&self, update: F) -> Result<()>
    where
        F: FnOnce(&mut PlanRun),
    {
        self.transact(|run| {
            update(run);
            Ok(())
        })
    }

    pub fn apply_mutation(&self, mutation: GraphMutation) -> Result<()> {
        self.transact(|run| run.apply_mutation(mutation))
    }

    /// Check and claim a scheduled step in the same transaction. An operator
    /// may have edited a pending sibling after the wave was selected.
    pub fn start_step(&self, expected: &PlanStep) -> Result<()> {
        self.transact(|run| {
            if run.graph.blockers.contains_key(&expected.id) || !run.plan.steps.contains(expected) {
                return Err(RuntimeError::InvalidProfile(format!(
                    "step {:?} changed during dispatch, resume to reschedule",
                    expected.id
                )));
            }
            run.record_started(&expected.id, &expected.role);
            Ok(())
        })
    }

    /// Revision last observed by this handle, including receipt writes.
    pub fn graph_revision(&self) -> usize {
        self.run
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .graph
            .mutations
            .len()
    }

    pub fn graph_snapshot(&self, revision: usize) -> Result<Option<GraphSnapshot>> {
        let mut cached = self.run.lock().unwrap_or_else(|poison| poison.into_inner());
        *cached = Self::read_path(&self.path, &cached.id)?;
        let latest = cached.graph.mutations.len();
        Ok((latest != revision).then(|| GraphSnapshot {
            revision: latest,
            plan: cached.plan.clone(),
            blockers: cached.graph.blockers.clone(),
        }))
    }

    /// Reset `step_id` and its transitive dependents to pending, persist the
    /// journal atomically, and return the ordered list of reset step ids.
    pub fn reset_step_for_retry(&self, step_id: &str) -> Result<Vec<String>> {
        self.transact(|run| run.reset_step_for_retry(step_id))
    }

    /// Persist a Stage 2 worktree wave execution record atomically into the journal.
    pub fn record_worktree_wave(&self, record: WorktreeWaveRecord) -> Result<()> {
        self.update(|run| run.record_worktree_wave(record))
    }

    pub fn save(&self) -> Result<()> {
        let run = self.run.lock().unwrap_or_else(|poison| poison.into_inner());
        let dir = self.lock_store()?;
        if self.path.try_exists()? && *run != Self::read_path(&self.path, &run.id)? {
            return Err(RuntimeError::InvalidProfile(
                "cannot overwrite a newer plan run".into(),
            ));
        }
        self.write(&run)?;
        dir.sync_all()?;
        Ok(())
    }

    fn write(&self, run: &PlanRun) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(run)?;
        let tmp = self.path.with_extension("tmp");
        let result = (|| {
            let mut file = File::create(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&tmp, &self.path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(tmp);
        }
        Ok(result?)
    }

    pub fn list(state_dir: &Path) -> Result<Vec<PlanRunSummary>> {
        let mut runs = Vec::new();
        Self::visit(state_dir, |run| runs.push(run.summary()))?;
        runs.sort_by_key(|run| std::cmp::Reverse(run.updated_at_unix_ms));
        Ok(runs)
    }

    pub(crate) fn visit(state_dir: &Path, mut visit: impl FnMut(PlanRun)) -> Result<()> {
        let dir = Self::plans_dir(state_dir);
        if !dir.is_dir() {
            return Ok(());
        }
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
            visit(run);
        }
        Ok(())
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

    fn graph_run(dir: &Path) -> PlanRun {
        let target = DispatchTarget {
            harness: "reasonix".into(),
            model: "fixture".into(),
            provider: None,
            base_url: None,
            api_key_env: None,
        };
        let config = DispatchConfig {
            implementer: Some(target.clone()),
            reviewer: Some(target),
            ..Default::default()
        };
        PlanRun::new(dir, "main", &plan(), "ship it", &config)
    }

    fn add(id: &str, deps: &[&str]) -> GraphMutation {
        GraphMutation::AddStep {
            step: PlanStep {
                id: id.into(),
                depends_on: deps.iter().map(|dep| dep.to_string()).collect(),
                ..plan().steps.remove(0)
            },
        }
    }

    #[test]
    fn graph_running_and_completed_rows_are_immutable_and_roster_is_enforced() {
        let mut run = graph_run(Path::new("."));
        run.apply_mutation(add("other", &[])).unwrap();
        let step = run.plan.steps[0].clone();
        run.record_started("s1", &step.role);
        for completed in [false, true] {
            if completed {
                run.record_completed(
                    &step,
                    &StepOutcome {
                        id: step.id.clone(),
                        role: step.role.clone(),
                        status: "ok".into(),
                        output: "evidence".into(),
                        is_error: false,
                    },
                );
            }
            let before = run.clone();
            for change in [
                GraphMutation::ReportBlocker {
                    step_id: "s1".into(),
                    reason: "wait".into(),
                },
                GraphMutation::AddDependency {
                    step_id: "s1".into(),
                    depends_on: "other".into(),
                },
                GraphMutation::Decompose {
                    step_id: "s1".into(),
                    substeps: vec![],
                },
            ] {
                assert!(run
                    .apply_mutation(change)
                    .unwrap_err()
                    .to_string()
                    .contains("not pending"));
                assert_eq!(run, before);
            }
        }
        let verify = GraphMutation::RequestVerification {
            step_id: "s1".into(),
            id: "audit".into(),
            task: "audit s1".into(),
        };
        let target = run.roster.reviewer.take();
        assert!(run.apply_mutation(verify.clone()).is_err());
        run.roster.reviewer = target;
        run.apply_mutation(verify).unwrap();
        assert_eq!(run.steps[2].role, "reviewer");
        assert_eq!(run.completed_outcome("s1").unwrap().output, "evidence");
    }

    #[test]
    fn graph_journal_merges_live_edits_and_resumes_with_blockers_and_evidence() {
        let dir = temp_dir("live-edits");
        let worker = PlanJournal::create(&dir, graph_run(&dir)).unwrap();
        let id = worker.run_id();
        let original = std::fs::read(worker.path()).unwrap();
        let legacy: serde_json::Value = serde_json::from_slice(&original).unwrap();
        assert!(legacy.get("mutations").is_none() && legacy.get("blockers").is_none());
        let editor = PlanJournal::open(&dir, &id).unwrap();
        assert_eq!(editor.snapshot().graph, GraphState::default());
        let step = plan().steps.remove(0);
        worker.start_step(&step).unwrap();
        editor.apply_mutation(add("next", &["s1"])).unwrap();
        editor
            .apply_mutation(GraphMutation::ReportBlocker {
                step_id: "next".into(),
                reason: "waiting for input".into(),
            })
            .unwrap();
        assert_eq!(editor.snapshot().status, PlanRunStatus::Running);
        let completed = StepOutcome {
            id: "s1".into(),
            role: "implementer".into(),
            status: "ok".into(),
            output: "result".into(),
            is_error: false,
        };
        worker
            .update(|run| {
                run.record_finished("s1", "implementer", 1, "ok", "result", false, 10);
                run.record_completed(&step, &completed);
            })
            .unwrap();
        assert_eq!(worker.graph_snapshot(0).unwrap().unwrap().revision, 2);
        let resumed = PlanJournal::load(&dir, &id).unwrap();
        let snap = resumed.snapshot();
        assert_eq!(snap.graph.mutations.len(), 2);
        assert_eq!(snap.graph.blockers["next"], "waiting for input");
        assert_eq!(snap.step("next").unwrap().status, "blocked");
        assert_eq!(snap.plan.steps[1].depends_on, ["s1"]);
        assert_eq!(snap.step("s1").unwrap().attempts.len(), 1);
        assert_eq!(snap.completed_outcome("s1"), Some(completed));

        let bytes = std::fs::read(worker.path()).unwrap();
        assert!(resumed.apply_mutation(add("s1", &[])).is_err());
        assert_eq!(resumed.snapshot(), snap);
        assert_eq!(std::fs::read(worker.path()).unwrap(), bytes);
        resumed.reset_step_for_retry("next").unwrap();
        let retry = PlanJournal::read(&dir, &id).unwrap();
        assert!(retry.graph.blockers.is_empty());
        assert_eq!(retry.graph.mutations.len(), 2);
        assert_eq!(retry.step("next").unwrap().status, "pending");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn graph_edit_racing_finish_keeps_new_work_resumable_in_either_order() {
        let dir = temp_dir("finish-edit");
        let worker = PlanJournal::create(&dir, graph_run(&dir)).unwrap();
        let editor = PlanJournal::open(&dir, &worker.run_id()).unwrap();
        let first = StepOutcome {
            id: "s1".into(),
            role: "implementer".into(),
            status: "ok".into(),
            output: "built".into(),
            is_error: false,
        };
        worker
            .update(|run| run.record_completed(&plan().steps[0], &first))
            .unwrap();
        let outcome = PlanOutcome {
            goal: plan().goal,
            steps: vec![first],
            rounds: 0,
            repairs: 0,
            verdict: None,
            stopped: None,
        };
        std::thread::scope(|scope| {
            scope.spawn(|| worker.update(|run| run.finish(&outcome, false)).unwrap());
            scope.spawn(|| editor.apply_mutation(add("extra", &["s1"])).unwrap());
        });
        let run = PlanJournal::read(&dir, &worker.run_id()).unwrap();
        assert_eq!(run.status, PlanRunStatus::Interrupted);
        assert!(run.outcome.is_none());
        assert_eq!(run.completed_steps, outcome.steps);
        assert_eq!(run.step("extra").unwrap().status, "pending");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn graph_journal_io_failure_leaves_memory_and_disk_unchanged() {
        let dir = temp_dir("graph-rollback");
        let journal = PlanJournal::create(&dir, graph_run(&dir)).unwrap();
        let before = journal.snapshot();
        std::fs::create_dir(journal.path().with_extension("tmp")).unwrap();
        assert!(journal.apply_mutation(add("extra", &[])).is_err());
        assert_eq!(journal.snapshot(), before);
        assert_eq!(PlanJournal::read(&dir, &before.id).unwrap(), before);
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

    #[test]
    fn journal_records_worktree_waves_and_resets_rolled_back_steps_to_pending() {
        let dir = temp_dir("worktree-waves");
        let mut p = plan();
        p.isolated_worktrees = true;
        p.steps.push(PlanStep {
            id: "s2".into(),
            role: "implementer".into(),
            task: "write b".into(),
            timeout_ms: None,
            depends_on: Vec::new(),
            read_only: false,
            repair: true,
            repairs: None,
        });
        let run = PlanRun::new(
            &dir,
            "main",
            &p,
            "parallel write",
            &DispatchConfig::default(),
        );
        let journal = PlanJournal::create(&dir, run).unwrap();

        // Legacy omission: worktree_waves is skipped when empty.
        let initial_json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(journal.path()).unwrap()).unwrap();
        assert!(initial_json.get("worktree_waves").is_none());

        // Simulate both writers finishing attempts before s2 conflicts on integration.
        journal
            .update(|run| {
                run.record_finished("s1", "implementer", 10, "ok", "edited a", false, 50);
                run.record_finished("s2", "implementer", 10, "ok", "edited a", false, 55);
            })
            .unwrap();
        journal
            .record_worktree_wave(WorktreeWaveRecord {
                wave_index: 1,
                steps: vec!["s1".into(), "s2".into()],
                parallel: true,
                status: WorktreeWaveStatus::ConflictRolledBack,
                integrated_steps: Vec::new(),
                conflict_step: Some("s2".into()),
                wave_wall_ms: 82,
                setup_wall_ms: Some(18),
                integrate_wall_ms: Some(9),
                detail: Some("conflicting path(s): a.rs".into()),
            })
            .unwrap();

        let reloaded = PlanJournal::read(&dir, &journal.run_id()).unwrap();
        assert_eq!(reloaded.worktree_waves.len(), 1);
        let rec = &reloaded.worktree_waves[0];
        assert_eq!(rec.status, WorktreeWaveStatus::ConflictRolledBack);
        assert_eq!(rec.wave_wall_ms, 82);
        assert_eq!(rec.setup_wall_ms, Some(18));
        assert_eq!(rec.integrate_wall_ms, Some(9));
        assert_eq!(rec.conflict_step.as_deref(), Some("s2"));
        // Attempt history is preserved, while status resets to pending so post-conflict
        // graph mutation (e.g. serializing s2 after s1) works cleanly.
        assert_eq!(reloaded.step("s1").unwrap().attempts.len(), 1);
        assert_eq!(reloaded.step("s2").unwrap().attempts.len(), 1);
        assert_eq!(reloaded.step("s1").unwrap().status, "pending");
        assert_eq!(reloaded.step("s2").unwrap().status, "pending");

        let mut mutable = reloaded;
        mutable.roster.implementer = Some(PlanRunTarget {
            harness: "morpheus".into(),
            model: "fixture".into(),
            provider: None,
            base_url: None,
            api_key_env: None,
        });
        mutable
            .apply_mutation(GraphMutation::AddDependency {
                step_id: "s2".into(),
                depends_on: "s1".into(),
            })
            .expect("rolled-back step must accept post-conflict dependency mutation");
        assert_eq!(mutable.plan.steps[1].depends_on, vec!["s1".to_string()]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plan_run_roster_sandbox_mode_round_trips_and_defaults_legacy_json() {
        let dir = temp_dir("sandbox-roster");
        let run = PlanRun::new(
            &dir,
            "main",
            &plan(),
            "sandbox test",
            &DispatchConfig::default(),
        )
        .with_sandbox_mode(crate::SandboxMode::Strict);
        let journal = PlanJournal::create(&dir, run).unwrap();
        let reloaded = PlanJournal::read(&dir, &journal.run_id()).unwrap();
        assert_eq!(reloaded.roster.sandbox_mode, crate::SandboxMode::Strict);

        // Legacy roster JSON without `sandbox_mode` deserializes cleanly as Off.
        let legacy: PlanRunRoster = serde_json::from_str(
            r#"{
                "implementer": null,
                "reviewer": null,
                "tab": "main",
                "permission": "ask",
                "timeout_ms": 0,
                "read_only": false
            }"#,
        )
        .unwrap();
        assert_eq!(legacy.sandbox_mode, crate::SandboxMode::Off);
        assert_eq!(
            crate::SandboxMode::Off.strictest(crate::SandboxMode::Strict),
            crate::SandboxMode::Strict
        );
        assert_eq!(
            crate::SandboxMode::Auto.strictest(crate::SandboxMode::Off),
            crate::SandboxMode::Auto
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
