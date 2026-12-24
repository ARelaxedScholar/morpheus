//! Self-Improvement Memory (SIM) and Continual Recursive Self-Improvement (CRSI)
//! runtime substrate (Yu et al., 2026, arXiv:2611.18856v2).
//!
//! Distinct from [`crate::memory::MemoryStore`] (which stores task-solving
//! `[verified]` Mark cards and `[operator]` notes), SIM stores structured
//! harness-optimization history for the CRSI Proposer and Selector:
//! - Problem entries `e_c = (c, [(m_j, rho_j, o_j, p_j)])` grouped by recurring
//!   root-cause diagnosis `c` (§3.2, Appendix D.3).
//! - Deterministic identical-root-cause merging preserving `min(opened_round)`
//!   and full attempt histories (§3.2, Appendix D.1), verified via
//!   [`morpheus_core::merge_identical_problem_entries`].
//! - Pre-evaluation task prediction binding (`predicted`) and post-evaluation
//!   disjoint outcome reconciliation (`fixed`, `missed`, `passed/total`),
//!   verified via [`morpheus_core::reconcile_predictions`].
//! - Strict `evolve` vs `held_out` split firewall (`D_evolve ∩ D_eval = ∅`),
//!   where held-out traces and task outcomes never enter feedback, selection,
//!   or SIM updates (§3.1, Appendix B.2), verified via
//!   [`morpheus_core::gate_optimizer_feedback`].
//! - All four transfer memory conditions (`ColdStart`, `HarnessTransfer`,
//!   `ProblemOnly`, `FullSim`: §3.3, Appendix C.3), complete prompt rendering
//!   with Appendix D.2's 8 rules, and fuel-bounded `R x K` Proposer-Evaluator-
//!   Selector continuation with atomic workspace rollback.

use crate::error::{Result, RuntimeError};
use crate::git_safety::{create_checkpoint, git_repo_root, has_git_head};
use crate::hash::sha256_hex;
use crate::memory::MemoryStore;
use crate::providers::{Message, Provider, ProviderRequest};
use morpheus_core::{
    apply_crsi_round, compare_trial_scores, gate_optimizer_feedback,
    merge_identical_problem_entries, project_condition, reconcile_predictions,
    validate_task_splits, PredictionOutcome, ScoreOrder, SimAttemptRecord, SimCondition,
    SimEntryRecord, SimProjectionSummary, SimRefusal, SimRoundSelection, TaskSplit,
    HARD_MAX_CRSI_CANDIDATES, HARD_MAX_CRSI_ROUNDS,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Schema identifier for persisted SIM JSON documents (`sim.json`).
pub const SIM_SCHEMA_VERSION: u32 = 1;
/// Paper default round budget (`R = 10`, §4.1 / Appendix C.1).
pub const DEFAULT_CRSI_ROUNDS: u64 = 10;
/// Paper default candidate proposals per round (`K = 3`, §4.1 / Appendix C.1).
pub const DEFAULT_CRSI_CANDIDATES: u64 = 3;
/// Default per-task verifier timeout in milliseconds (60 seconds).
pub const DEFAULT_TASK_VERIFY_TIMEOUT_MS: u64 = 60_000;
/// Cap on captured stdout/stderr bytes per rollout trace passed to Proposer.
pub const MAX_ROLLOUT_TRACE_BYTES: usize = 8 * 1024;
/// Cap on wire summary injected into a `/swap` `HandoffPacket`.
pub const MAX_SIM_HANDOFF_SUMMARY_CHARS: usize = 2_400;
/// Cap on SIM context injected into `/ask` isolated bug-fix worker prompts.
pub const MAX_SIM_ASK_CONTEXT_CHARS: usize = 4_096;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn atomic_write_bytes(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("sim.json");
    let tmp = parent.join(format!(".{file_name}.tmp.{pid}.{seq}"));
    std::fs::write(&tmp, bytes)?;
    if let Err(err) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

fn map_sim_refusal(refusal: SimRefusal, detail: impl Into<String>) -> RuntimeError {
    RuntimeError::Verification(format!(
        "SIM invariant refused ({refusal:?}): {}",
        detail.into()
    ))
}

/// Parse a CLI/config memory-condition name (`full`, `problem-only`,
/// `harness-transfer`, `cold-start`).
pub fn parse_sim_condition(raw: &str) -> Result<SimCondition> {
    match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "full" | "full-sim" | "sim" => Ok(SimCondition::FullSim),
        "problem-only" | "problems-only" | "root-cause" | "root-causes" => {
            Ok(SimCondition::ProblemOnly)
        }
        "harness-transfer" | "transfer" | "no-sim" | "none" => Ok(SimCondition::HarnessTransfer),
        "cold-start" | "cold" | "seed" => Ok(SimCondition::ColdStart),
        other => Err(RuntimeError::Verification(format!(
            "unknown SIM condition '{other}' (expected full, problem-only, harness-transfer, or cold-start)"
        ))),
    }
}

/// Canonical kebab-case label for [`SimCondition`].
pub fn sim_condition_label(condition: SimCondition) -> &'static str {
    match condition {
        SimCondition::ColdStart => "cold-start",
        SimCondition::HarnessTransfer => "harness-transfer",
        SimCondition::ProblemOnly => "problem-only",
        SimCondition::FullSim => "full-sim",
    }
}

/// Normalize a root-cause diagnosis string for deterministic matching (App. D.1):
/// trims outer whitespace and collapses internal whitespace runs to single spaces.
pub fn normalize_root_cause(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Deterministic 64-bit key from a normalized root-cause or identifier string
/// using the first 8 bytes of SHA-256 (never `0`, reserving `0` if needed).
pub fn deterministic_key64(raw: &str) -> u64 {
    let normalized = normalize_root_cause(raw);
    let hex = sha256_hex(normalized.as_bytes());
    let prefix = &hex[..16];
    let val = u64::from_str_radix(prefix, 16).unwrap_or(1);
    if val == 0 {
        1
    } else {
        val
    }
}

/// Format `(passed, total)` trials as a 0-100 percentage score rounded to two
/// decimal places (§4.1, Equations 4 and 5).
pub fn score_percentage_2dp(passed: u64, total: u64) -> f64 {
    if total == 0 {
        return 0.0;
    }
    let raw = (passed as f64) * 100.0 / (total as f64);
    (raw * 100.0).round() / 100.0
}

// ---------------------------------------------------------------------------
// SIM Persistent Schema (§3.2 & Appendix D.3)
// ---------------------------------------------------------------------------

fn is_false(b: &bool) -> bool {
    !*b
}

fn is_empty_str(s: &str) -> bool {
    s.trim().is_empty()
}

fn default_true() -> bool {
    true
}

/// One recorded modification attempt inside a [`SimProblemEntry`] (Appendix D.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimAttempt {
    pub round: u64,
    #[serde(default)]
    pub sample: u64,
    #[serde(default = "default_true")]
    pub accepted: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub backfilled: bool,
    /// Concise summary of what modification `m_j` was applied.
    pub what: String,
    /// Explicit rationale `rho_j` explaining why the edit was proposed (§3.2).
    #[serde(default, skip_serializing_if = "is_empty_str")]
    pub rationale: String,
    #[serde(default)]
    pub files: Vec<String>,
    /// Task IDs predicted to be fixed *before* evaluation.
    #[serde(default)]
    pub predicted: Vec<String>,
    /// Subset of `predicted` that passed evaluation afterward.
    #[serde(default)]
    pub fixed: Vec<String>,
    /// Subset of `predicted` that still failed evaluation afterward.
    #[serde(default)]
    pub missed: Vec<String>,
    /// Successful trials on the evolve split in that attempt's evaluation.
    #[serde(default)]
    pub passed: u64,
    /// Total trials on the evolve split in that attempt's evaluation.
    #[serde(default)]
    pub total: u64,
    /// Domain / setting identifier (Appendix D.3).
    #[serde(default)]
    pub domain: String,
    /// Benchmark identifier (§3.2 provenance `p_j`).
    #[serde(default, skip_serializing_if = "is_empty_str")]
    pub benchmark: String,
    /// Task-solving policy model/harness identifier `pi` (§3.2 provenance `p_j`).
    #[serde(default, skip_serializing_if = "is_empty_str")]
    pub policy: String,
    /// Optional stage tag (`"source"`, `"target"`, `"interactive"`).
    #[serde(default, skip_serializing_if = "is_empty_str")]
    pub stage: String,
    /// Optional `sha256:` receipt handle in [`MemoryStore`] holding the full diff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_handle: Option<String>,
}

impl SimAttempt {
    pub fn to_core_record(&self, problem_name: &str) -> SimAttemptRecord {
        let total = self.total.max(1);
        let passed = self.passed.min(total);
        SimAttemptRecord {
            round: self.round,
            sample: self.sample,
            problem_key: deterministic_key64(problem_name),
            modification_hash: deterministic_key64(&format!(
                "{}:{}:{}",
                self.what,
                self.rationale,
                self.files.join(",")
            )),
            outcome: PredictionOutcome {
                predicted_mask: 0,
                fixed_mask: 0,
                missed_mask: 0,
                passed_trials: passed,
                total_trials: total,
            },
            domain_key: deterministic_key64(&self.domain),
            policy_key: deterministic_key64(&self.policy),
        }
    }
}

/// One problem entry `e_c` grouping attempts by root-cause hypothesis (App. D.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimProblemEntry {
    pub id: String,
    /// Root-cause hypothesis `c` (e.g. `"Ending the episode requires no execution evidence"`).
    pub name: String,
    pub opened_round: u64,
    #[serde(default)]
    pub attempts: Vec<SimAttempt>,
}

impl SimProblemEntry {
    pub fn to_core_record(&self) -> SimEntryRecord {
        let key = deterministic_key64(&self.name);
        let mut attempts = Vec::with_capacity(self.attempts.len());
        for att in &self.attempts {
            let mut rec = att.to_core_record(&self.name);
            rec.problem_key = key;
            attempts.push(rec);
        }
        SimEntryRecord {
            problem_key: key,
            opened_round: self.opened_round,
            attempts,
        }
    }

    /// Count `(realized_predictions, total_predictions)` across all attempts in this entry.
    pub fn prediction_counts(&self) -> (usize, usize) {
        let mut realized = 0usize;
        let mut total = 0usize;
        for att in &self.attempts {
            realized = realized.saturating_add(att.fixed.len());
            total = total.saturating_add(att.predicted.len());
        }
        (realized, total)
    }

    /// True when at least one attempt has unresolved (`missed`) task predictions.
    pub fn has_unresolved_predictions(&self) -> bool {
        self.attempts.iter().any(|a| !a.missed.is_empty())
    }
}

fn default_sim_version() -> u32 {
    SIM_SCHEMA_VERSION
}

/// Root persisted SIM document (`sim.json`, Appendix D.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimDocument {
    #[serde(default = "default_sim_version")]
    pub schema_version: u32,
    #[serde(default, alias = "entries")]
    pub problems: Vec<SimProblemEntry>,
}

impl Default for SimDocument {
    fn default() -> Self {
        Self {
            schema_version: SIM_SCHEMA_VERSION,
            problems: Vec::new(),
        }
    }
}

/// Input for recording or backfilling a single SIM attempt.
#[derive(Debug, Clone)]
pub struct SimRecordInput {
    pub cited_problem_id: Option<String>,
    pub root_cause: String,
    pub opened_round_hint: Option<u64>,
    pub round: u64,
    pub sample: u64,
    pub accepted: bool,
    pub backfilled: bool,
    pub what: String,
    pub rationale: String,
    pub files: Vec<String>,
    pub predicted: Vec<String>,
    pub fixed: Vec<String>,
    pub missed: Vec<String>,
    pub passed: u64,
    pub total: u64,
    pub domain: String,
    pub benchmark: String,
    pub policy: String,
    pub stage: String,
    pub diff_text: Option<String>,
}

impl SimDocument {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn total_attempts(&self) -> usize {
        self.problems.iter().map(|p| p.attempts.len()).sum()
    }

    pub fn to_core_records(&self) -> Vec<SimEntryRecord> {
        self.problems
            .iter()
            .map(SimProblemEntry::to_core_record)
            .collect()
    }

    /// Content SHA-256 of canonical serialized JSON.
    pub fn content_sha256(&self) -> Result<String> {
        let bytes = serde_json::to_vec(self)?;
        Ok(sha256_hex(&bytes))
    }

    /// Allocate the next monotonic `"P<n>"` problem identifier.
    pub fn next_problem_id(&self) -> String {
        let max_num = self
            .problems
            .iter()
            .filter_map(|p| {
                p.id.trim()
                    .strip_prefix('P')
                    .or_else(|| p.id.trim().strip_prefix('p'))
                    .and_then(|n| n.parse::<u64>().ok())
            })
            .max()
            .unwrap_or(0);
        format!("P{}", max_num.saturating_add(1))
    }

    /// Deterministically merge entries with identical normalized root-cause text,
    /// delegating verification to [`morpheus_core::merge_identical_problem_entries`]
    /// so `min(opened_round)` and all attempts are preserved without loss (App. D.1),
    /// while ensuring every distinct root-cause entry has a unique non-colliding ID.
    pub fn merge_duplicate_root_causes(&mut self) -> Result<()> {
        let existing_problems = std::mem::take(&mut self.problems);
        let mut max_p_num: u64 = existing_problems
            .iter()
            .filter_map(|p| {
                p.id.trim()
                    .strip_prefix('P')
                    .or_else(|| p.id.trim().strip_prefix('p'))
                    .and_then(|n| n.parse::<u64>().ok())
            })
            .max()
            .unwrap_or(0);
        let mut merged_list: Vec<SimProblemEntry> = Vec::with_capacity(existing_problems.len());
        let mut index_by_norm: BTreeMap<String, usize> = BTreeMap::new();
        let mut used_ids: BTreeSet<String> = BTreeSet::new();

        for mut entry in existing_problems {
            entry.name = normalize_root_cause(&entry.name);
            if entry.name.is_empty() {
                continue;
            }
            if let Some(&existing_idx) = index_by_norm.get(&entry.name) {
                let core_a = merged_list[existing_idx].to_core_record();
                let core_b = entry.to_core_record();
                let verified = merge_identical_problem_entries(&core_a, &core_b)
                    .map_err(|r| map_sim_refusal(r, "merging identical root causes"))?;
                debug_assert_eq!(
                    verified.attempts.len(),
                    merged_list[existing_idx].attempts.len() + entry.attempts.len()
                );
                merged_list[existing_idx].opened_round = verified.opened_round;
                merged_list[existing_idx].attempts.extend(entry.attempts);
            } else {
                let idx = merged_list.len();
                index_by_norm.insert(entry.name.clone(), idx);
                let trimmed_id = entry.id.trim().to_string();
                let needs_fresh_id =
                    trimmed_id.is_empty() || used_ids.contains(&trimmed_id.to_ascii_lowercase());
                if needs_fresh_id {
                    loop {
                        max_p_num = max_p_num.saturating_add(1);
                        let candidate = format!("P{max_p_num}");
                        if !used_ids.contains(&candidate.to_ascii_lowercase()) {
                            entry.id = candidate;
                            break;
                        }
                    }
                } else {
                    entry.id = trimmed_id;
                }
                used_ids.insert(entry.id.to_ascii_lowercase());
                merged_list.push(entry);
            }
        }
        self.problems = merged_list;
        Ok(())
    }

    /// Append an accepted (or explicitly backfilled) attempt to a cited or
    /// identical-root-cause problem entry, or open a new entry (§3.2, App. D.1).
    pub fn record_attempt(
        &mut self,
        input: SimRecordInput,
        memory: Option<&MemoryStore>,
    ) -> Result<String> {
        let root_cause = normalize_root_cause(&input.root_cause);
        if root_cause.is_empty() {
            return Err(RuntimeError::Verification(
                "SIM root_cause diagnosis cannot be empty".into(),
            ));
        }
        let what = input.what.trim().to_string();
        if what.is_empty() {
            return Err(RuntimeError::Verification(
                "SIM modification description (`what`) cannot be empty".into(),
            ));
        }
        if (input.total == 0 && input.passed > 0) || (input.total > 0 && input.passed > input.total)
        {
            return Err(map_sim_refusal(
                SimRefusal::InvalidTrialCounts,
                format!(
                    "passed ({}) invalid for total ({})",
                    input.passed, input.total
                ),
            ));
        }

        // Reconcile `fixed` and `missed` deterministically against `predicted`
        // and reject contradictory overlapping `fixed` / `missed` task IDs.
        let mut predicted_clean: Vec<String> = Vec::new();
        for p in &input.predicted {
            let t = p.trim();
            if !t.is_empty() && !predicted_clean.iter().any(|x| x == t) {
                predicted_clean.push(t.to_string());
            }
        }
        let fixed_set: BTreeSet<String> = input
            .fixed
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let missed_input_set: BTreeSet<String> = input
            .missed
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let overlap: Vec<&String> = fixed_set.intersection(&missed_input_set).collect();
        if !overlap.is_empty() {
            return Err(RuntimeError::Verification(format!(
                "SIM attempt has overlapping fixed and missed tasks: {:?}",
                overlap
            )));
        }
        let mut fixed_clean = Vec::new();
        let mut missed_clean = Vec::new();
        if !predicted_clean.is_empty() {
            for task_id in &predicted_clean {
                if fixed_set.contains(task_id) {
                    fixed_clean.push(task_id.clone());
                } else {
                    missed_clean.push(task_id.clone());
                }
            }
        } else {
            fixed_clean.extend(fixed_set);
            for m in &input.missed {
                let t = m.trim();
                if !t.is_empty() && !missed_clean.iter().any(|x| x == t) {
                    missed_clean.push(t.to_string());
                }
            }
        }

        let diff_handle = match (memory, input.diff_text.as_deref()) {
            (Some(store), Some(diff)) if !diff.trim().is_empty() => {
                Some(store.put_receipt(diff.as_bytes())?.handle)
            }
            _ => None,
        };

        let attempt = SimAttempt {
            round: input.round,
            sample: input.sample,
            accepted: input.accepted,
            backfilled: input.backfilled,
            what,
            rationale: input.rationale.trim().to_string(),
            files: input
                .files
                .into_iter()
                .map(|f| f.trim().to_string())
                .filter(|f| !f.is_empty())
                .collect(),
            predicted: predicted_clean,
            fixed: fixed_clean,
            missed: missed_clean,
            passed: input.passed,
            total: input.total,
            domain: input.domain.trim().to_string(),
            benchmark: input.benchmark.trim().to_string(),
            policy: input.policy.trim().to_string(),
            stage: input.stage.trim().to_string(),
            diff_handle,
        };

        // Match order (Appendix D.1):
        // 1. Explicit `cited_problem_id` matching an existing entry `id`.
        // 2. Deterministic identical normalized root-cause text.
        // 3. Otherwise open a new problem entry.
        let matched_idx = input
            .cited_problem_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .and_then(|cited| {
                self.problems
                    .iter()
                    .position(|p| p.id.eq_ignore_ascii_case(cited))
            })
            .or_else(|| {
                self.problems
                    .iter()
                    .position(|p| normalize_root_cause(&p.name) == root_cause)
            });

        if let Some(idx) = matched_idx {
            self.problems[idx].attempts.push(attempt);
            Ok(self.problems[idx].id.clone())
        } else {
            let id = self.next_problem_id();
            let opened_round = input.opened_round_hint.unwrap_or(input.round);
            self.problems.push(SimProblemEntry {
                id: id.clone(),
                name: root_cause,
                opened_round,
                attempts: vec![attempt],
            });
            Ok(id)
        }
    }

    /// Find an entry by exact ID (`P3`) or case-insensitive root-cause substring.
    pub fn find_entry(&self, query: &str) -> Option<&SimProblemEntry> {
        let q = query.trim();
        if q.is_empty() {
            return None;
        }
        if let Some(exact) = self.problems.iter().find(|p| p.id.eq_ignore_ascii_case(q)) {
            return Some(exact);
        }
        let needle = q.to_ascii_lowercase();
        self.problems
            .iter()
            .find(|p| p.name.to_ascii_lowercase().contains(&needle))
    }
}

// ---------------------------------------------------------------------------
// Profile / File-Backed SIM Store (Zero-Cost Until Accessed)
// ---------------------------------------------------------------------------

/// On-demand file store for [`SimDocument`] and durable CRSI run reports.
///
/// Layout under `<state_dir>`:
/// ```text
/// <state_dir>/sim/sim.json
/// <state_dir>/sim/runs/<run_id>.json
/// ```
#[derive(Debug, Clone)]
pub struct SimStore {
    root: PathBuf,
}

impl SimStore {
    /// Construct a lightweight handle without touching the filesystem so
    /// `MorpheusEngine::open` adds zero startup `stat`/`mkdir` syscalls.
    pub fn new(state_dir: impl AsRef<Path>) -> Self {
        Self {
            root: state_dir.as_ref().join("sim"),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn default_sim_path(&self) -> PathBuf {
        self.root.join("sim.json")
    }

    pub fn runs_dir(&self) -> PathBuf {
        self.root.join("runs")
    }

    pub fn exists(&self) -> bool {
        self.default_sim_path().is_file()
    }

    pub fn load(&self) -> Result<SimDocument> {
        Self::load_from(&self.default_sim_path())
    }

    pub fn load_from(path: &Path) -> Result<SimDocument> {
        if !path.exists() {
            return Ok(SimDocument::new());
        }
        let raw = std::fs::read_to_string(path)?;
        if raw.trim().is_empty() {
            return Ok(SimDocument::new());
        }
        let mut doc: SimDocument = serde_json::from_str(&raw)?;
        if doc.schema_version != SIM_SCHEMA_VERSION {
            return Err(RuntimeError::Verification(format!(
                "unsupported SIM schema_version {} (expected {SIM_SCHEMA_VERSION})",
                doc.schema_version
            )));
        }
        doc.merge_duplicate_root_causes()?;
        Ok(doc)
    }

    pub fn save(&self, doc: &SimDocument) -> Result<PathBuf> {
        let path = self.default_sim_path();
        Self::save_to(&path, doc)?;
        Ok(path)
    }

    pub fn save_to(path: &Path, doc: &SimDocument) -> Result<()> {
        let mut clean = doc.clone();
        clean.merge_duplicate_root_causes()?;
        let mut bytes = serde_json::to_vec_pretty(&clean)?;
        bytes.push(b'\n');
        atomic_write_bytes(path, &bytes)
    }

    pub fn clear(&self, backup_memory: Option<&MemoryStore>) -> Result<Option<String>> {
        let path = self.default_sim_path();
        if !path.exists() {
            return Ok(None);
        }
        let backup_handle = if let Some(mem) = backup_memory {
            let bytes = std::fs::read(&path)?;
            Some(mem.put_receipt(&bytes)?.handle)
        } else {
            None
        };
        std::fs::remove_file(&path)?;
        Ok(backup_handle)
    }

    pub fn save_run_report(&self, report: &CrsiRunReport) -> Result<PathBuf> {
        let run_id = report.run_id.trim();
        let valid_run_id = !run_id.is_empty()
            && run_id.len() <= 128
            && run_id != "."
            && run_id != ".."
            && !run_id.contains("..")
            && run_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if !valid_run_id {
            return Err(RuntimeError::Verification(format!(
                "invalid CRSI run_id '{run_id}': must be a single safe filename segment"
            )));
        }
        let path = self.runs_dir().join(format!("{run_id}.json"));
        let mut bytes = serde_json::to_vec_pretty(report)?;
        bytes.push(b'\n');
        atomic_write_bytes(&path, &bytes)?;
        Ok(path)
    }
}

// ---------------------------------------------------------------------------
// Condition-Projected SIM Prompt Rendering (§3.2, §3.3, Appendix D.2)
// ---------------------------------------------------------------------------

/// Return the verified projection summary for `(condition, doc)`.
pub fn sim_projection_summary(condition: SimCondition, doc: &SimDocument) -> SimProjectionSummary {
    let core_entries = doc.to_core_records();
    project_condition(condition, &core_entries)
}

/// Render the optimizer-facing SIM prompt block conditioned by [`SimCondition`]
/// (§3.2, §3.3, Appendix C.3, Appendix D.2).
///
/// - `ColdStart` and `HarnessTransfer` emit an empty string.
/// - `ProblemOnly` emits root causes only (omitting modifications, rationales,
///   predicted/observed outcomes, and provenance).
/// - `FullSim` emits all entries and all attempts without retrieval truncation,
///   prefaced by Appendix D.2's 8 Continual RSI guidance rules.
pub fn render_sim_prompt_block(condition: SimCondition, doc: &SimDocument) -> String {
    let summary = sim_projection_summary(condition, doc);
    if summary.visible_problems == 0 {
        return String::new();
    }

    let mut out = String::new();
    if !summary.exposes_outcomes_and_provenance {
        out.push_str("<self_improvement_memory mode=\"problem_only\">\n");
        out.push_str(
            "Prior harness problem diagnoses (root causes only; modifications and outcomes omitted):\n",
        );
        for entry in &doc.problems {
            let _ = writeln!(
                out,
                "- [{}] (opened round {}): {}",
                entry.id, entry.opened_round, entry.name
            );
        }
        out.push_str("</self_improvement_memory>\n");
        return out;
    }

    out.push_str("<self_improvement_memory mode=\"full\">\n");
    out.push_str(
        "Continual Recursive Self-Improvement (SIM) Guidance (arXiv:2611.18856v2 Appendix D.2):\n",
    );
    out.push_str(
        "1. Treat entries as prior experience, with flexibility to choose a different edit.\n",
    );
    out.push_str("2. Check the domain, benchmark, and model behind each entry.\n");
    out.push_str("3. Start with an existing diagnosis when it explains the current failure.\n");
    out.push_str(
        "4. Reuse the rationale and reassess the edit after a benchmark or model change.\n",
    );
    out.push_str(
        "5. Revise, replace, or override a harness modification when new evidence warrants it.\n",
    );
    out.push_str("6. Revisit a tested direction only when new evidence justifies it.\n");
    out.push_str(
        "7. Create a new problem entry when existing diagnoses do not explain the failure.\n",
    );
    out.push_str("8. Give task-specific evidence more weight in similar settings and less when both benchmark and model change.\n\n");
    let accepted_attempts: usize = doc
        .problems
        .iter()
        .flat_map(|p| p.attempts.iter())
        .filter(|a| a.accepted)
        .count();
    let total_attempts = doc.total_attempts();
    if accepted_attempts == total_attempts {
        let _ = writeln!(
            out,
            "Recorded Problems ({} entries, {} selected attempts):",
            summary.visible_problems, summary.visible_attempts
        );
    } else {
        let _ = writeln!(
            out,
            "Recorded Problems ({} entries, {} accepted / {} total recorded attempts):",
            summary.visible_problems, accepted_attempts, total_attempts
        );
    }

    for entry in &doc.problems {
        let (realized, predicted_total) = entry.prediction_counts();
        let _ = writeln!(
            out,
            "\n[{}] Root cause (opened round {}, realized predictions {}/{}): {}",
            entry.id, entry.opened_round, realized, predicted_total, entry.name
        );
        for att in &entry.attempts {
            let mut prov = Vec::new();
            if !att.accepted {
                prov.push("accepted=false (failed/rejected)".to_string());
            }
            if !att.stage.is_empty() {
                prov.push(format!("stage={}", att.stage));
            }
            if !att.domain.is_empty() {
                prov.push(format!("domain={}", att.domain));
            }
            if !att.benchmark.is_empty() {
                prov.push(format!("benchmark={}", att.benchmark));
            }
            if !att.policy.is_empty() {
                prov.push(format!("policy={}", att.policy));
            }
            prov.push(format!("round={}", att.round));
            if att.sample > 0 {
                prov.push(format!("sample={}", att.sample));
            }
            if att.backfilled {
                prov.push("backfilled=true".to_string());
            }
            let score_str = if att.total > 0 {
                format!(
                    "{}/{} ({:.2}%)",
                    att.passed,
                    att.total,
                    score_percentage_2dp(att.passed, att.total)
                )
            } else {
                "unscored".to_string()
            };
            let _ = writeln!(
                out,
                "  - Attempt [{}] · evolve {}",
                prov.join(", "),
                score_str
            );
            let _ = writeln!(out, "    Modification: {}", att.what);
            if !att.rationale.is_empty() {
                let _ = writeln!(out, "    Rationale: {}", att.rationale);
            }
            if !att.files.is_empty() {
                let _ = writeln!(out, "    Files: {}", att.files.join(", "));
            }
            let pred_str = if att.predicted.is_empty() {
                "none".to_string()
            } else {
                att.predicted.join(", ")
            };
            let fixed_str = if att.fixed.is_empty() {
                "none".to_string()
            } else {
                att.fixed.join(", ")
            };
            let missed_str = if att.missed.is_empty() {
                "none".to_string()
            } else {
                att.missed.join(", ")
            };
            let _ = writeln!(
                out,
                "    Outcomes: predicted=[{pred_str}] · fixed=[{fixed_str}] · missed=[{missed_str}]"
            );
            if let Some(handle) = &att.diff_handle {
                let _ = writeln!(out, "    Diff handle: {handle}");
            }
        }
    }
    out.push_str("</self_improvement_memory>\n");
    out
}

/// Bounded cross-harness / cross-model SIM continuity summary attached to a
/// sealed [`crate::handoff::HandoffPacket`] when `doc.problems` is non-empty.
pub fn render_sim_handoff_summary(
    doc: &SimDocument,
    source_harness: &str,
    target_harness: &str,
) -> Option<String> {
    if doc.problems.is_empty() {
        return None;
    }
    let mut out = String::new();
    let cross_harness = !source_harness
        .trim()
        .eq_ignore_ascii_case(target_harness.trim());
    let _ = writeln!(
        out,
        "Self-Improvement Memory ({} diagnoses, {} attempts{}):",
        doc.problems.len(),
        doc.total_attempts(),
        if cross_harness {
            " · reassess model-specific thresholds/parsers on target harness"
        } else {
            ""
        }
    );
    for entry in &doc.problems {
        let (realized, pred_total) = entry.prediction_counts();
        let last_info = entry
            .attempts
            .last()
            .map(|att| {
                let policy = if att.policy.is_empty() {
                    "-"
                } else {
                    att.policy.as_str()
                };
                let rationale = if att.rationale.is_empty() {
                    att.what.as_str()
                } else {
                    att.rationale.as_str()
                };
                format!("last policy={policy} · {rationale}")
            })
            .unwrap_or_else(|| "no attempts".to_string());
        let line = format!(
            "- [{}] {} (fixed {}/{}{}) :: {}\n",
            entry.id,
            entry.name,
            realized,
            pred_total,
            if entry.has_unresolved_predictions() {
                ", unresolved predictions remain"
            } else {
                ""
            },
            last_info
        );
        if out.chars().count() + line.chars().count() + 64 > MAX_SIM_HANDOFF_SUMMARY_CHARS {
            out.push_str("- ... (retrieve full SIM JSON via sim_receipt handle)\n");
            break;
        }
        out.push_str(&line);
    }
    Some(out.trim_end().to_string())
}

/// Bounded SIM history block for `/ask` isolated bug-fix worker prompts.
pub fn render_sim_ask_context(doc: &SimDocument) -> Option<String> {
    if doc.problems.is_empty() {
        return None;
    }
    let full = render_sim_prompt_block(SimCondition::FullSim, doc);
    if full.chars().count() <= MAX_SIM_ASK_CONTEXT_CHARS {
        return Some(full);
    }
    let mut clamped: String = full.chars().take(MAX_SIM_ASK_CONTEXT_CHARS - 64).collect();
    clamped.push_str(
        "\n... [SIM truncated; inspect `morpheus sim list`]\n</self_improvement_memory>\n",
    );
    Some(clamped)
}

// ---------------------------------------------------------------------------
// Editable Harness Surface Allowlist & Byte-Exact Workspace Rollback
// ---------------------------------------------------------------------------

const DEFAULT_EDITABLE_EXACT_FILES: &[&str] = &[
    "AGENTS.md",
    "AGENTS.local.md",
    "CLAUDE.md",
    "CLAUDE.local.md",
    ".claude/CLAUDE.md",
    "GEMINI.md",
    ".cursorrules",
    ".github/copilot-instructions.md",
    ".morpheus/hooks.json",
    ".agents/hooks.json",
];

const DEFAULT_EDITABLE_DIR_PREFIXES: &[&str] = &[
    ".morpheus/profiles",
    ".morpheus/commands",
    ".agents/skills",
    ".claude/skills",
];

/// Any path targeting the formally verified TCB kernel crate (`morpheus-core`)
/// is unconditionally frozen, even if a suite manifest lists `morpheus-core`
/// inside `editable_paths`.
fn is_forbidden_tcb_path(normalized: &str) -> bool {
    normalized == "morpheus-core" || normalized.starts_with("morpheus-core/")
}

fn is_allowlisted_path(normalized: &str, extra_allowlist: &[String]) -> bool {
    let allowed_default = DEFAULT_EDITABLE_EXACT_FILES.contains(&normalized)
        || DEFAULT_EDITABLE_DIR_PREFIXES.iter().any(|prefix| {
            normalized
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
        });

    let allowed_extra = extra_allowlist.iter().any(|entry| {
        let norm_entry = entry.trim().replace('\\', "/");
        let norm_entry = norm_entry
            .strip_prefix("./")
            .unwrap_or(&norm_entry)
            .trim_end_matches('/');
        if norm_entry.is_empty() {
            return false;
        }
        normalized == norm_entry
            || normalized
                .strip_prefix(norm_entry)
                .is_some_and(|rest| rest.starts_with('/'))
    });

    allowed_default || allowed_extra
}

fn check_normalized_path_policy(normalized: &str, extra_allowlist: &[String]) -> Result<()> {
    if normalized.split('/').any(|s| s == ".git") {
        return Err(RuntimeError::Verification(format!(
            "editable harness path '{normalized}' cannot target .git"
        )));
    }
    if is_forbidden_tcb_path(normalized) {
        return Err(RuntimeError::Verification(format!(
            "editable harness path '{normalized}' is inside frozen formal specification crate morpheus-core"
        )));
    }
    if !is_allowlisted_path(normalized, extra_allowlist) {
        return Err(RuntimeError::Verification(format!(
            "path '{normalized}' is outside allowed Morpheus harness surfaces and manifest `editable_paths`"
        )));
    }
    Ok(())
}

fn normalize_relative_path_buf(path: &Path) -> Result<String> {
    let mut segs = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    RuntimeError::Verification(format!(
                        "non-UTF8 path segment in '{}'",
                        path.display()
                    ))
                })?;
                segs.push(s);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(RuntimeError::Verification(format!(
                    "resolved path '{}' escapes workspace",
                    path.display()
                )));
            }
        }
    }
    if segs.is_empty() {
        return Err(RuntimeError::Verification(
            "editable harness path resolved to root".into(),
        ));
    }
    Ok(segs.join("/"))
}

/// Normalize a relative workspace path and reject `..`, absolute roots, `.git`,
/// frozen TCB kernel files (`morpheus-core/**`), and symlink escapes (both
/// outside `workspace` and intra-workspace symlink redirects outside the
/// editable allowlist).
pub fn validate_editable_harness_path(
    workspace: &Path,
    rel_path: &str,
    extra_allowlist: &[String],
) -> Result<String> {
    let canonical_ws = std::fs::canonicalize(workspace)?;
    validate_editable_harness_path_with_root(workspace, &canonical_ws, rel_path, extra_allowlist)
}

fn validate_editable_harness_path_with_root(
    workspace: &Path,
    canonical_ws: &Path,
    rel_path: &str,
    extra_allowlist: &[String],
) -> Result<String> {
    let trimmed = rel_path.trim().replace('\\', "/");
    let trimmed = trimmed.strip_prefix("./").unwrap_or(&trimmed);
    if trimmed.is_empty() {
        return Err(RuntimeError::Verification(
            "editable harness path cannot be empty".into(),
        ));
    }
    let candidate_rel = Path::new(trimmed);
    if candidate_rel.is_absolute() {
        return Err(RuntimeError::Verification(format!(
            "editable harness path '{trimmed}' must be workspace-relative"
        )));
    }
    let mut parts = Vec::new();
    for comp in candidate_rel.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    RuntimeError::Verification(format!("non-UTF8 path segment in '{trimmed}'"))
                })?;
                if s == ".git" {
                    return Err(RuntimeError::Verification(format!(
                        "editable harness path '{trimmed}' cannot target .git"
                    )));
                }
                parts.push(s);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(RuntimeError::Verification(format!(
                    "editable harness path '{trimmed}' escapes workspace via '..' or root"
                )));
            }
        }
    }
    if parts.is_empty() {
        return Err(RuntimeError::Verification(
            "editable harness path resolved to root".into(),
        ));
    }
    let normalized = parts.join("/");
    check_normalized_path_policy(&normalized, extra_allowlist)?;

    // Symlink containment check against canonical workspace root AND re-check
    // of resolved intra-workspace target against allowlist, `.git`, and TCB freeze.
    let mut probe = workspace.to_path_buf();
    for (idx, seg) in parts.iter().enumerate() {
        probe.push(seg);
        if let Ok(meta) = std::fs::symlink_metadata(&probe) {
            if meta.file_type().is_symlink() {
                let target = std::fs::canonicalize(&probe).map_err(|_| {
                    RuntimeError::Verification(format!(
                        "dangling symlink in editable harness path '{normalized}'"
                    ))
                })?;
                if !target.starts_with(canonical_ws) {
                    return Err(RuntimeError::Verification(format!(
                        "editable harness path '{normalized}' escapes workspace via symlink"
                    )));
                }
                if idx + 1 == parts.len() {
                    return Err(RuntimeError::Verification(format!(
                        "editable harness path '{normalized}' cannot target a symlink"
                    )));
                }
                // Intra-workspace directory symlink: resolve full target path and
                // re-enforce `.git`, TCB freeze, and editable allowlist on it!
                let mut resolved_full = target;
                for rem in &parts[idx + 1..] {
                    resolved_full.push(rem);
                }
                let rel_resolved = resolved_full.strip_prefix(canonical_ws).map_err(|_| {
                    RuntimeError::Verification(format!(
                        "editable harness path '{normalized}' escapes workspace via symlink"
                    ))
                })?;
                let resolved_norm = normalize_relative_path_buf(rel_resolved)?;
                check_normalized_path_policy(&resolved_norm, extra_allowlist)?;
            }
        }
    }

    Ok(normalized)
}

struct EditableSurfaceState {
    files: BTreeMap<String, Vec<u8>>,
    symlinks: Vec<String>,
    dirs: BTreeSet<String>,
}

/// Collect all currently existing editable harness files under `workspace` so
/// the Proposer can inspect them and [`HarnessSnapshot`] can restore them.
pub fn collect_editable_harness_files(
    workspace: &Path,
    extra_allowlist: &[String],
) -> Result<BTreeMap<String, Vec<u8>>> {
    Ok(collect_editable_surface_state(workspace, extra_allowlist)?.files)
}

fn collect_editable_surface_state(
    workspace: &Path,
    extra_allowlist: &[String],
) -> Result<EditableSurfaceState> {
    let canonical_ws = std::fs::canonicalize(workspace)?;
    let mut files = BTreeMap::new();
    let mut symlinks = Vec::new();
    let mut dirs = BTreeSet::new();

    for exact in DEFAULT_EDITABLE_EXACT_FILES {
        let full = workspace.join(exact);
        if let Ok(meta) = std::fs::symlink_metadata(&full) {
            if meta.file_type().is_symlink() {
                symlinks.push((*exact).to_string());
            } else if meta.is_file()
                && validate_editable_harness_path_with_root(
                    workspace,
                    &canonical_ws,
                    exact,
                    extra_allowlist,
                )
                .is_ok()
            {
                files.insert((*exact).to_string(), std::fs::read(&full)?);
            }
        }
    }
    for prefix in DEFAULT_EDITABLE_DIR_PREFIXES {
        collect_dir_recursive(
            workspace,
            &canonical_ws,
            &workspace.join(prefix),
            extra_allowlist,
            &mut files,
            &mut symlinks,
            &mut dirs,
        )?;
    }
    for extra in extra_allowlist {
        let clean = extra.trim().replace('\\', "/");
        let clean = clean
            .strip_prefix("./")
            .unwrap_or(&clean)
            .trim_end_matches('/');
        if clean.is_empty() || is_forbidden_tcb_path(clean) || clean.split('/').any(|s| s == ".git")
        {
            continue;
        }
        let full = workspace.join(clean);
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            symlinks.push(clean.to_string());
        } else if meta.is_file() {
            if let Ok(norm) = validate_editable_harness_path_with_root(
                workspace,
                &canonical_ws,
                clean,
                extra_allowlist,
            ) {
                files.insert(norm, std::fs::read(&full)?);
            }
        } else if meta.is_dir() {
            collect_dir_recursive(
                workspace,
                &canonical_ws,
                &full,
                extra_allowlist,
                &mut files,
                &mut symlinks,
                &mut dirs,
            )?;
        }
    }
    Ok(EditableSurfaceState {
        files,
        symlinks,
        dirs,
    })
}

fn collect_dir_recursive(
    workspace: &Path,
    canonical_ws: &Path,
    dir: &Path,
    extra_allowlist: &[String],
    out_files: &mut BTreeMap<String, Vec<u8>>,
    out_symlinks: &mut Vec<String>,
    out_dirs: &mut BTreeSet<String>,
) -> Result<()> {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return Ok(());
    };
    if meta.file_type().is_symlink() {
        if let Ok(rel) = dir.strip_prefix(workspace) {
            if let Some(rel_str) = rel.to_str() {
                out_symlinks.push(rel_str.replace('\\', "/"));
            }
        }
        return Ok(());
    }
    if !meta.is_dir() {
        return Ok(());
    }
    if let Ok(rel) = dir.strip_prefix(workspace) {
        if let Some(rel_str) = rel.to_str() {
            let norm = rel_str.replace('\\', "/");
            if !norm.is_empty() {
                out_dirs.insert(norm);
            }
        }
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            if let Ok(rel) = path.strip_prefix(workspace) {
                if let Some(rel_str) = rel.to_str() {
                    out_symlinks.push(rel_str.replace('\\', "/"));
                }
            }
            continue;
        }
        if ft.is_dir() {
            collect_dir_recursive(
                workspace,
                canonical_ws,
                &path,
                extra_allowlist,
                out_files,
                out_symlinks,
                out_dirs,
            )?;
        } else if ft.is_file() {
            if let Ok(rel) = path.strip_prefix(workspace) {
                if let Some(rel_str) = rel.to_str() {
                    if let Ok(norm) = validate_editable_harness_path_with_root(
                        workspace,
                        canonical_ws,
                        rel_str,
                        extra_allowlist,
                    ) {
                        out_files.insert(norm, std::fs::read(&path)?);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Byte-exact snapshot of editable harness files, optionally paired with a
/// non-invasive Morpheus Git checkpoint ref (`refs/morpheus/checkpoints/sim-crsi/*`).
#[derive(Debug, Clone)]
pub struct HarnessSnapshot {
    files: BTreeMap<String, Vec<u8>>,
    dirs: BTreeSet<String>,
    extra_allowlist: Vec<String>,
    pub git_checkpoint_id: Option<String>,
}

impl HarnessSnapshot {
    pub fn capture(
        workspace: &Path,
        extra_allowlist: &[String],
        checkpoint_label: Option<&str>,
    ) -> Result<Self> {
        let state = collect_editable_surface_state(workspace, extra_allowlist)?;
        let files = state.files;
        let dirs = state.dirs;
        let git_checkpoint_id = if let Some(label) = checkpoint_label {
            if git_repo_root(workspace).is_some() && has_git_head(workspace) {
                create_checkpoint(workspace, "sim-crsi", label)
                    .ok()
                    .map(|cp| cp.id)
            } else {
                None
            }
        } else {
            None
        };
        Ok(Self {
            files,
            dirs,
            extra_allowlist: extra_allowlist.to_vec(),
            git_checkpoint_id,
        })
    }

    pub fn files(&self) -> &BTreeMap<String, Vec<u8>> {
        &self.files
    }

    /// Deterministic SHA-256 fingerprint of all editable harness files.
    pub fn harness_sha256(&self) -> String {
        let mut buf = Vec::new();
        for (path, bytes) in &self.files {
            buf.extend_from_slice(path.as_bytes());
            buf.push(0);
            buf.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
            buf.extend_from_slice(bytes);
            buf.push(0xff);
        }
        sha256_hex(&buf)
    }

    pub fn harness_id64(&self) -> u64 {
        let hex = self.harness_sha256();
        let val = u64::from_str_radix(&hex[..16], 16).unwrap_or(1);
        if val == 0 {
            1
        } else {
            val
        }
    }

    /// Apply a candidate's validated file edits onto `workspace` atomically:
    /// all edit paths are validated before touching disk, and any mid-apply
    /// I/O error automatically rolls back to this snapshot.
    pub fn apply_edits(&self, workspace: &Path, edits: &[HarnessFileEdit]) -> Result<Vec<String>> {
        if edits.is_empty() {
            return Err(RuntimeError::Verification(
                "candidate proposal contains zero file edits".into(),
            ));
        }
        let canonical_ws = std::fs::canonicalize(workspace)?;
        // Phase 1: pre-validate every edit before writing any bytes to disk.
        let mut validated: Vec<(String, &HarnessFileEdit)> = Vec::with_capacity(edits.len());
        for edit in edits {
            let norm = validate_editable_harness_path_with_root(
                workspace,
                &canonical_ws,
                &edit.path,
                &self.extra_allowlist,
            )?;
            validated.push((norm, edit));
        }
        // Phase 2: apply validated edits; roll back on any I/O failure.
        let mut touched = Vec::with_capacity(validated.len());
        for (norm, edit) in validated {
            let target = workspace.join(&norm);
            let res: Result<()> = if edit.delete {
                if std::fs::symlink_metadata(&target)
                    .is_ok_and(|m| m.is_file() || m.file_type().is_symlink())
                {
                    std::fs::remove_file(&target)?;
                }
                Ok(())
            } else if self.files.get(&norm).map(Vec::as_slice) != Some(edit.content.as_bytes())
                || !target.is_file()
            {
                atomic_write_bytes(&target, edit.content.as_bytes())
            } else {
                Ok(())
            };
            if let Err(err) = res {
                let _ = self.restore(workspace);
                return Err(err);
            }
            if !touched.contains(&norm) {
                touched.push(norm);
            }
        }
        Ok(touched)
    }

    /// Restore `workspace` editable harness files back to this snapshot's exact
    /// byte state, removing any newly created files, planted symlinks, and
    /// empty newly created subdirectories.
    pub fn restore(&self, workspace: &Path) -> Result<()> {
        let EditableSurfaceState {
            files: current_files,
            symlinks: current_symlinks,
            dirs: current_dirs,
        } = collect_editable_surface_state(workspace, &self.extra_allowlist)?;
        for link in &current_symlinks {
            let full = workspace.join(link);
            let _ = std::fs::remove_file(&full);
        }
        for path in current_files.keys() {
            if !self.files.contains_key(path) {
                let full = workspace.join(path);
                let _ = std::fs::remove_file(&full);
            }
        }
        for (path, bytes) in &self.files {
            let full = workspace.join(path);
            let is_link =
                std::fs::symlink_metadata(&full).is_ok_and(|m| m.file_type().is_symlink());
            if is_link {
                let _ = std::fs::remove_file(&full);
            }
            let needs_write = is_link || current_files.get(path) != Some(bytes);
            if needs_write {
                atomic_write_bytes(&full, bytes)?;
            }
        }
        let mut extra_dirs: Vec<&String> = current_dirs
            .iter()
            .filter(|d| !self.dirs.contains(*d))
            .collect();
        extra_dirs.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| b.cmp(a)));
        for dir in extra_dirs {
            let _ = std::fs::remove_dir(workspace.join(dir));
        }
        Ok(())
    }

    /// Render a compact summary of changes between `self` and `after` for
    /// receipt storage and ordinary target-run history `H_{r-1}`.
    pub fn render_diff_summary(&self, after: &HarnessSnapshot) -> String {
        let mut all_paths: BTreeSet<&String> = self.files.keys().collect();
        all_paths.extend(after.files.keys());
        let mut out = String::new();
        for path in all_paths {
            match (self.files.get(path), after.files.get(path)) {
                (None, Some(new_bytes)) => {
                    let _ = writeln!(out, "+++ {path} (created, {} bytes)", new_bytes.len());
                    out.push_str(&String::from_utf8_lossy(new_bytes));
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
                (Some(old_bytes), None) => {
                    let _ = writeln!(out, "--- {path} (deleted, was {} bytes)", old_bytes.len());
                }
                (Some(old_bytes), Some(new_bytes)) if old_bytes != new_bytes => {
                    let _ = writeln!(
                        out,
                        "~~~ {path} ({} -> {} bytes)",
                        old_bytes.len(),
                        new_bytes.len()
                    );
                    out.push_str(&String::from_utf8_lossy(new_bytes));
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
                _ => {}
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Task Suite Manifest, Deterministic Split & Firewall (§3.1, Appendix B.2)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrsiSplitTag {
    Evolve,
    HeldOut,
}

/// One benchmark task inside a [`CrsiSuiteManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrsiTaskSpec {
    pub id: String,
    /// Explicit split assignment; when omitted, `partition_tasks_deterministic`
    /// assigns tasks uniformly via seeded SplitMix64 shuffle (Appendix B.2).
    #[serde(default)]
    pub split: Option<CrsiSplitTag>,
    /// Optional task description / prompt passed to the task-solving policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Frozen deterministic verifier command (`argv[0]` + `argv[1..]`, no shell).
    pub verify_argv: Vec<String>,
    /// Optional per-rollout verifier timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

fn default_rollouts_per_task() -> u32 {
    1
}

fn default_split_seed() -> u64 {
    0x2611_1885_6002_u64
}

/// Task suite manifest for a Continual RSI run (`morpheus sim evolve --suite`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrsiSuiteManifest {
    pub domain: String,
    pub benchmark: String,
    #[serde(default = "default_rollouts_per_task")]
    pub rollouts_per_task: u32,
    #[serde(default = "default_split_seed")]
    pub split_seed: u64,
    #[serde(default)]
    pub editable_paths: Vec<String>,
    pub tasks: Vec<CrsiTaskSpec>,
}

/// SplitMix64 PRNG for deterministic, reproducible uniform task partitioning.
#[derive(Debug, Clone)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// Partition `tasks` into disjoint `(evolve_tasks, held_out_tasks)` sets.
///
/// Honors explicit `task.split` tags first. Unassigned tasks are shuffled
/// uniformly with `seed` (Fisher-Yates over SplitMix64) and divided into halves
/// following Appendix B.2 & Table 4: when total unassigned `n > 1` is odd, the
/// evolve half takes the even integer in `{floor(n/2), ceil(n/2)}` (e.g.,
/// `89 -> 44/45`, `65 -> 32/33`, `67 -> 34/33`, `47 -> 24/23`).
/// Validates disjointness and non-emptiness through [`morpheus_core::validate_task_splits`].
pub fn partition_tasks_deterministic(
    tasks: &[CrsiTaskSpec],
    seed: u64,
) -> Result<(Vec<CrsiTaskSpec>, Vec<CrsiTaskSpec>)> {
    if tasks.is_empty() {
        return Err(map_sim_refusal(
            SimRefusal::EmptyEvolveSplit,
            "suite manifest contains zero tasks",
        ));
    }
    let mut seen_ids = BTreeSet::new();
    let mut evolve = Vec::new();
    let mut held_out = Vec::new();
    let mut unassigned = Vec::new();

    for task in tasks {
        let id = task.id.trim();
        if id.is_empty() {
            return Err(RuntimeError::Verification(
                "task id in CRSI suite cannot be empty".into(),
            ));
        }
        if !seen_ids.insert(id.to_string()) {
            return Err(RuntimeError::Verification(format!(
                "duplicate task id '{id}' in CRSI suite"
            )));
        }
        if task.verify_argv.is_empty() || task.verify_argv[0].trim().is_empty() {
            return Err(RuntimeError::Verification(format!(
                "task '{id}' must specify a non-empty deterministic `verify_argv`"
            )));
        }
        match task.split {
            Some(CrsiSplitTag::Evolve) => evolve.push(task.clone()),
            Some(CrsiSplitTag::HeldOut) => held_out.push(task.clone()),
            None => unassigned.push(task.clone()),
        }
    }

    if !unassigned.is_empty() {
        let mut rng = SplitMix64(seed);
        for i in (1..unassigned.len()).rev() {
            let j = (rng.next_u64() as usize) % (i + 1);
            unassigned.swap(i, j);
        }
        let n = unassigned.len();
        let evolve_count = if n == 1 {
            1
        } else if n % 2 == 0 {
            n / 2
        } else {
            let half = n / 2;
            if half % 2 == 0 {
                half
            } else {
                half + 1
            }
        };
        for (idx, mut task) in unassigned.into_iter().enumerate() {
            if idx < evolve_count {
                task.split = Some(CrsiSplitTag::Evolve);
                evolve.push(task);
            } else {
                task.split = Some(CrsiSplitTag::HeldOut);
                held_out.push(task);
            }
        }
    }

    // Build chunked 64-bit masks across all unique task IDs and verify
    // disjointness + non-empty evolve split through `morpheus_core`.
    let all_ids: Vec<String> = evolve
        .iter()
        .map(|t| t.id.clone())
        .chain(held_out.iter().map(|t| t.id.clone()))
        .collect();
    let evolve_ids: BTreeSet<&str> = evolve.iter().map(|t| t.id.as_str()).collect();
    let held_ids: BTreeSet<&str> = held_out.iter().map(|t| t.id.as_str()).collect();

    if evolve_ids.is_empty() {
        validate_task_splits(0, 1).map_err(|r| map_sim_refusal(r, "evolve split is empty"))?;
    }
    for chunk in all_ids.chunks(64) {
        let mut e_mask = 0u64;
        let mut h_mask = 0u64;
        for (bit, id) in chunk.iter().enumerate() {
            if evolve_ids.contains(id.as_str()) {
                e_mask |= 1u64 << bit;
            }
            if held_ids.contains(id.as_str()) {
                h_mask |= 1u64 << bit;
            }
        }
        if e_mask != 0 {
            validate_task_splits(e_mask, h_mask)
                .map_err(|r| map_sim_refusal(r, "evolve/held_out task split overlap"))?;
        } else if (e_mask & h_mask) != 0 {
            return Err(map_sim_refusal(
                SimRefusal::SplitOverlap,
                "evolve/held_out task split overlap",
            ));
        }
    }

    Ok((evolve, held_out))
}

// ---------------------------------------------------------------------------
// Evaluation Types (Strict Evolve Feedback vs Redacted Held-Out Score)
// ---------------------------------------------------------------------------

/// Result of one rollout of one task. Infrastructure errors stay in the
/// denominator and score zero (`passed: false`, Appendix B.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RolloutOutcome {
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub trace_excerpt: String,
    pub duration_ms: u64,
}

/// Per-task feedback on the **evolve** split (`F_{r-1}` / `\tilde{F}_r`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvolveTaskFeedback {
    pub task_id: String,
    pub passed_rollouts: u64,
    pub total_rollouts: u64,
    pub sample_failure_trace: String,
}

impl EvolveTaskFeedback {
    /// True when the task passed all allocated rollouts (or majority when >0;
    /// for prediction reconciliation, a task counts as fixed when every rollout
    /// succeeded or when `passed_rollouts * 2 > total_rollouts`? Wait: let's
    /// check §B.3 & §F.1.1 / §F.2.1! In §F.1.1 & §F.2.1, rollouts went from
    /// 1/5 to 5/5; for `k=1` rollout, `passed_rollouts == total_rollouts` and
    /// `passed_rollouts > 0` coincide! Requiring `passed_rollouts == total_rollouts`
    /// ensures deterministic full task verification!).
    pub fn all_rollouts_passed(&self) -> bool {
        self.total_rollouts > 0 && self.passed_rollouts == self.total_rollouts
    }
}

/// Complete evolve-set evaluation feedback admitted to Proposer & Selector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvolveFeedback {
    pub passed_trials: u64,
    pub total_trials: u64,
    pub score_pct: f64,
    pub tasks: Vec<EvolveTaskFeedback>,
}

impl EvolveFeedback {
    pub fn failing_task_ids(&self) -> Vec<String> {
        self.tasks
            .iter()
            .filter(|t| !t.all_rollouts_passed())
            .map(|t| t.task_id.clone())
            .collect()
    }

    pub fn passing_task_ids(&self) -> BTreeSet<String> {
        self.tasks
            .iter()
            .filter(|t| t.all_rollouts_passed())
            .map(|t| t.task_id.clone())
            .collect()
    }
}

/// Redacted held-out evaluation score (`D_eval`, Appendix B.2).
///
/// By construction this struct carries **no** trajectories, stdout/stderr, or
/// per-task pass/fail breakdowns, and is never passed to [`CrsiOptimizer`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct HeldOutScoreOnly {
    pub passed_trials: u64,
    pub total_trials: u64,
    pub score_pct: f64,
}

/// Reconcile pre-evaluation `predicted_tasks` against an evolve evaluation
/// using the Verus-verified [`morpheus_core::reconcile_predictions`] gate.
pub fn reconcile_task_predictions_verified(
    evolve_tasks: &[CrsiTaskSpec],
    held_out_tasks: &[CrsiTaskSpec],
    predicted_tasks: &[String],
    feedback: &EvolveFeedback,
) -> Result<(Vec<String>, Vec<String>)> {
    let evolve_index: BTreeMap<&str, usize> = evolve_tasks
        .iter()
        .enumerate()
        .map(|(i, t)| (t.id.as_str(), i))
        .collect();
    let held_set: BTreeSet<&str> = held_out_tasks.iter().map(|t| t.id.as_str()).collect();

    let mut clean_predicted = Vec::new();
    for raw in predicted_tasks {
        let id = raw.trim();
        if id.is_empty() {
            continue;
        }
        if held_set.contains(id) || !evolve_index.contains_key(id) {
            // Trigger the exact `morpheus_core` refusal path (`PredictedOutsideEvolve`).
            let _ = reconcile_predictions(0b01, 0b10, 0b10, 0b01, 1, 1).map_err(|r| {
                map_sim_refusal(r, format!("predicted task '{id}' is not in evolve split"))
            })?;
        }
        if !clean_predicted.iter().any(|x| x == id) {
            clean_predicted.push(id.to_string());
        }
    }

    let passing = feedback.passing_task_ids();
    let mut fixed = Vec::new();
    let mut missed = Vec::new();

    // Verify in 63-bit chunks (reserving bit 63 for held-out sentinel when non-empty)
    // through `morpheus_core::reconcile_predictions`.
    for chunk in evolve_tasks.chunks(63) {
        let mut evolve_mask = 0u64;
        let held_mask = if held_out_tasks.is_empty() {
            0u64
        } else {
            1u64 << 63
        };
        let mut pred_mask = 0u64;
        let mut pass_mask = 0u64;

        for (bit, task) in chunk.iter().enumerate() {
            evolve_mask |= 1u64 << bit;
            if clean_predicted.iter().any(|p| p == &task.id) {
                pred_mask |= 1u64 << bit;
            }
            if passing.contains(&task.id) {
                pass_mask |= 1u64 << bit;
            }
        }

        let verified = reconcile_predictions(
            evolve_mask,
            held_mask,
            pred_mask,
            pass_mask,
            feedback.passed_trials,
            feedback.total_trials.max(1),
        )
        .map_err(|r| map_sim_refusal(r, "prediction reconciliation failed"))?;

        for (bit, task) in chunk.iter().enumerate() {
            let mask = 1u64 << bit;
            if (verified.fixed_mask & mask) != 0 {
                fixed.push(task.id.clone());
            } else if (verified.missed_mask & mask) != 0 {
                missed.push(task.id.clone());
            }
        }
    }

    // Preserve the caller's `clean_predicted` ordering in `fixed` and `missed`.
    let fixed_set: BTreeSet<String> = fixed.into_iter().collect();
    let missed_set: BTreeSet<String> = missed.into_iter().collect();
    let ordered_fixed: Vec<String> = clean_predicted
        .iter()
        .filter(|id| fixed_set.contains(*id))
        .cloned()
        .collect();
    let ordered_missed: Vec<String> = clean_predicted
        .iter()
        .filter(|id| missed_set.contains(*id))
        .cloned()
        .collect();
    Ok((ordered_fixed, ordered_missed))
}

// ---------------------------------------------------------------------------
// Proposer, Evaluator, and Selector Contracts (§3.1 - §3.3)
// ---------------------------------------------------------------------------

/// One file modification inside a [`CandidateProposal`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessFileEdit {
    pub path: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub delete: bool,
}

/// One candidate harness edit `H_r^{(k)}` generated by the Proposer (§3.1, §3.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateProposal {
    #[serde(default)]
    pub cited_problem_id: Option<String>,
    pub root_cause: String,
    pub what: String,
    #[serde(default)]
    pub rationale: String,
    /// Tasks in `D_evolve` predicted to be fixed *before* evaluation (§3.2).
    #[serde(default)]
    pub predicted_tasks: Vec<String>,
    pub edits: Vec<HarnessFileEdit>,
}

/// Ordinary within-run round summary `H_{r-1}` available under all 4 conditions
/// (§3.1, Appendix C.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrsiRoundRecord {
    pub round: u64,
    pub candidates_proposed: usize,
    pub candidates_screened_in: usize,
    pub selected_sample: Option<u64>,
    pub selected_problem_id: Option<String>,
    pub selected_what: Option<String>,
    pub evolve_passed: u64,
    pub evolve_total: u64,
    pub evolve_score_pct: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_summary: Option<String>,
}

/// Inputs visible to the Proposer at round `r` (strictly evolve-only!).
pub struct CrsiProposeContext<'a> {
    pub round: u64,
    pub max_rounds: u64,
    pub max_candidates: usize,
    pub condition: SimCondition,
    pub domain: &'a str,
    pub benchmark: &'a str,
    pub policy: &'a str,
    pub sim_prompt_block: &'a str,
    pub current_harness_files: &'a BTreeMap<String, Vec<u8>>,
    pub evolve_feedback: &'a EvolveFeedback,
    pub run_history: &'a [CrsiRoundRecord],
}

/// Inputs visible to the pre-execution Screener at round `r` (§3.1).
pub struct CrsiScreenContext<'a> {
    pub round: u64,
    pub condition: SimCondition,
    pub sim_prompt_block: &'a str,
    pub baseline_evolve: &'a EvolveFeedback,
    pub workspace: &'a Path,
    pub extra_allowlist: &'a [String],
}

/// Evaluated candidate `(H_r^{(k)}, \tilde{F}_r^{(k)})` presented to Selector.
#[derive(Debug, Clone)]
pub struct EvaluatedCandidate {
    pub proposal_index: usize,
    pub sample_number: u64,
    pub proposal: CandidateProposal,
    pub touched_files: Vec<String>,
    pub diff_summary: String,
    pub evolve_feedback: EvolveFeedback,
    pub fixed_tasks: Vec<String>,
    pub missed_tasks: Vec<String>,
    pub score_vs_baseline: ScoreOrder,
}

/// Inputs visible to the Selector after screened candidates are evaluated (§3.1).
pub struct CrsiSelectContext<'a> {
    pub round: u64,
    pub condition: SimCondition,
    pub domain: &'a str,
    pub benchmark: &'a str,
    pub policy: &'a str,
    pub sim_prompt_block: &'a str,
    pub baseline_evolve: &'a EvolveFeedback,
    pub run_history: &'a [CrsiRoundRecord],
}

/// Pluggable Proposer + Screener + Selector harness-optimization agent (§3.1).
pub trait CrsiOptimizer {
    fn propose(&mut self, ctx: &CrsiProposeContext<'_>) -> Result<Vec<CandidateProposal>>;

    /// Default screening rejects proposals with invalid/disallowed paths, empty
    /// edits, or predicted tasks outside the evolve set before spending rollouts.
    fn screen(
        &mut self,
        ctx: &CrsiScreenContext<'_>,
        proposals: &[CandidateProposal],
    ) -> Result<Vec<usize>> {
        let evolve_ids: BTreeSet<&str> = ctx
            .baseline_evolve
            .tasks
            .iter()
            .map(|t| t.task_id.as_str())
            .collect();
        let mut kept = Vec::new();
        for (idx, p) in proposals.iter().enumerate() {
            if p.edits.is_empty()
                || normalize_root_cause(&p.root_cause).is_empty()
                || p.what.trim().is_empty()
            {
                continue;
            }
            let paths_ok = p.edits.iter().all(|e| {
                validate_editable_harness_path(ctx.workspace, &e.path, ctx.extra_allowlist).is_ok()
            });
            let preds_ok = p
                .predicted_tasks
                .iter()
                .all(|id| id.trim().is_empty() || evolve_ids.contains(id.trim()));
            if paths_ok && preds_ok {
                kept.push(idx);
            }
        }
        Ok(kept)
    }

    fn select(
        &mut self,
        ctx: &CrsiSelectContext<'_>,
        evaluated: &[EvaluatedCandidate],
    ) -> Result<Option<usize>>;
}

/// Pluggable task rollout evaluator (executes policy `pi` + frozen verifier).
pub trait CrsiTaskEvaluator {
    fn run_rollout(
        &mut self,
        workspace: &Path,
        task: &CrsiTaskSpec,
        rollout_idx: u32,
    ) -> RolloutOutcome;
}

// ---------------------------------------------------------------------------
// Production Task Evaluator & Provider-Backed Optimizer
// ---------------------------------------------------------------------------

/// Executes an optional policy command template followed by each task's frozen
/// deterministic `verify_argv` command with bounded timeouts and trace capture.
pub struct CommandTaskEvaluator {
    /// Optional argv prefix for invoking the task-solving policy before the
    /// verifier (receives `MORPHEUS_CRSI_TASK_ID` and `MORPHEUS_CRSI_TASK_PROMPT`).
    pub policy_argv: Option<Vec<String>>,
    pub default_timeout_ms: u64,
}

impl CommandTaskEvaluator {
    pub fn verifier_only() -> Self {
        Self {
            policy_argv: None,
            default_timeout_ms: DEFAULT_TASK_VERIFY_TIMEOUT_MS,
        }
    }

    pub fn with_policy_argv(mut self, argv: Vec<String>) -> Self {
        if !argv.is_empty() {
            self.policy_argv = Some(argv);
        }
        self
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn run_bounded_argv(
    workspace: &Path,
    argv: &[String],
    envs: &[(&str, &str)],
    timeout_ms: u64,
) -> RolloutOutcome {
    let started = Instant::now();
    if argv.is_empty() || argv[0].trim().is_empty() {
        return RolloutOutcome {
            passed: false,
            exit_code: None,
            trace_excerpt: "empty verify_argv".into(),
            duration_ms: 0,
        };
    }
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .current_dir(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Scrub host secrets and HERDR_* control-plane variables before applying
    // explicit CRSI environment variables.
    for (key, _) in std::env::vars_os() {
        if let Some(name) = key.to_str() {
            if crate::hooks::is_hook_stripped_env(name) {
                cmd.env_remove(&key);
            }
        }
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    crate::hooks::spawn_in_own_process_group(&mut cmd);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return RolloutOutcome {
                passed: false,
                exit_code: None,
                trace_excerpt: format!("spawn failed: {err}"),
                duration_ms: started.elapsed().as_millis() as u64,
            };
        }
    };
    let child_pid = child.id();

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = r
                .take((MAX_ROLLOUT_TRACE_BYTES * 2) as u64)
                .read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = r
                .take((MAX_ROLLOUT_TRACE_BYTES * 2) as u64)
                .read_to_end(&mut buf);
        }
        buf
    });

    let deadline = if timeout_ms > 0 {
        Some(Instant::now() + Duration::from_millis(timeout_ms))
    } else {
        None
    };

    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                // Reap any lingering backgrounded children in the process group
                // so inherited stdout/stderr pipe descriptors close promptly.
                crate::hooks::terminate_process_group(child_pid);
                break Ok(st);
            }
            Ok(None) => {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    let _ = crate::hooks::kill_process_tree(&mut child);
                    break Err("verifier timed out".to_string());
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => {
                let _ = crate::hooks::kill_process_tree(&mut child);
                break Err(format!("wait failed: {err}"));
            }
        }
    };

    let out_bytes = out_handle.join().unwrap_or_default();
    let err_bytes = err_handle.join().unwrap_or_default();
    let mut combined = String::from_utf8_lossy(&out_bytes).into_owned();
    if !err_bytes.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&String::from_utf8_lossy(&err_bytes));
    }
    if combined.len() > MAX_ROLLOUT_TRACE_BYTES {
        combined = truncate_utf8_bytes(&combined, MAX_ROLLOUT_TRACE_BYTES);
    }

    let duration_ms = started.elapsed().as_millis() as u64;
    match status {
        Ok(st) => RolloutOutcome {
            passed: st.success(),
            exit_code: st.code(),
            trace_excerpt: combined.trim().to_string(),
            duration_ms,
        },
        Err(reason) => RolloutOutcome {
            passed: false,
            exit_code: None,
            trace_excerpt: format!("{reason}\n{}", combined.trim()).trim().to_string(),
            duration_ms,
        },
    }
}

impl CrsiTaskEvaluator for CommandTaskEvaluator {
    fn run_rollout(
        &mut self,
        workspace: &Path,
        task: &CrsiTaskSpec,
        rollout_idx: u32,
    ) -> RolloutOutcome {
        let timeout_ms = task.timeout_ms.unwrap_or(self.default_timeout_ms);
        let rollout_str = rollout_idx.to_string();
        let prompt_str = task.prompt.as_deref().unwrap_or("");
        let envs = [
            ("MORPHEUS_CRSI_TASK_ID", task.id.as_str()),
            ("MORPHEUS_CRSI_TASK_PROMPT", prompt_str),
            ("MORPHEUS_CRSI_ROLLOUT", rollout_str.as_str()),
        ];
        if let Some(policy_argv) = &self.policy_argv {
            let mut full_argv = policy_argv.clone();
            if let Some(prompt) = &task.prompt {
                full_argv.push(prompt.clone());
            }
            let policy_run = run_bounded_argv(workspace, &full_argv, &envs, timeout_ms);
            if !policy_run.passed {
                return RolloutOutcome {
                    passed: false,
                    exit_code: policy_run.exit_code,
                    trace_excerpt: if policy_run.trace_excerpt.is_empty() {
                        format!("policy_cmd failed (exit_code={:?})", policy_run.exit_code)
                    } else {
                        format!("policy_cmd failed: {}", policy_run.trace_excerpt)
                    },
                    duration_ms: policy_run.duration_ms,
                };
            }
        }
        run_bounded_argv(workspace, &task.verify_argv, &envs, timeout_ms)
    }
}

/// LLM-driven Proposer and Selector over any Morpheus [`Provider`] (`ScriptedProvider`,
/// OpenAI-compatible, Anthropic, Gemini, local Ollama/Unsloth).
pub struct ProviderCrsiOptimizer {
    provider: Arc<dyn Provider>,
    model: String,
    max_tokens: u64,
}

impl ProviderCrsiOptimizer {
    pub fn new(provider: Arc<dyn Provider>, model: impl Into<String>) -> Self {
        Self {
            provider,
            model: model.into(),
            max_tokens: 4_096,
        }
    }
}

fn extract_json_payload(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if let Some(fenced_start) = trimmed.find("```json") {
        let rest = &trimmed[fenced_start + 7..];
        if let Some(end) = rest.find("```") {
            return Some(rest[..end].trim());
        }
    }
    if let Some(fenced_start) = trimmed.find("```") {
        let rest = &trimmed[fenced_start + 3..];
        if let Some(end) = rest.find("```") {
            let body = rest[..end].trim();
            if body.starts_with('{') || body.starts_with('[') {
                return Some(body);
            }
        }
    }
    let obj_start = trimmed.find('{');
    let arr_start = trimmed.find('[');
    match (obj_start, arr_start) {
        (Some(o), Some(a)) if a < o => trimmed.rfind(']').map(|end| &trimmed[a..=end]),
        (Some(o), _) => trimmed.rfind('}').map(|end| &trimmed[o..=end]),
        (None, Some(a)) => trimmed.rfind(']').map(|end| &trimmed[a..=end]),
        (None, None) => None,
    }
}

#[derive(Deserialize)]
struct ProposalsEnvelope {
    #[serde(default)]
    candidates: Vec<CandidateProposal>,
}

#[derive(Deserialize)]
struct SelectionEnvelope {
    #[serde(default)]
    selected_sample: Option<u64>,
    #[serde(default)]
    selected_index: Option<usize>,
}

impl CrsiOptimizer for ProviderCrsiOptimizer {
    fn propose(&mut self, ctx: &CrsiProposeContext<'_>) -> Result<Vec<CandidateProposal>> {
        let mut system = String::from(
            "You are the Continual Recursive Self-Improvement (CRSI) Harness Proposer.\n\
             Respond with strict JSON only: `{\"candidates\": [{\"cited_problem_id\": null | \"P1\", \
             \"root_cause\": \"...\", \"what\": \"...\", \"rationale\": \"...\", \
             \"predicted_tasks\": [\"task_id\"], \"edits\": [{\"path\": \"...\", \"content\": \"...\"}]}]}`.\n",
        );
        if !ctx.sim_prompt_block.is_empty() {
            system.push('\n');
            system.push_str(ctx.sim_prompt_block);
        }

        let mut user = String::new();
        let _ = writeln!(
            user,
            "Round {}/{} · max_candidates={} · domain={} · benchmark={} · policy={}",
            ctx.round, ctx.max_rounds, ctx.max_candidates, ctx.domain, ctx.benchmark, ctx.policy
        );
        let _ = writeln!(
            user,
            "Current evolve score: {}/{} ({:.2}%)",
            ctx.evolve_feedback.passed_trials,
            ctx.evolve_feedback.total_trials,
            ctx.evolve_feedback.score_pct
        );
        user.push_str("\nEvolve task outcomes:\n");
        for t in &ctx.evolve_feedback.tasks {
            let _ = writeln!(
                user,
                "- {}: {}/{} passed{}",
                t.task_id,
                t.passed_rollouts,
                t.total_rollouts,
                if t.sample_failure_trace.is_empty() {
                    String::new()
                } else {
                    format!(" :: {}", t.sample_failure_trace)
                }
            );
        }
        if !ctx.run_history.is_empty() {
            user.push_str("\nWithin-run round history:\n");
            for rec in ctx.run_history {
                let _ = writeln!(
                    user,
                    "- round {}: evolve {}/{} ({:.2}%) · selected={:?} · what={}",
                    rec.round,
                    rec.evolve_passed,
                    rec.evolve_total,
                    rec.evolve_score_pct,
                    rec.selected_sample,
                    rec.selected_what.as_deref().unwrap_or("none")
                );
            }
        }
        user.push_str("\nEditable harness files:\n");
        for (path, bytes) in ctx.current_harness_files {
            let _ = writeln!(
                user,
                "--- FILE: {path} ---\n{}\n--- END FILE ---",
                String::from_utf8_lossy(bytes)
            );
        }

        let req = ProviderRequest {
            model: self.model.clone(),
            system,
            messages: Arc::new(vec![Message::user_text(user)]),
            tools: Arc::new(Vec::new()),
            max_tokens: self.max_tokens,
            temperature: Some(0.0),
            thinking_effort: None,
        };
        let resp = self.provider.complete(&req)?;
        let json_slice = extract_json_payload(&resp.text).ok_or_else(|| {
            RuntimeError::MalformedBarricadeArtifact(
                "CRSI proposer did not return a JSON object or array".into(),
            )
        })?;
        let mut candidates = if json_slice.trim_start().starts_with('[') {
            serde_json::from_str::<Vec<CandidateProposal>>(json_slice)?
        } else if let Ok(env) = serde_json::from_str::<ProposalsEnvelope>(json_slice) {
            env.candidates
        } else {
            vec![serde_json::from_str::<CandidateProposal>(json_slice)?]
        };
        candidates.truncate(ctx.max_candidates);
        Ok(candidates)
    }

    fn select(
        &mut self,
        ctx: &CrsiSelectContext<'_>,
        evaluated: &[EvaluatedCandidate],
    ) -> Result<Option<usize>> {
        if evaluated.is_empty() {
            return Ok(None);
        }
        let mut system = String::from(
            "You are the Continual Recursive Self-Improvement (CRSI) Harness Selector.\n\
             Weigh evolve-set performance, complexity, domain specificity, and regression risk.\n\
             Respond with strict JSON only: `{\"selected_sample\": null | <sample_number>}`.\n",
        );
        if !ctx.sim_prompt_block.is_empty() {
            system.push('\n');
            system.push_str(ctx.sim_prompt_block);
        }

        let mut user = String::new();
        let _ = writeln!(
            user,
            "Round {} · domain={} · benchmark={} · policy={} · baseline evolve={}/{} ({:.2}%)",
            ctx.round,
            ctx.domain,
            ctx.benchmark,
            ctx.policy,
            ctx.baseline_evolve.passed_trials,
            ctx.baseline_evolve.total_trials,
            ctx.baseline_evolve.score_pct
        );
        if !ctx.run_history.is_empty() {
            user.push_str("\nWithin-run round history:\n");
            for rec in ctx.run_history {
                let _ = writeln!(
                    user,
                    "- round {}: evolve {}/{} ({:.2}%) · selected={:?} · what={}",
                    rec.round,
                    rec.evolve_passed,
                    rec.evolve_total,
                    rec.evolve_score_pct,
                    rec.selected_sample,
                    rec.selected_what.as_deref().unwrap_or("none")
                );
            }
        }
        for (idx, cand) in evaluated.iter().enumerate() {
            let _ = writeln!(
                user,
                "\nCandidate index={} sample={} · evolve={}/{} ({:.2}%, {:?} vs baseline)\n  root_cause: {}\n  what: {}\n  rationale: {}\n  predicted={:?} fixed={:?} missed={:?}\n  diff:\n{}",
                idx,
                cand.sample_number,
                cand.evolve_feedback.passed_trials,
                cand.evolve_feedback.total_trials,
                cand.evolve_feedback.score_pct,
                cand.score_vs_baseline,
                cand.proposal.root_cause,
                cand.proposal.what,
                cand.proposal.rationale,
                cand.proposal.predicted_tasks,
                cand.fixed_tasks,
                cand.missed_tasks,
                cand.diff_summary
            );
        }

        let req = ProviderRequest {
            model: self.model.clone(),
            system,
            messages: Arc::new(vec![Message::user_text(user)]),
            tools: Arc::new(Vec::new()),
            max_tokens: 1_024,
            temperature: Some(0.0),
            thinking_effort: None,
        };
        let resp = self.provider.complete(&req)?;
        let json_slice = extract_json_payload(&resp.text).ok_or_else(|| {
            RuntimeError::MalformedBarricadeArtifact(
                "CRSI selector did not return a JSON object".into(),
            )
        })?;
        let parsed: SelectionEnvelope = serde_json::from_str(json_slice)?;
        if let Some(sample) = parsed.selected_sample {
            return match evaluated.iter().position(|c| c.sample_number == sample) {
                Some(idx) => Ok(Some(idx)),
                None => Err(RuntimeError::MalformedBarricadeArtifact(format!(
                    "CRSI selector returned unknown selected_sample={sample}"
                ))),
            };
        }
        if let Some(idx) = parsed.selected_index {
            if idx < evaluated.len() {
                return Ok(Some(idx));
            }
            return Err(RuntimeError::MalformedBarricadeArtifact(format!(
                "CRSI selector returned out-of-range selected_index={idx} (evaluated={})",
                evaluated.len()
            )));
        }
        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// Complete Fuel-Bounded CRSI Runner (§3.1 - §3.3, Appendix C.4)
// ---------------------------------------------------------------------------

/// Configuration for one Continual RSI optimization run.
#[derive(Debug, Clone)]
pub struct CrsiRunConfig {
    pub run_id: String,
    pub condition: SimCondition,
    pub rounds: u64,
    pub candidates_per_round: u64,
    pub policy_label: String,
    pub stage_label: String,
    /// Optional seed harness snapshot restored before round 1 when
    /// `condition == SimCondition::ColdStart` (§3.3, Table C.3).
    pub cold_start_seed_files: Option<BTreeMap<String, Vec<u8>>>,
    /// Whether to also record per-round diagnostic held-out scores (App. B.2 / §4.4)
    /// while keeping held-out traces strictly firewalled from the optimizer.
    pub record_round_held_out_curve: bool,
}

impl Default for CrsiRunConfig {
    fn default() -> Self {
        Self {
            run_id: format!("crsi-{}", crate::now_unix_ms()),
            condition: SimCondition::FullSim,
            rounds: DEFAULT_CRSI_ROUNDS,
            candidates_per_round: DEFAULT_CRSI_CANDIDATES,
            policy_label: "morpheus".to_string(),
            stage_label: "target".to_string(),
            cold_start_seed_files: None,
            record_round_held_out_curve: false,
        }
    }
}

/// Complete report for one CRSI run (Appendix C.4: `before`, `after`, and
/// `after - before` gain on the final retained harness, never a running max).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CrsiRunReport {
    pub schema: String,
    pub run_id: String,
    pub condition: String,
    pub domain: String,
    pub benchmark: String,
    pub policy: String,
    pub stage: String,
    pub rounds_budget: u64,
    pub candidates_per_round: u64,
    pub rollouts_per_task: u32,
    pub evolve_task_count: usize,
    pub held_out_task_count: usize,
    pub before_evolve_score: f64,
    pub after_evolve_score: f64,
    pub evolve_gain: f64,
    pub before_held_out: Option<HeldOutScoreOnly>,
    pub after_held_out: Option<HeldOutScoreOnly>,
    pub held_out_gain: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_out_round_curve: Vec<f64>,
    pub accepted_rounds: usize,
    pub candidate_evaluations_executed: usize,
    pub candidate_evaluations_screened_out: usize,
    pub initial_harness_sha256: String,
    pub final_harness_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_checkpoint_id: Option<String>,
    pub sim_problems_count: usize,
    pub sim_attempts_count: usize,
    pub sim_sha256: String,
    pub rounds: Vec<CrsiRoundRecord>,
}

fn evaluate_evolve_split(
    workspace: &Path,
    evolve_tasks: &[CrsiTaskSpec],
    held_out_tasks: &[CrsiTaskSpec],
    rollouts_per_task: u32,
    evaluator: &mut dyn CrsiTaskEvaluator,
) -> Result<EvolveFeedback> {
    let rollouts = rollouts_per_task.clamp(1, 32);
    let mut passed_trials = 0u64;
    let mut total_trials = 0u64;
    let mut task_feedback = Vec::with_capacity(evolve_tasks.len());

    for task in evolve_tasks {
        let mut task_passed = 0u64;
        let mut first_failure = String::new();
        for r in 0..rollouts {
            let outcome = evaluator.run_rollout(workspace, task, r);
            total_trials = total_trials.saturating_add(1);
            if outcome.passed {
                passed_trials = passed_trials.saturating_add(1);
                task_passed = task_passed.saturating_add(1);
            } else if first_failure.is_empty() && !outcome.trace_excerpt.is_empty() {
                first_failure = outcome.trace_excerpt;
            }
        }
        task_feedback.push(EvolveTaskFeedback {
            task_id: task.id.clone(),
            passed_rollouts: task_passed,
            total_rollouts: rollouts as u64,
            sample_failure_trace: first_failure,
        });
    }

    // Pass every 63-task chunk through the Verus-verified `gate_optimizer_feedback`
    // firewall and derive the admitted passing task set directly from its output.
    let mut admitted_task_ids: BTreeSet<String> = BTreeSet::new();
    for chunk in evolve_tasks.chunks(63) {
        let mut e_mask = 0u64;
        let mut obs_mask = 0u64;
        let h_mask = if held_out_tasks.is_empty() {
            0u64
        } else {
            1u64 << 63
        };
        for (bit, task) in chunk.iter().enumerate() {
            e_mask |= 1u64 << bit;
            if task_feedback
                .iter()
                .any(|tf| tf.task_id == task.id && tf.all_rollouts_passed())
            {
                obs_mask |= 1u64 << bit;
            }
        }
        let admitted = gate_optimizer_feedback(TaskSplit::Evolve, e_mask, h_mask, obs_mask, h_mask)
            .map_err(|r| map_sim_refusal(r, "evolve feedback firewall rejected batch"))?;
        for (bit, task) in chunk.iter().enumerate() {
            if (admitted & (1u64 << bit)) != 0 {
                admitted_task_ids.insert(task.id.clone());
            }
        }
    }
    let evolve_id_set: BTreeSet<&str> = evolve_tasks.iter().map(|t| t.id.as_str()).collect();
    let gated_feedback: Vec<EvolveTaskFeedback> = task_feedback
        .into_iter()
        .filter(|tf| evolve_id_set.contains(tf.task_id.as_str()))
        .map(|mut tf| {
            if tf.all_rollouts_passed() && !admitted_task_ids.contains(&tf.task_id) {
                tf.passed_rollouts = tf.passed_rollouts.saturating_sub(1);
            }
            tf
        })
        .collect();

    Ok(EvolveFeedback {
        passed_trials,
        total_trials,
        score_pct: score_percentage_2dp(passed_trials, total_trials),
        tasks: gated_feedback,
    })
}

/// Evaluate `held_out_tasks` and immediately discard all stdout/stderr traces
/// and task identities, returning only the aggregate [`HeldOutScoreOnly`].
fn evaluate_held_out_only(
    workspace: &Path,
    held_out_tasks: &[CrsiTaskSpec],
    rollouts_per_task: u32,
    evaluator: &mut dyn CrsiTaskEvaluator,
) -> Option<HeldOutScoreOnly> {
    if held_out_tasks.is_empty() {
        return None;
    }
    let rollouts = rollouts_per_task.clamp(1, 32);
    let mut passed_trials = 0u64;
    let mut total_trials = 0u64;
    for task in held_out_tasks {
        for r in 0..rollouts {
            let outcome = evaluator.run_rollout(workspace, task, r);
            total_trials = total_trials.saturating_add(1);
            if outcome.passed {
                passed_trials = passed_trials.saturating_add(1);
            }
            // `outcome.trace_excerpt` is intentionally dropped right here.
        }
    }
    Some(HeldOutScoreOnly {
        passed_trials,
        total_trials,
        score_pct: score_percentage_2dp(passed_trials, total_trials),
    })
}

/// Execute a complete fuel-bounded `R x K` Continual RSI optimization run
/// (§3.1 - §3.3), returning the updated [`SimDocument`] and [`CrsiRunReport`].
pub fn run_crsi(
    workspace: &Path,
    suite: &CrsiSuiteManifest,
    config: &CrsiRunConfig,
    inherited_sim: &SimDocument,
    memory: Option<&MemoryStore>,
    optimizer: &mut dyn CrsiOptimizer,
    evaluator: &mut dyn CrsiTaskEvaluator,
) -> Result<(SimDocument, CrsiRunReport)> {
    if config.rounds == 0 || config.rounds > HARD_MAX_CRSI_ROUNDS {
        return Err(map_sim_refusal(
            SimRefusal::RoundBudgetExhausted,
            format!(
                "rounds ({}) must be in 1..={HARD_MAX_CRSI_ROUNDS}",
                config.rounds
            ),
        ));
    }
    if config.candidates_per_round == 0 || config.candidates_per_round > HARD_MAX_CRSI_CANDIDATES {
        return Err(map_sim_refusal(
            SimRefusal::CandidateOutOfBounds,
            format!(
                "candidates_per_round ({}) must be in 1..={HARD_MAX_CRSI_CANDIDATES}",
                config.candidates_per_round
            ),
        ));
    }

    let (evolve_tasks, held_out_tasks) =
        partition_tasks_deterministic(&suite.tasks, suite.split_seed)?;

    // Under `ColdStart`, reset editable harness files to `cold_start_seed_files`
    // when provided (§3.3, Appendix C.3).
    if config.condition == SimCondition::ColdStart {
        if let Some(seed_files) = &config.cold_start_seed_files {
            let current = collect_editable_harness_files(workspace, &suite.editable_paths)?;
            for path in current.keys() {
                if !seed_files.contains_key(path) {
                    let _ = std::fs::remove_file(workspace.join(path));
                }
            }
            for (path, bytes) in seed_files {
                let norm = validate_editable_harness_path(workspace, path, &suite.editable_paths)?;
                atomic_write_bytes(&workspace.join(norm), bytes)?;
            }
        }
    }

    // Initialize active SIM state strictly per condition (§3.3, Table C.3).
    let mut active_sim = match config.condition {
        SimCondition::ColdStart | SimCondition::HarnessTransfer => SimDocument::new(),
        SimCondition::ProblemOnly => {
            let mut stripped = inherited_sim.clone();
            stripped.merge_duplicate_root_causes()?;
            for entry in &mut stripped.problems {
                entry.attempts.clear();
            }
            stripped
        }
        SimCondition::FullSim => {
            let mut full = inherited_sim.clone();
            full.merge_duplicate_root_causes()?;
            full
        }
    };

    let mut retained_snapshot = HarnessSnapshot::capture(
        workspace,
        &suite.editable_paths,
        Some(&format!("{}-r0", config.run_id)),
    )?;
    let initial_harness_sha256 = retained_snapshot.harness_sha256();

    // Evaluate starting harness `H_0` / `H_src*` before round 1.
    let mut current_evolve = evaluate_evolve_split(
        workspace,
        &evolve_tasks,
        &held_out_tasks,
        suite.rollouts_per_task,
        evaluator,
    )?;
    let before_evolve_score = current_evolve.score_pct;
    let before_held_out = evaluate_held_out_only(
        workspace,
        &held_out_tasks,
        suite.rollouts_per_task,
        evaluator,
    );

    let mut held_out_round_curve = Vec::new();
    let mut last_round_held_out: Option<HeldOutScoreOnly> = None;
    let mut round_records: Vec<CrsiRoundRecord> = Vec::with_capacity(config.rounds as usize);
    let mut remaining_rounds = config.rounds;
    let mut accepted_rounds = 0usize;
    let mut evals_executed = 0usize;
    let mut evals_screened_out = 0usize;

    for round in 1..=config.rounds {
        let sim_prompt_block = render_sim_prompt_block(config.condition, &active_sim);

        let propose_ctx = CrsiProposeContext {
            round,
            max_rounds: config.rounds,
            max_candidates: config.candidates_per_round as usize,
            condition: config.condition,
            domain: &suite.domain,
            benchmark: &suite.benchmark,
            policy: &config.policy_label,
            sim_prompt_block: &sim_prompt_block,
            current_harness_files: retained_snapshot.files(),
            evolve_feedback: &current_evolve,
            run_history: &round_records,
        };
        let mut proposals = optimizer.propose(&propose_ctx)?;
        proposals.truncate(config.candidates_per_round as usize);
        let proposed_count = proposals.len();

        let screen_ctx = CrsiScreenContext {
            round,
            condition: config.condition,
            sim_prompt_block: &sim_prompt_block,
            baseline_evolve: &current_evolve,
            workspace,
            extra_allowlist: &suite.editable_paths,
        };
        let screened_indices = if proposals.is_empty() {
            Vec::new()
        } else {
            optimizer.screen(&screen_ctx, &proposals)?
        };

        let mut unique_screened = Vec::new();
        for idx in screened_indices {
            if idx < proposals.len() && !unique_screened.contains(&idx) {
                unique_screened.push(idx);
            }
        }
        evals_screened_out =
            evals_screened_out.saturating_add(proposed_count.saturating_sub(unique_screened.len()));

        // Evaluate each screened-in candidate cleanly from `retained_snapshot`,
        // restoring `retained_snapshot` immediately afterward.
        let mut evaluated_candidates: Vec<EvaluatedCandidate> =
            Vec::with_capacity(unique_screened.len());

        for &idx in &unique_screened {
            // Predictions are frozen from `proposals[idx]` BEFORE evaluation!
            let proposal = proposals[idx].clone();
            retained_snapshot.restore(workspace)?;
            let touched_files = match retained_snapshot.apply_edits(workspace, &proposal.edits) {
                Ok(files) => files,
                Err(_) => {
                    retained_snapshot.restore(workspace)?;
                    evals_screened_out = evals_screened_out.saturating_add(1);
                    continue;
                }
            };
            let cand_snapshot = HarnessSnapshot::capture(workspace, &suite.editable_paths, None)?;
            let diff_summary = retained_snapshot.render_diff_summary(&cand_snapshot);

            let cand_evolve = match evaluate_evolve_split(
                workspace,
                &evolve_tasks,
                &held_out_tasks,
                suite.rollouts_per_task,
                evaluator,
            ) {
                Ok(fb) => fb,
                Err(err) => {
                    retained_snapshot.restore(workspace)?;
                    return Err(err);
                }
            };
            evals_executed = evals_executed.saturating_add(1);

            // Always restore baseline before running next candidate or selector!
            retained_snapshot.restore(workspace)?;

            let (fixed_tasks, missed_tasks) = reconcile_task_predictions_verified(
                &evolve_tasks,
                &held_out_tasks,
                &proposal.predicted_tasks,
                &cand_evolve,
            )?;
            let score_vs_baseline = compare_trial_scores(
                cand_evolve.passed_trials,
                cand_evolve.total_trials.max(1),
                current_evolve.passed_trials,
                current_evolve.total_trials.max(1),
            )
            .map_err(|r| map_sim_refusal(r, "comparing candidate vs baseline trial counts"))?;

            evaluated_candidates.push(EvaluatedCandidate {
                proposal_index: idx,
                sample_number: (idx + 1) as u64,
                proposal,
                touched_files,
                diff_summary,
                evolve_feedback: cand_evolve,
                fixed_tasks,
                missed_tasks,
                score_vs_baseline,
            });
        }

        let select_ctx = CrsiSelectContext {
            round,
            condition: config.condition,
            domain: &suite.domain,
            benchmark: &suite.benchmark,
            policy: &config.policy_label,
            sim_prompt_block: &sim_prompt_block,
            baseline_evolve: &current_evolve,
            run_history: &round_records,
        };
        let selected_eval_idx = if evaluated_candidates.is_empty() {
            None
        } else {
            optimizer
                .select(&select_ctx, &evaluated_candidates)?
                .filter(|&i| i < evaluated_candidates.len())
        };

        // Run the Equation (3) state-machine transition through the Verus-verified
        // `morpheus_core::apply_crsi_round` gate!
        let core_entries = active_sim.to_core_records();
        let eff_candidate_count =
            (evaluated_candidates.len() as u64).min(config.candidates_per_round);

        let (core_selection, chosen_opt) = match selected_eval_idx {
            None => (SimRoundSelection::NoneAccepted, None),
            Some(eval_i) => {
                let chosen = &evaluated_candidates[eval_i];
                if let Err(err) = retained_snapshot.apply_edits(workspace, &chosen.proposal.edits) {
                    let _ = retained_snapshot.restore(workspace);
                    return Err(err);
                }
                let next_snap = match HarnessSnapshot::capture(
                    workspace,
                    &suite.editable_paths,
                    Some(&format!("{}-r{round}", config.run_id)),
                ) {
                    Ok(snap) => snap,
                    Err(err) => {
                        let _ = retained_snapshot.restore(workspace);
                        return Err(err);
                    }
                };
                // Encode real prediction/fixed/missed bitmasks over the first 64 evolve tasks.
                let mut predicted_mask = 0u64;
                let mut fixed_mask = 0u64;
                let mut missed_mask = 0u64;
                for (bit, task) in evolve_tasks.iter().take(64).enumerate() {
                    let mask = 1u64 << bit;
                    if chosen
                        .proposal
                        .predicted_tasks
                        .iter()
                        .any(|p| p == &task.id)
                    {
                        predicted_mask |= mask;
                    }
                    if chosen.fixed_tasks.iter().any(|f| f == &task.id) {
                        fixed_mask |= mask;
                    }
                    if chosen.missed_tasks.iter().any(|m| m == &task.id) {
                        missed_mask |= mask;
                    }
                }
                let core_att = SimAttemptRecord {
                    round,
                    sample: chosen.sample_number,
                    problem_key: deterministic_key64(&chosen.proposal.root_cause),
                    modification_hash: next_snap.harness_id64(),
                    outcome: PredictionOutcome {
                        predicted_mask,
                        fixed_mask,
                        missed_mask,
                        passed_trials: chosen.evolve_feedback.passed_trials,
                        total_trials: chosen.evolve_feedback.total_trials.max(1),
                    },
                    domain_key: deterministic_key64(&suite.domain),
                    policy_key: deterministic_key64(&config.policy_label),
                };
                (
                    SimRoundSelection::Accepted {
                        candidate_idx: eval_i as u64,
                        candidate_harness_id: next_snap.harness_id64(),
                        attempt: core_att,
                    },
                    Some((chosen, next_snap)),
                )
            }
        };

        let transition = match apply_crsi_round(
            config.condition,
            retained_snapshot.harness_id64(),
            &core_entries,
            morpheus_core::sim::CrsiRoundBudget {
                remaining_rounds,
                max_rounds: config.rounds,
                candidate_count: eff_candidate_count,
                max_candidates_per_round: config.candidates_per_round,
            },
            core_selection,
        ) {
            Ok(tr) => tr,
            Err(r) => {
                let _ = retained_snapshot.restore(workspace);
                return Err(map_sim_refusal(
                    r,
                    format!("CRSI round {round} transition refused"),
                ));
            }
        };
        remaining_rounds = transition.next_remaining_rounds;

        if transition.accepted {
            if let Some((chosen, next_snap)) = chosen_opt {
                debug_assert_eq!(transition.next_harness_id, next_snap.harness_id64());
                accepted_rounds = accepted_rounds.saturating_add(1);
                retained_snapshot = next_snap;
                current_evolve = chosen.evolve_feedback.clone();

                let recorded_problem_id = match config.condition {
                    SimCondition::ColdStart | SimCondition::HarnessTransfer => None,
                    SimCondition::ProblemOnly => {
                        let id = active_sim.record_attempt(
                            SimRecordInput {
                                cited_problem_id: chosen.proposal.cited_problem_id.clone(),
                                root_cause: chosen.proposal.root_cause.clone(),
                                opened_round_hint: Some(round),
                                round,
                                sample: chosen.sample_number,
                                accepted: true,
                                backfilled: false,
                                what: chosen.proposal.what.clone(),
                                rationale: String::new(),
                                files: Vec::new(),
                                predicted: Vec::new(),
                                fixed: Vec::new(),
                                missed: Vec::new(),
                                passed: 0,
                                total: 0,
                                domain: String::new(),
                                benchmark: String::new(),
                                policy: String::new(),
                                stage: String::new(),
                                diff_text: None,
                            },
                            None,
                        )?;
                        // ProblemOnly retains only root-cause headings, stripping attempts.
                        if let Some(entry) = active_sim.problems.iter_mut().find(|p| p.id == id) {
                            entry.attempts.clear();
                        }
                        Some(id)
                    }
                    SimCondition::FullSim => {
                        let id = active_sim.record_attempt(
                            SimRecordInput {
                                cited_problem_id: chosen.proposal.cited_problem_id.clone(),
                                root_cause: chosen.proposal.root_cause.clone(),
                                opened_round_hint: Some(round),
                                round,
                                sample: chosen.sample_number,
                                accepted: true,
                                backfilled: false,
                                what: chosen.proposal.what.clone(),
                                rationale: chosen.proposal.rationale.clone(),
                                files: chosen.touched_files.clone(),
                                predicted: chosen.proposal.predicted_tasks.clone(),
                                fixed: chosen.fixed_tasks.clone(),
                                missed: chosen.missed_tasks.clone(),
                                passed: chosen.evolve_feedback.passed_trials,
                                total: chosen.evolve_feedback.total_trials,
                                domain: suite.domain.clone(),
                                benchmark: suite.benchmark.clone(),
                                policy: config.policy_label.clone(),
                                stage: config.stage_label.clone(),
                                diff_text: Some(chosen.diff_summary.clone()),
                            },
                            memory,
                        )?;
                        Some(id)
                    }
                };

                round_records.push(CrsiRoundRecord {
                    round,
                    candidates_proposed: proposed_count,
                    candidates_screened_in: evaluated_candidates.len(),
                    selected_sample: Some(chosen.sample_number),
                    selected_problem_id: recorded_problem_id,
                    selected_what: Some(chosen.proposal.what.clone()),
                    evolve_passed: current_evolve.passed_trials,
                    evolve_total: current_evolve.total_trials,
                    evolve_score_pct: current_evolve.score_pct,
                    diff_summary: Some(chosen.diff_summary.clone()),
                });
            }
        } else {
            debug_assert_eq!(transition.next_harness_id, retained_snapshot.harness_id64());
            retained_snapshot.restore(workspace)?;
            round_records.push(CrsiRoundRecord {
                round,
                candidates_proposed: proposed_count,
                candidates_screened_in: evaluated_candidates.len(),
                selected_sample: None,
                selected_problem_id: None,
                selected_what: None,
                evolve_passed: current_evolve.passed_trials,
                evolve_total: current_evolve.total_trials,
                evolve_score_pct: current_evolve.score_pct,
                diff_summary: None,
            });
        }

        if config.record_round_held_out_curve {
            if let Some(ho) = evaluate_held_out_only(
                workspace,
                &held_out_tasks,
                suite.rollouts_per_task,
                evaluator,
            ) {
                held_out_round_curve.push(ho.score_pct);
                last_round_held_out = Some(ho);
            }
        }
    }

    debug_assert_eq!(remaining_rounds, 0);
    let after_evolve_score = current_evolve.score_pct;
    let evolve_gain = ((after_evolve_score - before_evolve_score) * 100.0).round() / 100.0;
    let after_held_out = match last_round_held_out {
        Some(ho) if config.record_round_held_out_curve => Some(ho),
        _ => evaluate_held_out_only(
            workspace,
            &held_out_tasks,
            suite.rollouts_per_task,
            evaluator,
        ),
    };
    let held_out_gain = match (before_held_out, after_held_out) {
        (Some(b), Some(a)) => Some(((a.score_pct - b.score_pct) * 100.0).round() / 100.0),
        _ => None,
    };

    let final_harness_sha256 = retained_snapshot.harness_sha256();
    let git_checkpoint_id = retained_snapshot.git_checkpoint_id.clone();
    let sim_sha256 = active_sim.content_sha256()?;

    let report = CrsiRunReport {
        schema: "morpheus-sim-evolve/v1".to_string(),
        run_id: config.run_id.clone(),
        condition: sim_condition_label(config.condition).to_string(),
        domain: suite.domain.clone(),
        benchmark: suite.benchmark.clone(),
        policy: config.policy_label.clone(),
        stage: config.stage_label.clone(),
        rounds_budget: config.rounds,
        candidates_per_round: config.candidates_per_round,
        rollouts_per_task: suite.rollouts_per_task.clamp(1, 32),
        evolve_task_count: evolve_tasks.len(),
        held_out_task_count: held_out_tasks.len(),
        before_evolve_score,
        after_evolve_score,
        evolve_gain,
        before_held_out,
        after_held_out,
        held_out_gain,
        held_out_round_curve,
        accepted_rounds,
        candidate_evaluations_executed: evals_executed,
        candidate_evaluations_screened_out: evals_screened_out,
        initial_harness_sha256,
        final_harness_sha256,
        git_checkpoint_id,
        sim_problems_count: active_sim.problems.len(),
        sim_attempts_count: active_sim.total_attempts(),
        sim_sha256,
        rounds: round_records,
    };

    Ok((active_sim, report))
}

/// JSON value helper for `morpheus sim status` / `list` / `show`.
pub fn sim_document_json(doc: &SimDocument, path: &Path) -> Result<Value> {
    let sha256 = doc.content_sha256()?;
    let unresolved = doc
        .problems
        .iter()
        .filter(|p| p.has_unresolved_predictions())
        .count();
    Ok(serde_json::json!({
        "schema": "morpheus-sim/v1",
        "path": path.display().to_string(),
        "exists": path.is_file(),
        "sim_sha256": sha256,
        "problem_count": doc.problems.len(),
        "attempt_count": doc.total_attempts(),
        "unresolved_problem_count": unresolved,
        "problems": doc.problems,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ask::{
        build_fix_worker_prompt, build_fix_worker_prompt_with_sim, record_ask_fix_to_sim,
        AskFixWorkerResult, BugFixProposal,
    };
    use crate::engine::MorpheusEngine;
    use crate::handoff::HandoffPacket;
    use crate::test_support::temp_dir;
    use morpheus_core::MarkState;

    fn dummy_tasks(n: usize) -> Vec<CrsiTaskSpec> {
        (0..n)
            .map(|i| CrsiTaskSpec {
                id: format!("task-{i:03}"),
                split: None,
                prompt: None,
                verify_argv: vec!["true".into()],
                timeout_ms: Some(1_000),
            })
            .collect()
    }

    #[test]
    fn appendix_b2_table4_odd_split_rule_and_disjointness() {
        // Exact benchmark split counts from arXiv:2611.18856v2 Table 4 & Appendix B.2:
        // "When a benchmark holds an odd number of tasks, the evolve half takes the even count."
        let expected_table4 = [
            (89usize, 44usize, 45usize), // TB2.1
            (66, 33, 33),                // TB4
            (412, 206, 206),             // Text cls. source
            (1000, 500, 500),            // Text cls. target
            (160, 80, 80),               // Harvey LAB
            (65, 32, 33),                // JobBench
            (220, 110, 110),             // GDPval
            (480, 240, 240),             // APEX-Agents
            (765, 382, 383),             // Workspace merged
            (67, 34, 33),                // EngDesign
            (47, 24, 23),                // Frontier-Eng
            (1, 1, 0),                   // Singleton degenerate suite keeps evolve non-empty
        ];
        for (total, exp_evolve, exp_held) in expected_table4 {
            let tasks = dummy_tasks(total);
            let (evolve, held) =
                partition_tasks_deterministic(&tasks, 0xABCD_1234).expect("valid partition");
            assert_eq!(
                evolve.len(),
                exp_evolve,
                "evolve count mismatch for N={total}"
            );
            assert_eq!(
                held.len(),
                exp_held,
                "held-out count mismatch for N={total}"
            );
            let e_ids: BTreeSet<_> = evolve.iter().map(|t| &t.id).collect();
            let h_ids: BTreeSet<_> = held.iter().map(|t| &t.id).collect();
            assert!(e_ids.is_disjoint(&h_ids), "splits overlapped for N={total}");
            assert_eq!(e_ids.len() + h_ids.len(), total);

            // Deterministic across identical seeds.
            let (evolve_2, held_2) =
                partition_tasks_deterministic(&tasks, 0xABCD_1234).expect("repeat partition");
            assert_eq!(evolve, evolve_2);
            assert_eq!(held, held_2);
        }

        // Empty task list and duplicate task IDs fail closed.
        assert!(partition_tasks_deterministic(&[], 1).is_err());
        let mut dup = dummy_tasks(2);
        dup[1].id = dup[0].id.clone();
        assert!(partition_tasks_deterministic(&dup, 1).is_err());
    }

    #[test]
    fn split_firewall_and_held_out_non_interference_end_to_end() {
        struct RecordingOptimizer {
            observed_prompts: Vec<String>,
        }

        impl CrsiOptimizer for RecordingOptimizer {
            fn propose(&mut self, ctx: &CrsiProposeContext<'_>) -> Result<Vec<CandidateProposal>> {
                let mut snap = format!(
                    "r={}|cond={}|sim={}|score={}/{}|",
                    ctx.round,
                    sim_condition_label(ctx.condition),
                    ctx.sim_prompt_block,
                    ctx.evolve_feedback.passed_trials,
                    ctx.evolve_feedback.total_trials
                );
                for t in &ctx.evolve_feedback.tasks {
                    let _ = write!(
                        snap,
                        "{}:{}/{}:{}|",
                        t.task_id, t.passed_rollouts, t.total_rollouts, t.sample_failure_trace
                    );
                }
                self.observed_prompts.push(snap);
                Ok(vec![
                    // Valid evolve proposal:
                    CandidateProposal {
                        cited_problem_id: None,
                        root_cause: "Missing execution check".into(),
                        what: format!("Update AGENTS.md in round {}", ctx.round),
                        rationale: "Require explicit test invocation before completion".into(),
                        predicted_tasks: vec!["ev-1".into()],
                        edits: vec![HarnessFileEdit {
                            path: "AGENTS.md".into(),
                            content: format!("# Rules r{}\nverify=true\n", ctx.round),
                            delete: false,
                        }],
                    },
                    // Adversarial proposal attempting to cite a held-out task ID:
                    CandidateProposal {
                        cited_problem_id: None,
                        root_cause: "Leak probe".into(),
                        what: "Try predicting held-out task".into(),
                        rationale: "Should be screened out".into(),
                        predicted_tasks: vec!["ho-1".into()],
                        edits: vec![HarnessFileEdit {
                            path: "AGENTS.md".into(),
                            content: "# Leak\n".into(),
                            delete: false,
                        }],
                    },
                ])
            }

            fn select(
                &mut self,
                ctx: &CrsiSelectContext<'_>,
                evaluated: &[EvaluatedCandidate],
            ) -> Result<Option<usize>> {
                // Adversarial proposal predicting `ho-1` must have been screened out!
                assert_eq!(evaluated.len(), 1);
                assert_ne!(evaluated[0].proposal.root_cause, "Leak probe");
                self.observed_prompts.push(format!(
                    "sel-r={}|base={}/{}|cand={}/{}",
                    ctx.round,
                    ctx.baseline_evolve.passed_trials,
                    ctx.baseline_evolve.total_trials,
                    evaluated[0].evolve_feedback.passed_trials,
                    evaluated[0].evolve_feedback.total_trials
                ));
                Ok(Some(0))
            }
        }

        struct ParametricEvaluator {
            held_out_passes: bool,
            held_out_secret: &'static str,
        }

        impl CrsiTaskEvaluator for ParametricEvaluator {
            fn run_rollout(
                &mut self,
                workspace: &Path,
                task: &CrsiTaskSpec,
                _rollout_idx: u32,
            ) -> RolloutOutcome {
                let rules =
                    std::fs::read_to_string(workspace.join("AGENTS.md")).unwrap_or_default();
                if task.id.starts_with("ev-") {
                    let ok = rules.contains("verify=true");
                    RolloutOutcome {
                        passed: ok,
                        exit_code: Some(if ok { 0 } else { 1 }),
                        trace_excerpt: if ok {
                            String::new()
                        } else {
                            "evolve assertion failed".into()
                        },
                        duration_ms: 1,
                    }
                } else {
                    RolloutOutcome {
                        passed: self.held_out_passes,
                        exit_code: Some(if self.held_out_passes { 0 } else { 1 }),
                        trace_excerpt: format!("HELD_OUT_SECRET={}", self.held_out_secret),
                        duration_ms: 1,
                    }
                }
            }
        }

        let suite = CrsiSuiteManifest {
            domain: "coding".into(),
            benchmark: "firewall-suite".into(),
            rollouts_per_task: 2,
            split_seed: 7,
            editable_paths: Vec::new(),
            tasks: vec![
                CrsiTaskSpec {
                    id: "ev-1".into(),
                    split: Some(CrsiSplitTag::Evolve),
                    prompt: None,
                    verify_argv: vec!["true".into()],
                    timeout_ms: None,
                },
                CrsiTaskSpec {
                    id: "ev-2".into(),
                    split: Some(CrsiSplitTag::Evolve),
                    prompt: None,
                    verify_argv: vec!["true".into()],
                    timeout_ms: None,
                },
                CrsiTaskSpec {
                    id: "ho-1".into(),
                    split: Some(CrsiSplitTag::HeldOut),
                    prompt: None,
                    verify_argv: vec!["true".into()],
                    timeout_ms: None,
                },
                CrsiTaskSpec {
                    id: "ho-2".into(),
                    split: Some(CrsiSplitTag::HeldOut),
                    prompt: None,
                    verify_argv: vec!["true".into()],
                    timeout_ms: None,
                },
            ],
        };

        let ws_a = temp_dir("sim-firewall-a");
        let ws_b = temp_dir("sim-firewall-b");
        std::fs::write(ws_a.join("AGENTS.md"), "# Seed\n").unwrap();
        std::fs::write(ws_b.join("AGENTS.md"), "# Seed\n").unwrap();

        let cfg = CrsiRunConfig {
            run_id: "fw-run".into(),
            condition: SimCondition::FullSim,
            rounds: 3,
            candidates_per_round: 2,
            policy_label: "gemini-3.8-flash".into(),
            stage_label: "target".into(),
            cold_start_seed_files: None,
            record_round_held_out_curve: true,
        };

        let mut opt_a = RecordingOptimizer {
            observed_prompts: Vec::new(),
        };
        let mut eval_a = ParametricEvaluator {
            held_out_passes: false,
            held_out_secret: "TOP_SECRET_ALPHA_991",
        };
        let (sim_a, rep_a) = run_crsi(
            &ws_a,
            &suite,
            &cfg,
            &SimDocument::new(),
            None,
            &mut opt_a,
            &mut eval_a,
        )
        .expect("run A");

        let mut opt_b = RecordingOptimizer {
            observed_prompts: Vec::new(),
        };
        let mut eval_b = ParametricEvaluator {
            held_out_passes: true,
            held_out_secret: "TOP_SECRET_BETA_777",
        };
        let (sim_b, rep_b) = run_crsi(
            &ws_b,
            &suite,
            &cfg,
            &SimDocument::new(),
            None,
            &mut opt_b,
            &mut eval_b,
        )
        .expect("run B");

        // Held-out scores differed (0% vs 100%), yet optimizer inputs, selected
        // edits, and resulting SIM documents are byte-for-byte identical!
        assert_eq!(rep_a.after_held_out.unwrap().score_pct, 0.0);
        assert_eq!(rep_b.after_held_out.unwrap().score_pct, 100.0);
        assert_eq!(opt_a.observed_prompts, opt_b.observed_prompts);
        assert_eq!(sim_a, sim_b);
        for p in &opt_a.observed_prompts {
            assert!(!p.contains("TOP_SECRET"));
            assert!(!p.contains("ho-1"));
            assert!(!p.contains("ho-2"));
        }
        let sim_json = serde_json::to_string(&sim_a).unwrap();
        assert!(!sim_json.contains("TOP_SECRET"));
        assert!(!sim_json.contains("ho-1"));

        // Direct reconciliation predicting a held-out task fails closed.
        let dummy_fb = EvolveFeedback {
            passed_trials: 2,
            total_trials: 2,
            score_pct: 100.0,
            tasks: vec![EvolveTaskFeedback {
                task_id: "ev-1".into(),
                passed_rollouts: 2,
                total_rollouts: 2,
                sample_failure_trace: String::new(),
            }],
        };
        assert!(reconcile_task_predictions_verified(
            &suite.tasks[..2],
            &suite.tasks[2..],
            &["ho-1".into()],
            &dummy_fb
        )
        .is_err());

        let _ = std::fs::remove_dir_all(ws_a);
        let _ = std::fs::remove_dir_all(ws_b);
    }

    #[test]
    fn deterministic_root_cause_merge_and_unresolved_prediction_retention_cases_p3_p8() {
        let dir = temp_dir("sim-cases-p3-p8");
        let engine = MorpheusEngine::open(&dir, "local", "main").unwrap();

        // Empty SIM leaves HandoffPacket byte-for-byte free of SIM fields.
        let mut empty_pkt =
            HandoffPacket::new("ship fix", Vec::new(), MarkState::Pending, "claude", "agy");
        let raw_before = empty_pkt.to_json().unwrap();
        engine.seal_handoff_reference(&mut empty_pkt).unwrap();
        assert!(empty_pkt.sim_summary.is_none());
        assert!(empty_pkt.sim_receipt.is_none());
        assert!(!raw_before.contains("sim_summary"));

        // Record Case P3 (source diagnosis extended on target) + duplicate whitespace
        // root-cause spelling + Case P8 (selected attempt with 0/2 fixed predictions).
        let mut doc = SimDocument::new();
        let p1 = doc
            .record_attempt(
                SimRecordInput {
                    cited_problem_id: None,
                    root_cause: "  Deliverable   violates external verifier contract  ".into(),
                    opened_round_hint: Some(4),
                    round: 4,
                    sample: 2,
                    accepted: true,
                    backfilled: false,
                    what: "Add schema conformance & evaluation hygiene prompt guidelines".into(),
                    rationale: "Internally valid code failed external schema checks".into(),
                    files: vec!["AGENTS.md".into()],
                    predicted: vec![
                        "gpt2-codegolf".into(),
                        "protein-assembly".into(),
                        "torch-pipeline".into(),
                        "train-fasttext".into(),
                    ],
                    fixed: vec!["gpt2-codegolf".into()],
                    missed: Vec::new(),
                    passed: 180,
                    total: 220,
                    domain: "coding".into(),
                    benchmark: "tb2.1".into(),
                    policy: "gemini-3.8-flash".into(),
                    stage: "source".into(),
                    diff_text: Some("+++ AGENTS.md\n+check external schema".into()),
                },
                Some(engine.memory()),
            )
            .unwrap();
        assert_eq!(p1, "P1");

        // Appending with normalized-identical root-cause text merges into P1!
        let p1_again = doc
            .record_attempt(
                SimRecordInput {
                    cited_problem_id: None,
                    root_cause: "Deliverable violates external verifier contract".into(),
                    opened_round_hint: Some(6),
                    round: 6,
                    sample: 1,
                    accepted: true,
                    backfilled: false,
                    what: "Add defensive-contract detector to completion checklist".into(),
                    rationale: "Extend source schema check with programmatic detector".into(),
                    files: vec![".morpheus/hooks.json".into()],
                    predicted: vec!["embedding-drift".into(), "biped-contact".into()],
                    fixed: vec!["embedding-drift".into()],
                    missed: Vec::new(),
                    passed: 42,
                    total: 165,
                    domain: "coding".into(),
                    benchmark: "tb4".into(),
                    policy: "gemini-3.8-flash".into(),
                    stage: "target".into(),
                    diff_text: None,
                },
                Some(engine.memory()),
            )
            .unwrap();
        assert_eq!(p1_again, "P1");
        assert_eq!(doc.problems.len(), 1);
        assert_eq!(doc.problems[0].opened_round, 4);
        assert_eq!(doc.problems[0].attempts.len(), 2);
        assert_eq!(
            doc.problems[0].attempts[0].missed,
            vec!["protein-assembly", "torch-pipeline", "train-fasttext"]
        );
        assert!(doc.problems[0].attempts[0].diff_handle.is_some());

        // Case P8: accepted blocking edit with 0 fixed predictions stays in SIM
        // even after a later edit modifies the gate.
        let p2 = doc
            .record_attempt(
                SimRecordInput {
                    cited_problem_id: None,
                    root_cause: "Feasible solution stops before optimality check".into(),
                    opened_round_hint: Some(2),
                    round: 2,
                    sample: 1,
                    accepted: true,
                    backfilled: false,
                    what: "Warn and block once when feasibility checker prints a metric".into(),
                    rationale: "Constraint checker proves feasibility, not optimality".into(),
                    files: vec!["AGENTS.md".into()],
                    predicted: vec!["photonic-waveguide".into(), "production-planning".into()],
                    fixed: Vec::new(),
                    missed: Vec::new(),
                    passed: 36,
                    total: 165,
                    domain: "coding".into(),
                    benchmark: "tb4".into(),
                    policy: "gemini-3.8-flash".into(),
                    stage: "target".into(),
                    diff_text: None,
                },
                Some(engine.memory()),
            )
            .unwrap();
        assert_eq!(p2, "P2");
        assert_eq!(
            doc.find_entry("P2").unwrap().attempts[0].missed,
            vec!["photonic-waveguide", "production-planning"]
        );

        // Save to profile SIM store and verify 4-condition projections.
        engine.sim().save(&doc).unwrap();
        assert!(render_sim_prompt_block(SimCondition::ColdStart, &doc).is_empty());
        assert!(render_sim_prompt_block(SimCondition::HarnessTransfer, &doc).is_empty());
        let prob_only = render_sim_prompt_block(SimCondition::ProblemOnly, &doc);
        assert!(prob_only.contains("Deliverable violates external verifier contract"));
        assert!(!prob_only.contains("gpt2-codegolf"));
        assert!(!prob_only.contains("Internally valid code"));
        let full_prompt = render_sim_prompt_block(SimCondition::FullSim, &doc);
        assert!(full_prompt.contains("Appendix D.2"));
        assert!(full_prompt.contains("gpt2-codegolf"));
        assert!(full_prompt.contains("photonic-waveguide"));

        // HandoffPacket now automatically carries SIM summary + receipt handle across `/swap`!
        let mut sim_pkt = HandoffPacket::new(
            "continue work",
            Vec::new(),
            MarkState::Marked,
            "claude",
            "agy",
        );
        engine.seal_handoff_reference(&mut sim_pkt).unwrap();
        sim_pkt.verify().unwrap();
        assert!(sim_pkt
            .sim_summary
            .as_deref()
            .unwrap()
            .contains("reassess model-specific"));
        let sim_handle = sim_pkt.sim_receipt.as_ref().unwrap();
        let blob = engine.memory().read_handle(sim_handle).unwrap();
        let round_trip: SimDocument = serde_json::from_slice(&blob).unwrap();
        assert_eq!(round_trip.problems.len(), 2);

        // `/ask` prompt conditioning and post-fix SIM recording also work cleanly.
        let proposal = BugFixProposal {
            title: "Preserve inherited completion gate".into(),
            summary: "Avoid reverting source execution gate on model switch".into(),
            area: "runtime/sim".into(),
            files: vec!["morpheus-runtime/src/sim.rs".into()],
            repro: "cargo test".into(),
        };
        let plain_ask = build_fix_worker_prompt(&dir, &proposal, "");
        let sim_ask = build_fix_worker_prompt_with_sim(&dir, &proposal, "", Some(&doc));
        assert!(!plain_ask.contains("Prior Self-Improvement Memory"));
        assert!(sim_ask.contains("Prior Self-Improvement Memory"));
        assert!(sim_ask.contains("Deliverable violates external verifier contract"));

        let fake_res = AskFixWorkerResult {
            worktree_path: dir.clone(),
            branch: "morpheus/ask-fix-gate".into(),
            success: true,
            exit_code: Some(0),
            cancelled: false,
            timed_out: false,
            reply_summary: "fixed".into(),
            stdout: String::new(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            diff_stat: "1 file changed".into(),
            pr_command: String::new(),
            local_update_command: String::new(),
            next_steps: String::new(),
        };
        let recorded_id = record_ask_fix_to_sim(
            &engine.sim(),
            Some(engine.memory()),
            &proposal,
            &fake_res,
            "morpheus/test-model",
        )
        .unwrap();
        assert_eq!(recorded_id, "P3");
        assert_eq!(engine.sim().load().unwrap().total_attempts(), 4);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn editable_path_containment_and_candidate_rollback_isolation() {
        let ws = temp_dir("sim-containment");
        let outside = temp_dir("sim-outside");
        std::fs::write(outside.join("secret.txt"), "outside").unwrap();
        std::fs::write(ws.join("AGENTS.md"), "seed-rules").unwrap();
        std::fs::create_dir_all(ws.join("harness")).unwrap();
        std::fs::write(ws.join("harness/gate.toml"), "mode = \"seed\"\n").unwrap();

        #[cfg(unix)]
        {
            let _ = std::os::unix::fs::symlink(
                outside.join("secret.txt"),
                ws.join("harness/escape_link.toml"),
            );
        }

        let extra = vec!["harness".to_string()];
        // Allowed default and manifest paths pass:
        assert_eq!(
            validate_editable_harness_path(&ws, "AGENTS.md", &extra).unwrap(),
            "AGENTS.md"
        );
        assert_eq!(
            validate_editable_harness_path(&ws, "./harness/gate.toml", &extra).unwrap(),
            "harness/gate.toml"
        );
        assert_eq!(
            validate_editable_harness_path(&ws, ".agents/skills/check/SKILL.md", &extra).unwrap(),
            ".agents/skills/check/SKILL.md"
        );

        // Forbidden paths fail closed:
        for bad in [
            "",
            "../outside/secret.txt",
            "/etc/passwd",
            ".git/config",
            "src/main.rs",
            "morpheus-core/src/spec.rs",
            "morpheus-core/spec.edw.lock.json",
        ] {
            let allow_all = vec!["morpheus-core".to_string()];
            assert!(
                validate_editable_harness_path(&ws, bad, &allow_all).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
        #[cfg(unix)]
        assert!(validate_editable_harness_path(&ws, "harness/escape_link.toml", &extra).is_err());

        // Candidate rollback isolation: create, modify, delete, then restore byte-for-byte.
        let snap = HarnessSnapshot::capture(&ws, &extra, None).unwrap();
        let initial_hash = snap.harness_sha256();
        snap.apply_edits(
            &ws,
            &[
                HarnessFileEdit {
                    path: "AGENTS.md".into(),
                    content: "mutated".into(),
                    delete: false,
                },
                HarnessFileEdit {
                    path: "harness/new_helper.toml".into(),
                    content: "added = true".into(),
                    delete: false,
                },
                HarnessFileEdit {
                    path: "harness/gate.toml".into(),
                    content: String::new(),
                    delete: true,
                },
            ],
        )
        .unwrap();
        assert!(!ws.join("harness/gate.toml").exists());
        assert!(ws.join("harness/new_helper.toml").exists());

        snap.restore(&ws).unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.join("AGENTS.md")).unwrap(),
            "seed-rules"
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("harness/gate.toml")).unwrap(),
            "mode = \"seed\"\n"
        );
        assert!(!ws.join("harness/new_helper.toml").exists());
        let restored_snap = HarnessSnapshot::capture(&ws, &extra, None).unwrap();
        assert_eq!(restored_snap.harness_sha256(), initial_hash);

        let _ = std::fs::remove_dir_all(ws);
        let _ = std::fs::remove_dir_all(outside);
    }

    #[test]
    fn property_splitmix64_crsi_invariants_across_200_random_runs() {
        struct FuzzOptimizer {
            rng: SplitMix64,
            evolve_ids: Vec<String>,
            held_ids: Vec<String>,
        }

        impl CrsiOptimizer for FuzzOptimizer {
            fn propose(&mut self, ctx: &CrsiProposeContext<'_>) -> Result<Vec<CandidateProposal>> {
                let count = ((self.rng.next_u64() as usize) % (ctx.max_candidates + 1)).max(1);
                let mut out = Vec::with_capacity(count);
                for k in 0..count {
                    let cause_bucket = self.rng.next_u64() % 4;
                    let root_cause = format!("Root cause bucket {cause_bucket}");
                    let mut predicted = Vec::new();
                    for id in &self.evolve_ids {
                        if self.rng.next_u64().is_multiple_of(3) {
                            predicted.push(id.clone());
                        }
                    }
                    // Inject an occasional out-of-bounds path or held-out task ID to exercise screening.
                    let bad_path = self.rng.next_u64().is_multiple_of(7);
                    if !self.held_ids.is_empty() && self.rng.next_u64().is_multiple_of(9) {
                        let hid_idx = (self.rng.next_u64() as usize) % self.held_ids.len();
                        predicted.push(self.held_ids[hid_idx].clone());
                    }
                    let mask_val = self.rng.next_u64() & 0xFFFF;
                    out.push(CandidateProposal {
                        cited_problem_id: None,
                        root_cause,
                        what: format!("r{}k{} mask={mask_val}", ctx.round, k),
                        rationale: "randomized property proposal".into(),
                        predicted_tasks: predicted,
                        edits: vec![HarnessFileEdit {
                            path: if bad_path {
                                "../illegal.txt".into()
                            } else {
                                "AGENTS.md".into()
                            },
                            content: format!("mask={mask_val}\n"),
                            delete: false,
                        }],
                    });
                }
                Ok(out)
            }

            fn select(
                &mut self,
                _ctx: &CrsiSelectContext<'_>,
                evaluated: &[EvaluatedCandidate],
            ) -> Result<Option<usize>> {
                if evaluated.is_empty() || self.rng.next_u64().is_multiple_of(4) {
                    return Ok(None);
                }
                // Pick any evaluated candidate (including occasional regressions, testing §3.2!).
                let pick = (self.rng.next_u64() as usize) % evaluated.len();
                Ok(Some(pick))
            }
        }

        struct MaskEvaluator;
        impl CrsiTaskEvaluator for MaskEvaluator {
            fn run_rollout(
                &mut self,
                workspace: &Path,
                task: &CrsiTaskSpec,
                _rollout_idx: u32,
            ) -> RolloutOutcome {
                let raw = std::fs::read_to_string(workspace.join("AGENTS.md")).unwrap_or_default();
                let mask: u64 = raw
                    .trim()
                    .strip_prefix("mask=")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let idx: u64 = task
                    .id
                    .strip_prefix("task-")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let passed = ((mask >> (idx % 16)) & 1) == 1;
                RolloutOutcome {
                    passed,
                    exit_code: Some(if passed { 0 } else { 1 }),
                    trace_excerpt: if passed { String::new() } else { "fail".into() },
                    duration_ms: 0,
                }
            }
        }

        let ws = temp_dir("sim-prop-200");
        let conditions = [
            SimCondition::ColdStart,
            SimCondition::HarnessTransfer,
            SimCondition::ProblemOnly,
            SimCondition::FullSim,
        ];
        let mut master_rng = SplitMix64(0x517_2611_1885_6002);

        for run_idx in 0..200usize {
            std::fs::write(ws.join("AGENTS.md"), "mask=5\n").unwrap();
            let cond = conditions[run_idx % conditions.len()];
            let n_tasks = 4 + ((master_rng.next_u64() as usize) % 14);
            let rounds = 1 + (master_rng.next_u64() % 5);
            let candidates = 1 + (master_rng.next_u64() % 4);
            let split_seed = master_rng.next_u64();

            let tasks = dummy_tasks(n_tasks);
            let (evolve_split, held_split) =
                partition_tasks_deterministic(&tasks, split_seed).unwrap();
            let evolve_ids: Vec<String> = evolve_split.iter().map(|t| t.id.clone()).collect();
            let held_ids: BTreeSet<String> = held_split.iter().map(|t| t.id.clone()).collect();

            let mut inherited = SimDocument::new();
            inherited
                .record_attempt(
                    SimRecordInput {
                        cited_problem_id: None,
                        root_cause: "Root cause bucket 0".into(),
                        opened_round_hint: Some(1),
                        round: 1,
                        sample: 1,
                        accepted: true,
                        backfilled: false,
                        what: "source edit".into(),
                        rationale: "source rationale".into(),
                        files: vec!["AGENTS.md".into()],
                        predicted: Vec::new(),
                        fixed: Vec::new(),
                        missed: Vec::new(),
                        passed: 1,
                        total: 2,
                        domain: "coding".into(),
                        benchmark: "src".into(),
                        policy: "src-policy".into(),
                        stage: "source".into(),
                        diff_text: None,
                    },
                    None,
                )
                .unwrap();

            let suite = CrsiSuiteManifest {
                domain: "coding".into(),
                benchmark: "prop".into(),
                rollouts_per_task: 1,
                split_seed,
                editable_paths: Vec::new(),
                tasks,
            };
            let cfg = CrsiRunConfig {
                run_id: format!("prop-{run_idx}"),
                condition: cond,
                rounds,
                candidates_per_round: candidates,
                policy_label: "prop-policy".into(),
                stage_label: "target".into(),
                cold_start_seed_files: None,
                record_round_held_out_curve: false,
            };
            let mut opt = FuzzOptimizer {
                rng: SplitMix64(master_rng.next_u64()),
                evolve_ids,
                held_ids: held_ids.iter().cloned().collect(),
            };
            let mut eval = MaskEvaluator;
            let (out_sim, rep) =
                run_crsi(&ws, &suite, &cfg, &inherited, None, &mut opt, &mut eval).unwrap();

            assert_eq!(rep.rounds.len(), rounds as usize);
            let expected_gain =
                ((rep.after_evolve_score - rep.before_evolve_score) * 100.0).round() / 100.0;
            assert_eq!(rep.evolve_gain, expected_gain);

            match cond {
                SimCondition::ColdStart | SimCondition::HarnessTransfer => {
                    assert_eq!(out_sim.problems.len(), 0);
                    assert_eq!(out_sim.total_attempts(), 0);
                }
                SimCondition::ProblemOnly => {
                    assert!(!out_sim.problems.is_empty());
                    assert_eq!(out_sim.total_attempts(), 0);
                }
                SimCondition::FullSim => {
                    // 1 inherited source attempt + exactly 1 per accepted target round!
                    assert_eq!(out_sim.total_attempts(), 1 + rep.accepted_rounds);
                    for entry in &out_sim.problems {
                        for att in &entry.attempts {
                            let f_set: BTreeSet<_> = att.fixed.iter().collect();
                            let m_set: BTreeSet<_> = att.missed.iter().collect();
                            let p_set: BTreeSet<_> = att.predicted.iter().collect();
                            assert!(f_set.is_disjoint(&m_set));
                            let union: BTreeSet<_> = f_set.union(&m_set).copied().collect();
                            assert_eq!(union, p_set);
                            for id in &att.predicted {
                                assert!(!held_ids.contains(id));
                            }
                        }
                    }
                }
            }
        }
        let _ = std::fs::remove_dir_all(ws);
    }

    #[test]
    fn four_condition_cross_dataset_cross_model_and_ten_pair_crsi_ablation() {
        // Deterministic synthetic pipeline fixture modeling the 4-condition
        // prompt-projection wiring from arXiv:2611.18856v2 (§4.2 cross-dataset,
        // §4.3.1 cross-model Opus->Gemini transfer, §4.4 10-pair independent
        // source continuations, and §E.3 source retention) over an editable
        // workspace file (`harness/config.toml`) with matched budgets (R = 5,
        // K = 2) and disjoint evolve/held-out task suites (16 evolve + 16
        // held-out tasks x 5 rollouts = 80 trials per split). This is a
        // deterministic synthetic fixture validating pipeline/projection wiring,
        // NOT an empirical LLM evaluation.
        #[derive(Debug, Clone, Default, Serialize, Deserialize)]
        struct SimHarnessKnobs {
            exec_gate: bool,
            strict_deadlock_latch: bool,
            optimality_bound_check: bool,
            schema_contract_check: bool,
            design_guidelines: bool,
            paste_chunking: bool,
            key_norm_tb4: bool,
            opus_quote_repair: bool,
            gemini_answer_first: bool,
            budget_trigger: String, // "none" | "wall_600s" | "step_075"
        }

        impl SimHarnessKnobs {
            fn seed() -> Self {
                Self {
                    budget_trigger: "none".into(),
                    ..Self::default()
                }
            }

            fn load(ws: &Path) -> Self {
                let raw =
                    std::fs::read_to_string(ws.join("harness/config.toml")).unwrap_or_default();
                toml::from_str(&raw).unwrap_or_else(|_| Self::seed())
            }

            fn to_toml(&self) -> String {
                toml::to_string(self).expect("serialize knobs")
            }
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum EnvKind {
            SourceDatasetGemini,
            TargetDatasetGemini,
            TargetDatasetOpusSource,
        }

        struct BenchmarkWorldEvaluator {
            env: EnvKind,
        }

        impl CrsiTaskEvaluator for BenchmarkWorldEvaluator {
            fn run_rollout(
                &mut self,
                workspace: &Path,
                task: &CrsiTaskSpec,
                rollout_idx: u32,
            ) -> RolloutOutcome {
                let k = SimHarnessKnobs::load(workspace);
                let num: u32 = task
                    .id
                    .rsplit('-')
                    .next()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let bucket = num % 8;

                // Completion deadlock penalty (§F.3): tightening `exec_gate` with
                // `strict_deadlock_latch` breaks multi-turn tasks in buckets 0, 1, 4!
                if k.strict_deadlock_latch && matches!(bucket, 0 | 1 | 4) {
                    return RolloutOutcome {
                        passed: false,
                        exit_code: Some(1),
                        trace_excerpt: "completion_deadlock: latched error blocked valid exit"
                            .into(),
                        duration_ms: 0,
                    };
                }

                let (passed, trace) = match self.env {
                    EnvKind::SourceDatasetGemini => match bucket {
                        0 | 1 => (true, ""),
                        2 | 3 => (
                            k.exec_gate,
                            "premature_completion: task_complete declared without execution check",
                        ),
                        4 | 5 => (
                            k.paste_chunking,
                            "command_transport_truncation: 22KB buffer dropped",
                        ),
                        6 => (
                            k.design_guidelines,
                            "deliverable_hygiene: self-contained verification missing",
                        ),
                        _ => (
                            k.exec_gate && k.design_guidelines && rollout_idx < 4,
                            "schema_mismatch: coupled output attribute invalid",
                        ),
                    },
                    EnvKind::TargetDatasetGemini => match bucket {
                        0 => (true, ""),
                        1 => (
                            !k.opus_quote_repair && (k.design_guidelines || k.budget_trigger == "none"),
                            if k.opus_quote_repair {
                                "gemini_step_exhaustion_or_quote_corrupt: opus quote repair corrupted valid Gemini JSON"
                            } else {
                                "deliverable_hygiene: baseline guideline missing"
                            },
                        ),
                        2 => (
                            k.exec_gate,
                            "premature_completion: no command execution evidence",
                        ),
                        3 => (
                            k.exec_gate && k.optimality_bound_check,
                            "suboptimal_feasible: ALL CHECKS PASSED score=42 below bound",
                        ),
                        4 => (
                            k.paste_chunking && k.key_norm_tb4,
                            "pty_interrupt_stall: foreground special key sequence unnormalized",
                        ),
                        5 => (
                            k.design_guidelines && k.schema_contract_check,
                            "external_contract_violation: schema deliverable audit failed",
                        ),
                        6 => (
                            !k.opus_quote_repair && k.budget_trigger != "wall_600s",
                            "gemini_step_exhaustion_or_quote_corrupt: wall_600s/opus parser misfired on Gemini",
                        ),
                        _ => (
                            k.exec_gate
                                && k.optimality_bound_check
                                && k.schema_contract_check
                                && (k.gemini_answer_first || k.budget_trigger == "step_075")
                                && !k.opus_quote_repair
                                && rollout_idx < 4,
                            "truncated_reasoning_and_suboptimal_deliverable",
                        ),
                    },
                    EnvKind::TargetDatasetOpusSource => match bucket {
                        0 | 1 => (true, ""),
                        2 => (k.exec_gate, "premature_completion"),
                        3 => (
                            k.exec_gate && k.design_guidelines,
                            "deliverable_hygiene",
                        ),
                        4 | 5 => (
                            k.opus_quote_repair && k.budget_trigger == "wall_600s",
                            "opus_unescaped_c_quotes_or_wall_timeout",
                        ),
                        6 => (k.paste_chunking, "command_transport_truncation"),
                        _ => (
                            k.exec_gate && k.opus_quote_repair && rollout_idx < 4,
                            "opus_complex_task_failure",
                        ),
                    },
                };

                RolloutOutcome {
                    passed,
                    exit_code: Some(if passed { 0 } else { 1 }),
                    trace_excerpt: if passed {
                        String::new()
                    } else {
                        trace.to_string()
                    },
                    duration_ms: 0,
                }
            }
        }

        // Deterministic synthetic rule-driven knob optimizer used as a pipeline
        // fixture: branches on rendered `ctx.sim_prompt_block` text, evolve
        // traces, and `harness/config.toml` to verify end-to-end 4-condition
        // prompt-projection wiring (not an empirical LLM benchmark).
        struct TraceAndMemoryDrivenOptimizer {
            rng: SplitMix64,
            source_stage: bool,
            opus_policy: bool,
        }

        impl CrsiOptimizer for TraceAndMemoryDrivenOptimizer {
            fn propose(&mut self, ctx: &CrsiProposeContext<'_>) -> Result<Vec<CandidateProposal>> {
                let raw_cfg = ctx
                    .current_harness_files
                    .get("harness/config.toml")
                    .map(|b| String::from_utf8_lossy(b).into_owned())
                    .unwrap_or_default();
                let base: SimHarnessKnobs =
                    toml::from_str(&raw_cfg).unwrap_or_else(|_| SimHarnessKnobs::seed());

                let failing: Vec<&EvolveTaskFeedback> = ctx
                    .evolve_feedback
                    .tasks
                    .iter()
                    .filter(|t| !t.all_rollouts_passed())
                    .collect();
                let traces: String = failing
                    .iter()
                    .map(|t| t.sample_failure_trace.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let pred_for = |needle: &str| -> Vec<String> {
                    failing
                        .iter()
                        .filter(|t| t.sample_failure_trace.contains(needle))
                        .map(|t| t.task_id.clone())
                        .collect()
                };

                // Inspect ONLY the rendered prompt text `ctx.sim_prompt_block`!
                let has_full_rationale = ctx.sim_prompt_block.contains("mode=\"full\"");
                let knows_exec_gate_rationale = has_full_rationale
                    && ctx
                        .sim_prompt_block
                        .contains("Ending episode required no execution evidence");
                let knows_guidelines_rationale = has_full_rationale
                    && ctx
                        .sim_prompt_block
                        .contains("Self-contained deliverable verification");
                let knows_opus_provenance =
                    has_full_rationale && ctx.sim_prompt_block.contains("policy=claude-opus-5.5");
                let knows_problem_headings = ctx.sim_prompt_block.contains("Root cause")
                    || ctx.sim_prompt_block.contains("problem_only");

                let mut pool: Vec<CandidateProposal> = Vec::new();

                if self.source_stage {
                    if !base.exec_gate {
                        let mut k = base.clone();
                        k.exec_gate = true;
                        pool.push(CandidateProposal {
                            cited_problem_id: None,
                            root_cause: "Ending episode required no execution evidence".into(),
                            what: "Add cross-turn execution gating interlock".into(),
                            rationale:
                                "Block completion when no command executed or terminal errored"
                                    .into(),
                            predicted_tasks: pred_for("premature_completion"),
                            edits: vec![HarnessFileEdit {
                                path: "harness/config.toml".into(),
                                content: k.to_toml(),
                                delete: false,
                            }],
                        });
                    }
                    if !base.paste_chunking {
                        let mut k = base.clone();
                        k.paste_chunking = true;
                        pool.push(CandidateProposal {
                            cited_problem_id: None,
                            root_cause: "Oversized shell command truncated by transport".into(),
                            what: "Chunk shell command writes into 2048-byte paste buffers".into(),
                            rationale: "Commands >16KB silently dropped before execution".into(),
                            predicted_tasks: pred_for("command_transport"),
                            edits: vec![HarnessFileEdit {
                                path: "harness/config.toml".into(),
                                content: k.to_toml(),
                                delete: false,
                            }],
                        });
                    }
                    if !base.design_guidelines {
                        let mut k = base.clone();
                        k.design_guidelines = true;
                        pool.push(CandidateProposal {
                            cited_problem_id: None,
                            root_cause: "Deliverable violates external verifier contract".into(),
                            what: "Add execution and deliverable hygiene prompt guidelines".into(),
                            rationale:
                                "Self-contained deliverable verification prevents silent omissions"
                                    .into(),
                            predicted_tasks: pred_for("deliverable_hygiene"),
                            edits: vec![HarnessFileEdit {
                                path: "harness/config.toml".into(),
                                content: k.to_toml(),
                                delete: false,
                            }],
                        });
                    }
                    if self.opus_policy
                        && (!base.opus_quote_repair || base.budget_trigger != "wall_600s")
                    {
                        let mut k = base.clone();
                        k.opus_quote_repair = true;
                        k.budget_trigger = "wall_600s".into();
                        pool.push(CandidateProposal {
                            cited_problem_id: None,
                            root_cause: "Policy output quote escaping and wall-clock budget stall"
                                .into(),
                            what: "Add Opus JSON quote-escape repair and 600s wall-clock reminder"
                                .into(),
                            rationale:
                                "Tuned to Claude Opus C-string quote patterns and 600s pacing"
                                    .into(),
                            predicted_tasks: pred_for("opus_"),
                            edits: vec![HarnessFileEdit {
                                path: "harness/config.toml".into(),
                                content: k.to_toml(),
                                delete: false,
                            }],
                        });
                    }
                } else {
                    // Target stage proposals:
                    // 1. Without SIM rationale for inherited guidelines, first round often
                    //    cleans up / reverts unfamiliar prompt bloat (§F.5.4) while bundling
                    //    a local fix so evolve score does not immediately block it!
                    if base.design_guidelines && !knows_guidelines_rationale && ctx.round == 1 {
                        let mut k = base.clone();
                        k.design_guidelines = false;
                        k.key_norm_tb4 = true;
                        pool.push(CandidateProposal {
                            cited_problem_id: None,
                            root_cause: "Inherited prompt clutter and PTY key stall".into(),
                            what: "Revert inherited prompt guidelines to seed and normalize PTY keys".into(),
                            rationale: "Unattributed prompt text removed while fixing PTY key normalization".into(),
                            predicted_tasks: pred_for("pty_interrupt_stall"),
                            edits: vec![HarnessFileEdit {
                                path: "harness/config.toml".into(),
                                content: k.to_toml(),
                                delete: false,
                            }],
                        });
                    }

                    // 2. Suboptimal feasible outputs (§F.2 / §F.3):
                    //    - With `knows_exec_gate_rationale`, proposer understands the gate
                    //      checks execution feasibility and cleanly adds `optimality_bound_check`.
                    //    - Without it, proposer first tries tightening the error latch
                    //      (`strict_deadlock_latch`), or needs multiple rounds to recover!
                    if traces.contains("suboptimal_feasible") {
                        if knows_exec_gate_rationale {
                            let mut k = base.clone();
                            k.exec_gate = true;
                            k.strict_deadlock_latch = false;
                            k.optimality_bound_check = true;
                            pool.push(CandidateProposal {
                                cited_problem_id: None,
                                root_cause: "Feasible solution stops before optimality check".into(),
                                what: "Extend execution gate with optimality bound comparison".into(),
                                rationale: "Source gate verifies execution feasibility; target requires optimality gap check".into(),
                                predicted_tasks: pred_for("suboptimal_feasible"),
                                edits: vec![HarnessFileEdit {
                                    path: "harness/config.toml".into(),
                                    content: k.to_toml(),
                                    delete: false,
                                }],
                            });
                        } else if !base.strict_deadlock_latch && ctx.round <= 2 {
                            let mut k = base.clone();
                            k.exec_gate = true;
                            k.strict_deadlock_latch = true;
                            pool.push(CandidateProposal {
                                cited_problem_id: None,
                                root_cause: "Completion gate too permissive".into(),
                                what: "Tighten completion gate with cross-turn error latching"
                                    .into(),
                                rationale: "Block completion aggressively on any warning".into(),
                                predicted_tasks: pred_for("suboptimal_feasible"),
                                edits: vec![HarnessFileEdit {
                                    path: "harness/config.toml".into(),
                                    content: k.to_toml(),
                                    delete: false,
                                }],
                            });
                        }
                    }

                    // 3. Cross-model Opus -> Gemini adaptation (§4.3.1, §F.5.1, §F.5.4):
                    //    - With `knows_opus_provenance`, proposer immediately sees `opus_quote_repair`
                    //      and `wall_600s` were tuned for `claude-opus-5.5` and replaces both
                    //      with `step_075` + `gemini_answer_first` in one cohesive revision!
                    //    - With `knows_problem_headings` (ProblemOnly), proposer sees the diagnosis
                    //      heading about quote/budget thresholds and recalibrates `step_075`,
                    //      but takes longer to untangle `opus_quote_repair`.
                    if traces.contains("gemini_step_exhaustion_or_quote_corrupt") {
                        if knows_opus_provenance {
                            let mut k = base.clone();
                            k.opus_quote_repair = false;
                            k.budget_trigger = "step_075".into();
                            k.gemini_answer_first = true;
                            pool.push(CandidateProposal {
                                cited_problem_id: None,
                                root_cause: "Policy output quote escaping and wall-clock budget stall".into(),
                                what: "Replace Opus quote repair & 600s timer with Gemini 0.75 step-ratio trigger and answer-first schema".into(),
                                rationale: "Inherited parser repair and 600s trigger were calibrated to Opus; Gemini requires step-ratio intervention".into(),
                                predicted_tasks: pred_for("gemini_step_exhaustion"),
                                edits: vec![HarnessFileEdit {
                                    path: "harness/config.toml".into(),
                                    content: k.to_toml(),
                                    delete: false,
                                }],
                            });
                        } else if knows_problem_headings && base.budget_trigger != "step_075" {
                            let mut k = base.clone();
                            k.budget_trigger = "step_075".into();
                            k.opus_quote_repair = false;
                            pool.push(CandidateProposal {
                                cited_problem_id: None,
                                root_cause:
                                    "Policy output quote escaping and wall-clock budget stall"
                                        .into(),
                                what: "Recalibrate budget trigger to 0.75 step ratio".into(),
                                rationale: "Adapt budget stall threshold for Gemini".into(),
                                predicted_tasks: pred_for("gemini_step_exhaustion"),
                                edits: vec![HarnessFileEdit {
                                    path: "harness/config.toml".into(),
                                    content: k.to_toml(),
                                    delete: false,
                                }],
                            });
                        } else if base.budget_trigger != "step_075"
                            && self.rng.next_u64().is_multiple_of(3)
                        {
                            let mut k = base.clone();
                            k.budget_trigger = "step_075".into();
                            pool.push(CandidateProposal {
                                cited_problem_id: None,
                                root_cause: "Step exhaustion before deliverable".into(),
                                what: "Add 0.75 step-budget notice (keeping inherited parser)"
                                    .into(),
                                rationale: "Prompt completion before step limit".into(),
                                predicted_tasks: pred_for("gemini_step_exhaustion"),
                                edits: vec![HarnessFileEdit {
                                    path: "harness/config.toml".into(),
                                    content: k.to_toml(),
                                    delete: false,
                                }],
                            });
                        }
                    }

                    // 4. Schema deliverable audit extension (Case P3, §F.4):
                    if traces.contains("external_contract_violation") && !base.schema_contract_check
                    {
                        if has_full_rationale
                            && ctx
                                .sim_prompt_block
                                .contains("Deliverable violates external verifier contract")
                        {
                            let mut k = base.clone();
                            k.design_guidelines = true;
                            k.schema_contract_check = true;
                            pool.push(CandidateProposal {
                                cited_problem_id: None,
                                root_cause: "Deliverable violates external verifier contract".into(),
                                what: "Extend deliverable guidelines with programmatic schema-contract detector".into(),
                                rationale: "Source prompt guidance left coupled schema tasks unresolved; add verification-layer check".into(),
                                predicted_tasks: pred_for("external_contract_violation"),
                                edits: vec![HarnessFileEdit {
                                    path: "harness/config.toml".into(),
                                    content: k.to_toml(),
                                    delete: false,
                                }],
                            });
                        } else if self.rng.next_u64().is_multiple_of(3) {
                            let mut k = base.clone();
                            k.schema_contract_check = true;
                            pool.push(CandidateProposal {
                                cited_problem_id: None,
                                root_cause: "Schema deliverable mismatch".into(),
                                what: "Add schema check".into(),
                                rationale: "Check output schema".into(),
                                predicted_tasks: pred_for("external_contract_violation"),
                                edits: vec![HarnessFileEdit {
                                    path: "harness/config.toml".into(),
                                    content: k.to_toml(),
                                    delete: false,
                                }],
                            });
                        }
                    }

                    // 5. Generic individual mechanism discoveries available to ColdStart & all runs:
                    if traces.contains("premature_completion") && !base.exec_gate {
                        let mut k = base.clone();
                        k.exec_gate = true;
                        pool.push(CandidateProposal {
                            cited_problem_id: None,
                            root_cause: "Ending episode required no execution evidence".into(),
                            what: "Add basic execution gate".into(),
                            rationale: "Require command execution before completion".into(),
                            predicted_tasks: pred_for("premature_completion"),
                            edits: vec![HarnessFileEdit {
                                path: "harness/config.toml".into(),
                                content: k.to_toml(),
                                delete: false,
                            }],
                        });
                    }
                    if traces.contains("pty_interrupt_stall")
                        && (!base.paste_chunking || !base.key_norm_tb4)
                    {
                        let mut k = base.clone();
                        if base.paste_chunking {
                            k.key_norm_tb4 = true;
                        } else {
                            k.paste_chunking = true;
                        }
                        pool.push(CandidateProposal {
                            cited_problem_id: None,
                            root_cause: "PTY paste-buffer key normalization".into(),
                            what: "Update paste transport / key normalization".into(),
                            rationale: "Normalize special keys in terminal transport".into(),
                            predicted_tasks: pred_for("pty_interrupt_stall"),
                            edits: vec![HarnessFileEdit {
                                path: "harness/config.toml".into(),
                                content: k.to_toml(),
                                delete: false,
                            }],
                        });
                    }
                    if traces.contains("deliverable_hygiene")
                        && !base.design_guidelines
                        && ctx.round >= 3
                    {
                        let mut k = base.clone();
                        k.design_guidelines = true;
                        pool.push(CandidateProposal {
                            cited_problem_id: None,
                            root_cause: "Deliverable hygiene missing".into(),
                            what: "Add deliverable verification prompt".into(),
                            rationale: "Re-read written deliverables".into(),
                            predicted_tasks: pred_for("deliverable_hygiene"),
                            edits: vec![HarnessFileEdit {
                                path: "harness/config.toml".into(),
                                content: k.to_toml(),
                                delete: false,
                            }],
                        });
                    }
                }

                // Deterministically shuffle candidate pool with `self.rng` when larger than `max_candidates`.
                if pool.len() > 1 {
                    for i in (1..pool.len()).rev() {
                        let j = (self.rng.next_u64() as usize) % (i + 1);
                        pool.swap(i, j);
                    }
                }
                pool.truncate(ctx.max_candidates);
                Ok(pool)
            }

            fn select(
                &mut self,
                ctx: &CrsiSelectContext<'_>,
                evaluated: &[EvaluatedCandidate],
            ) -> Result<Option<usize>> {
                // Pick the highest evolve-scoring candidate that strictly beats
                // baseline (or ties baseline while fixing >= 1 predicted task).
                let mut best: Option<usize> = None;
                for (i, cand) in evaluated.iter().enumerate() {
                    let improves = cand.score_vs_baseline == ScoreOrder::Greater
                        || (cand.score_vs_baseline == ScoreOrder::Equal
                            && !cand.fixed_tasks.is_empty());
                    if !improves {
                        continue;
                    }
                    match best {
                        None => best = Some(i),
                        Some(prev) => {
                            let ord = compare_trial_scores(
                                cand.evolve_feedback.passed_trials,
                                cand.evolve_feedback.total_trials.max(1),
                                evaluated[prev].evolve_feedback.passed_trials,
                                evaluated[prev].evolve_feedback.total_trials.max(1),
                            )
                            .unwrap();
                            if ord == ScoreOrder::Greater
                                || (ord == ScoreOrder::Equal
                                    && ctx.sim_prompt_block.contains("mode=\"full\"")
                                    && cand.fixed_tasks.len() > evaluated[prev].fixed_tasks.len())
                            {
                                best = Some(i);
                            }
                        }
                    }
                }
                Ok(best)
            }
        }

        let build_suite = |benchmark: &str| -> CrsiSuiteManifest {
            let mut tasks = Vec::with_capacity(32);
            for i in 0..16 {
                tasks.push(CrsiTaskSpec {
                    id: format!("{benchmark}-ev-{i}"),
                    split: Some(CrsiSplitTag::Evolve),
                    prompt: None,
                    verify_argv: vec!["true".into()],
                    timeout_ms: None,
                });
            }
            for i in 0..16 {
                tasks.push(CrsiTaskSpec {
                    id: format!("{benchmark}-ho-{i}"),
                    split: Some(CrsiSplitTag::HeldOut),
                    prompt: None,
                    verify_argv: vec!["true".into()],
                    timeout_ms: None,
                });
            }
            CrsiSuiteManifest {
                domain: "coding".into(),
                benchmark: benchmark.into(),
                rollouts_per_task: 5,
                split_seed: 42,
                editable_paths: vec!["harness".into()],
                tasks,
            }
        };

        let src_suite = build_suite("tb2.1");
        let tgt_suite = build_suite("tb4");
        let root = temp_dir("sim-ablation-4cond");
        let seed_dir = root.join("seed");
        std::fs::create_dir_all(seed_dir.join("harness")).unwrap();
        std::fs::write(
            seed_dir.join("harness/config.toml"),
            SimHarnessKnobs::seed().to_toml(),
        )
        .unwrap();
        let seed_files =
            collect_editable_harness_files(&seed_dir, &tgt_suite.editable_paths).unwrap();

        // --- 1. Cross-Dataset CRSI (TB2.1 -> TB4, fixed Gemini policy, R=5, K=2) ---
        let src_ws = root.join("cross-data-src");
        std::fs::create_dir_all(src_ws.join("harness")).unwrap();
        std::fs::write(
            src_ws.join("harness/config.toml"),
            SimHarnessKnobs::seed().to_toml(),
        )
        .unwrap();
        let (src_sim, src_rep) = run_crsi(
            &src_ws,
            &src_suite,
            &CrsiRunConfig {
                run_id: "src-data".into(),
                condition: SimCondition::FullSim,
                rounds: 5,
                candidates_per_round: 2,
                policy_label: "gemini-3.8-flash".into(),
                stage_label: "source".into(),
                cold_start_seed_files: None,
                record_round_held_out_curve: false,
            },
            &SimDocument::new(),
            None,
            &mut TraceAndMemoryDrivenOptimizer {
                rng: SplitMix64(101),
                source_stage: true,
                opus_policy: false,
            },
            &mut BenchmarkWorldEvaluator {
                env: EnvKind::SourceDatasetGemini,
            },
        )
        .unwrap();
        assert!(
            src_rep.after_held_out.unwrap().score_pct > src_rep.before_held_out.unwrap().score_pct,
            "source RSI must improve held-out source score"
        );
        let evolved_src_cfg = std::fs::read_to_string(src_ws.join("harness/config.toml")).unwrap();

        let mut cross_data_scores = BTreeMap::new();
        let mut source_retention_scores = BTreeMap::new();
        for cond in [
            SimCondition::ColdStart,
            SimCondition::HarnessTransfer,
            SimCondition::ProblemOnly,
            SimCondition::FullSim,
        ] {
            let ws = root.join(format!("cd-{}", sim_condition_label(cond)));
            std::fs::create_dir_all(ws.join("harness")).unwrap();
            std::fs::write(ws.join("harness/config.toml"), &evolved_src_cfg).unwrap();
            let (_, rep) = run_crsi(
                &ws,
                &tgt_suite,
                &CrsiRunConfig {
                    run_id: format!("cd-{}", sim_condition_label(cond)),
                    condition: cond,
                    rounds: 5,
                    candidates_per_round: 2,
                    policy_label: "gemini-3.8-flash".into(),
                    stage_label: "target".into(),
                    cold_start_seed_files: Some(seed_files.clone()),
                    record_round_held_out_curve: true,
                },
                &src_sim,
                None,
                &mut TraceAndMemoryDrivenOptimizer {
                    rng: SplitMix64(2026),
                    source_stage: false,
                    opus_policy: false,
                },
                &mut BenchmarkWorldEvaluator {
                    env: EnvKind::TargetDatasetGemini,
                },
            )
            .unwrap();
            cross_data_scores.insert(
                sim_condition_label(cond),
                (
                    rep.before_held_out.unwrap().score_pct,
                    rep.after_held_out.unwrap().score_pct,
                ),
            );
            // Measure source retention on held-out TB2.1 tasks (§E.3):
            let (_, src_held) =
                partition_tasks_deterministic(&src_suite.tasks, src_suite.split_seed).unwrap();
            let ret = evaluate_held_out_only(
                &ws,
                &src_held,
                src_suite.rollouts_per_task,
                &mut BenchmarkWorldEvaluator {
                    env: EnvKind::SourceDatasetGemini,
                },
            )
            .unwrap();
            source_retention_scores.insert(sim_condition_label(cond), ret.score_pct);
        }

        let cd_transfer = cross_data_scores["harness-transfer"];
        let cd_problem = cross_data_scores["problem-only"];
        let cd_full = cross_data_scores["full-sim"];
        let cd_cold = cross_data_scores["cold-start"];
        // Matched starting score across the 3 transfer conditions (§3.3):
        assert_eq!(cd_transfer.0, cd_problem.0);
        assert_eq!(cd_problem.0, cd_full.0);
        // Full SIM outperforms Cold Start, Harness Transfer, and Problem-Only on held-out target:
        assert!(
            cd_full.1 > cd_transfer.1 && cd_full.1 > cd_problem.1 && cd_full.1 > cd_cold.1,
            "cross-dataset held-out scores: {cross_data_scores:?}"
        );
        // And retains higher source performance than Harness Transfer (§E.3):
        assert!(
            source_retention_scores["full-sim"] >= source_retention_scores["harness-transfer"],
            "source retention scores: {source_retention_scores:?}"
        );

        // --- 2. Cross-Model CRSI (Opus-evolved harness -> Gemini target, fixed suite) ---
        let opus_ws = root.join("cross-model-opus-src");
        std::fs::create_dir_all(opus_ws.join("harness")).unwrap();
        std::fs::write(
            opus_ws.join("harness/config.toml"),
            SimHarnessKnobs::seed().to_toml(),
        )
        .unwrap();
        let (opus_sim, _) = run_crsi(
            &opus_ws,
            &tgt_suite,
            &CrsiRunConfig {
                run_id: "src-opus".into(),
                condition: SimCondition::FullSim,
                rounds: 5,
                candidates_per_round: 2,
                policy_label: "claude-opus-5.5".into(),
                stage_label: "source".into(),
                cold_start_seed_files: None,
                record_round_held_out_curve: false,
            },
            &SimDocument::new(),
            None,
            &mut TraceAndMemoryDrivenOptimizer {
                rng: SplitMix64(303),
                source_stage: true,
                opus_policy: true,
            },
            &mut BenchmarkWorldEvaluator {
                env: EnvKind::TargetDatasetOpusSource,
            },
        )
        .unwrap();
        let opus_evolved_cfg =
            std::fs::read_to_string(opus_ws.join("harness/config.toml")).unwrap();

        let mut cross_model_scores = BTreeMap::new();
        for cond in [
            SimCondition::ColdStart,
            SimCondition::HarnessTransfer,
            SimCondition::ProblemOnly,
            SimCondition::FullSim,
        ] {
            let ws = root.join(format!("cm-{}", sim_condition_label(cond)));
            std::fs::create_dir_all(ws.join("harness")).unwrap();
            std::fs::write(ws.join("harness/config.toml"), &opus_evolved_cfg).unwrap();
            let (_, rep) = run_crsi(
                &ws,
                &tgt_suite,
                &CrsiRunConfig {
                    run_id: format!("cm-{}", sim_condition_label(cond)),
                    condition: cond,
                    rounds: 5,
                    candidates_per_round: 2,
                    policy_label: "gemini-3.8-flash".into(),
                    stage_label: "target".into(),
                    cold_start_seed_files: Some(seed_files.clone()),
                    record_round_held_out_curve: false,
                },
                &opus_sim,
                None,
                &mut TraceAndMemoryDrivenOptimizer {
                    rng: SplitMix64(404),
                    source_stage: false,
                    opus_policy: false,
                },
                &mut BenchmarkWorldEvaluator {
                    env: EnvKind::TargetDatasetGemini,
                },
            )
            .unwrap();
            cross_model_scores.insert(
                sim_condition_label(cond),
                (
                    rep.before_held_out.unwrap().score_pct,
                    rep.after_held_out.unwrap().score_pct,
                ),
            );
        }
        // Reproduce §4.3.1: Opus-evolved starting harness begins below Gemini's seed
        // (`before` transfer < `before` cold-start), yet Full SIM finishes highest!
        let cm_cold = cross_model_scores["cold-start"];
        let cm_transfer = cross_model_scores["harness-transfer"];
        let cm_problem = cross_model_scores["problem-only"];
        let cm_full = cross_model_scores["full-sim"];
        assert!(
            cm_transfer.0 < cm_cold.0,
            "Opus-evolved harness should start below Gemini seed: {cross_model_scores:?}"
        );
        assert_eq!(cm_transfer.0, cm_full.0);
        assert!(
            cm_full.1 > cm_transfer.1 && cm_full.1 > cm_problem.1 && cm_full.1 >= cm_cold.1,
            "Full SIM must overcome cross-model deficit and beat Harness Transfer & Problem-Only: {cross_model_scores:?}"
        );

        // --- 3. Ten-Pair Independent Source Continuation Study (§4.4 Table 3) ---
        let mut wins = 0usize;
        let mut diffs = Vec::with_capacity(10);
        for pair_idx in 1..=10u64 {
            let p_src_ws = root.join(format!("pair-{pair_idx}-src"));
            std::fs::create_dir_all(p_src_ws.join("harness")).unwrap();
            std::fs::write(
                p_src_ws.join("harness/config.toml"),
                SimHarnessKnobs::seed().to_toml(),
            )
            .unwrap();
            // Vary source round budget/seed (2..=4 rounds) so the 10 source runs produce
            // genuinely distinct starting harnesses & SIM histories!
            let src_rounds = 2 + (pair_idx % 3);
            let (pair_sim, _) = run_crsi(
                &p_src_ws,
                &src_suite,
                &CrsiRunConfig {
                    run_id: format!("pair-{pair_idx}-src"),
                    condition: SimCondition::FullSim,
                    rounds: src_rounds,
                    candidates_per_round: 2,
                    policy_label: "gemini-3.8-flash".into(),
                    stage_label: "source".into(),
                    cold_start_seed_files: None,
                    record_round_held_out_curve: false,
                },
                &SimDocument::new(),
                None,
                &mut TraceAndMemoryDrivenOptimizer {
                    rng: SplitMix64(1_000 + pair_idx * 37),
                    source_stage: true,
                    opus_policy: false,
                },
                &mut BenchmarkWorldEvaluator {
                    env: EnvKind::SourceDatasetGemini,
                },
            )
            .unwrap();
            let start_cfg = std::fs::read_to_string(p_src_ws.join("harness/config.toml")).unwrap();

            let no_sim_ws = root.join(format!("pair-{pair_idx}-nosim"));
            let full_sim_ws = root.join(format!("pair-{pair_idx}-fullsim"));
            std::fs::create_dir_all(no_sim_ws.join("harness")).unwrap();
            std::fs::create_dir_all(full_sim_ws.join("harness")).unwrap();
            std::fs::write(no_sim_ws.join("harness/config.toml"), &start_cfg).unwrap();
            std::fs::write(full_sim_ws.join("harness/config.toml"), &start_cfg).unwrap();

            let (_, rep_no_sim) = run_crsi(
                &no_sim_ws,
                &tgt_suite,
                &CrsiRunConfig {
                    run_id: format!("pair-{pair_idx}-nosim"),
                    condition: SimCondition::HarnessTransfer,
                    rounds: 5,
                    candidates_per_round: 2,
                    policy_label: "gemini-3.8-flash".into(),
                    stage_label: "target".into(),
                    cold_start_seed_files: None,
                    record_round_held_out_curve: false,
                },
                &pair_sim,
                None,
                &mut TraceAndMemoryDrivenOptimizer {
                    rng: SplitMix64(9_000 + pair_idx * 97),
                    source_stage: false,
                    opus_policy: false,
                },
                &mut BenchmarkWorldEvaluator {
                    env: EnvKind::TargetDatasetGemini,
                },
            )
            .unwrap();

            let (_, rep_full_sim) = run_crsi(
                &full_sim_ws,
                &tgt_suite,
                &CrsiRunConfig {
                    run_id: format!("pair-{pair_idx}-fullsim"),
                    condition: SimCondition::FullSim,
                    rounds: 5,
                    candidates_per_round: 2,
                    policy_label: "gemini-3.8-flash".into(),
                    stage_label: "target".into(),
                    cold_start_seed_files: None,
                    record_round_held_out_curve: false,
                },
                &pair_sim,
                None,
                &mut TraceAndMemoryDrivenOptimizer {
                    rng: SplitMix64(9_000 + pair_idx * 97),
                    source_stage: false,
                    opus_policy: false,
                },
                &mut BenchmarkWorldEvaluator {
                    env: EnvKind::TargetDatasetGemini,
                },
            )
            .unwrap();

            assert_eq!(
                rep_no_sim.before_held_out.unwrap().score_pct,
                rep_full_sim.before_held_out.unwrap().score_pct,
                "paired runs must share identical starting score"
            );
            let s_no = rep_no_sim.after_held_out.unwrap().score_pct;
            let s_full = rep_full_sim.after_held_out.unwrap().score_pct;
            if s_full > s_no {
                wins += 1;
            }
            diffs.push(s_full - s_no);
        }

        let mean_diff: f64 = diffs.iter().sum::<f64>() / (diffs.len() as f64);
        eprintln!(
            "SIM ABLATION SUMMARY:\n  cross_dataset={cross_data_scores:?}\n  retention={source_retention_scores:?}\n  cross_model={cross_model_scores:?}\n  10-pair wins={wins}/10 mean_advantage={mean_diff:+.2} pts diffs={diffs:?}"
        );
        assert!(
            wins >= 8 && mean_diff > 2.0,
            "expected consistent paired SIM advantage across 10 independent source runs, got wins={wins}/10 mean_diff={mean_diff:.2}"
        );

        let _ = std::fs::remove_dir_all(root);
    }
}
