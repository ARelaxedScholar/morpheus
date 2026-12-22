use vstd::prelude::*;

verus! {

// ============================================================================
// Self-Improvement Memory (SIM) & Continual Recursive Self-Improvement (CRSI)
// Verified Pure Kernel (Yu et al., 2026, arXiv:2611.18856v2).
//
// Refinement boundary:
//   - Inside this Verus module:
//     1. Disjoint evolve vs. held-out task splits and strict non-interference
//        firewall (held-out trajectories and scores can never enter proposer,
//        selector, or SIM transitions: §3.1, §4.1, Appendix B.2).
//     2. Pre-evaluation prediction binding restricted to the evolve split and
//        exact post-evaluation partition (`fixed` disjoint from `missed`,
//        `fixed | missed == predicted`, zero held-out overlap: §3.2, App. D.3).
//     3. Exact integer rational trial-score comparison (`p1 * t2` vs `p2 * t1`
//        bounded by `MAX_TRIALS_BOUND = 1_000_000_000`, avoiding IEEE-754 float
//        rounding in selection and regression checks).
//     4. Equation (3) round transition: stutter invariance when no candidate is
//        accepted (`H_r == H_{r-1}` and `M_r == M_{r-1}`), and selected-only
//        monotonic append when a candidate is accepted (even if `fixed == 0` or
//        trials regressed, preserving `opened_round` and all prior attempts).
//     5. Deterministic lossless merging of entries sharing an identical
//        normalized root-cause key (`opened_round = min`, `attempts = a + b`:
//        §3.2, Appendix D.1).
//     6. Four transfer-condition memory projections (`ColdStart`,
//        `HarnessTransfer`, `ProblemOnly`, `FullSim`: §3.3, Appendix C.3) and
//        strict round/candidate fuel termination.
//   - Outside this Verus module (`morpheus-runtime` / `morpheus-cli`):
//     UTF-8 string normalization, SHA-256 hashing of root-cause strings into
//     64-bit `problem_key`s, JSON I/O (`sim.json`), IEEE-754 2-decimal percentage
//     formatting, Git checkpoint/worktree rollback, and subprocess/HTTP calls.
// ============================================================================

/// Upper bound on total trials per evaluation (`10^9`), guaranteeing that exact
/// cross-multiplication `p1 * t2` fits in `u64` (`10^18 < u64::MAX`).
pub const MAX_TRIALS_BOUND: u64 = 1_000_000_000u64;

/// Hard ceiling on CRSI optimization rounds per run.
pub const HARD_MAX_CRSI_ROUNDS: u64 = 64u64;

/// Hard ceiling on candidate proposals per CRSI round.
pub const HARD_MAX_CRSI_CANDIDATES: u64 = 32u64;

/// Dataset split tag (§3.1, Appendix B.2).
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum TaskSplit {
    Evolve,
    HeldOut,
}

/// Memory transfer condition across source -> target CRSI (§3.3, Appendix C.3).
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum SimCondition {
    /// Seed harness `H_0`, no SIM read or updated.
    ColdStart,
    /// Source-evolved harness `H_src*`, no SIM read or updated.
    HarnessTransfer,
    /// Source-evolved harness `H_src*`, root-cause diagnoses only (no outcomes).
    ProblemOnly,
    /// Source-evolved harness `H_src*`, full SIM inherited and updated.
    FullSim,
}

/// Closed deterministic refusal vocabulary for SIM and CRSI transitions.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum SimRefusal {
    /// Evolve split must contain at least one task.
    EmptyEvolveSplit,
    /// Evolve and held-out task masks overlap (`D_evolve ∩ D_eval != ∅`).
    SplitOverlap,
    /// Attempted to feed held-out split feedback into proposer, selector, or SIM.
    HeldOutFeedbackLeak,
    /// Candidate predicted fixing a task outside the evolve split.
    PredictedOutsideEvolve,
    /// Trial counts violated `0 < total <= MAX_TRIALS_BOUND` or `passed <= total`.
    InvalidTrialCounts,
    /// Round budget is exhausted or exceeds the declared run ceiling.
    RoundBudgetExhausted,
    /// Candidate count or selected candidate index is out of bounds.
    CandidateOutOfBounds,
    /// Attempted to merge two SIM entries with distinct root-cause keys.
    MismatchedRootCauseMerge,
}

/// Exact integer score ordering without IEEE-754 float rounding.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum ScoreOrder {
    Less,
    Equal,
    Greater,
}

/// Verified pre- and post-evaluation outcome record for one attempt (§3.2, App. D.3).
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct PredictionOutcome {
    pub predicted_mask: u64,
    pub fixed_mask: u64,
    pub missed_mask: u64,
    pub passed_trials: u64,
    pub total_trials: u64,
}

/// Verified attempt record stored inside a SIM problem entry (§3.2, App. D.3).
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct SimAttemptRecord {
    pub round: u64,
    pub sample: u64,
    pub problem_key: u64,
    pub modification_hash: u64,
    pub outcome: PredictionOutcome,
    pub domain_key: u64,
    pub policy_key: u64,
}

/// Ghost specification view of a SIM problem entry `e_c = (c, [(m_j, rho_j, o_j, p_j)])`.
pub struct SimEntrySpec {
    pub problem_key: u64,
    pub opened_round: u64,
    pub attempts: Seq<SimAttemptRecord>,
}

/// Executable SIM problem entry holding its ordered attempt history.
#[derive(Debug)]
pub struct SimEntryRecord {
    pub problem_key: u64,
    pub opened_round: u64,
    pub attempts: Vec<SimAttemptRecord>,
}

impl View for SimEntryRecord {
    type V = SimEntrySpec;

    open spec fn view(&self) -> SimEntrySpec {
        SimEntrySpec {
            problem_key: self.problem_key,
            opened_round: self.opened_round,
            attempts: self.attempts@,
        }
    }
}

/// Selector decision at round `r` (Equation 1 & Equation 3).
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum SimRoundSelection {
    NoneAccepted,
    Accepted {
        candidate_idx: u64,
        candidate_harness_id: u64,
        attempt: SimAttemptRecord,
    },
}

/// Fuel and candidate bounds for one CRSI round transition (`apply_crsi_round`).
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct CrsiRoundBudget {
    pub remaining_rounds: u64,
    pub max_rounds: u64,
    pub candidate_count: u64,
    pub max_candidates_per_round: u64,
}

/// Verified state after executing one CRSI round transition (Equation 3).
#[derive(Debug)]
pub struct CrsiRoundTransition {
    pub next_harness_id: u64,
    pub next_remaining_rounds: u64,
    pub accepted: bool,
    pub entries: Vec<SimEntryRecord>,
}

/// Summary of what a `SimCondition` exposes to the Proposer and Selector (§3.3).
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct SimProjectionSummary {
    pub visible_problems: usize,
    pub visible_attempts: usize,
    pub exposes_outcomes_and_provenance: bool,
}

// ----------------------------------------------------------------------------
// Pure Specification Predicates & Functions
// ----------------------------------------------------------------------------

pub open spec fn valid_splits_spec(evolve_mask: u64, held_out_mask: u64) -> bool {
    evolve_mask != 0u64 && (evolve_mask & held_out_mask) == 0u64
}

pub open spec fn split_refusal_spec(evolve_mask: u64, held_out_mask: u64) -> Option<SimRefusal> {
    if evolve_mask == 0u64 {
        Option::Some(SimRefusal::EmptyEvolveSplit)
    } else if (evolve_mask & held_out_mask) != 0u64 {
        Option::Some(SimRefusal::SplitOverlap)
    } else {
        Option::None
    }
}

pub open spec fn valid_trials_spec(passed_trials: u64, total_trials: u64) -> bool {
    total_trials > 0u64 && total_trials <= MAX_TRIALS_BOUND && passed_trials <= total_trials
}

pub open spec fn predicted_within_evolve_spec(predicted_mask: u64, evolve_mask: u64) -> bool {
    (predicted_mask & evolve_mask) == predicted_mask
}

pub open spec fn reconcile_outcome_spec(
    evolve_mask: u64,
    predicted_mask: u64,
    passed_evolve_tasks_mask: u64,
    passed_trials: u64,
    total_trials: u64,
) -> PredictionOutcome {
    let effective_passed = passed_evolve_tasks_mask & evolve_mask;
    PredictionOutcome {
        predicted_mask,
        fixed_mask: predicted_mask & effective_passed,
        missed_mask: predicted_mask & (!effective_passed),
        passed_trials,
        total_trials,
    }
}

/// Optimizer feedback gate: refuses invalid splits and held-out requests, and
/// filters the combined observation mask
/// `observed_evolve_mask | (observed_held_out_mask & held_out_mask)`
/// strictly through `& evolve_mask`.
pub open spec fn gate_optimizer_feedback_spec(
    split: TaskSplit,
    evolve_mask: u64,
    held_out_mask: u64,
    observed_evolve_mask: u64,
    observed_held_out_mask: u64,
) -> Result<u64, SimRefusal> {
    match split_refusal_spec(evolve_mask, held_out_mask) {
        Option::Some(r) => Result::Err(r),
        Option::None => match split {
            TaskSplit::HeldOut => Result::Err(SimRefusal::HeldOutFeedbackLeak),
            TaskSplit::Evolve => {
                let combined_obs =
                    observed_evolve_mask | (observed_held_out_mask & held_out_mask);
                Result::Ok(combined_obs & evolve_mask)
            },
        },
    }
}

/// Exact deterministic refusal specification for `reconcile_predictions`.
pub open spec fn reconcile_refusal_spec(
    evolve_mask: u64,
    held_out_mask: u64,
    predicted_mask: u64,
    passed_trials: u64,
    total_trials: u64,
) -> Option<SimRefusal> {
    match split_refusal_spec(evolve_mask, held_out_mask) {
        Option::Some(r) => Option::Some(r),
        Option::None => {
            if !predicted_within_evolve_spec(predicted_mask, evolve_mask) {
                Option::Some(SimRefusal::PredictedOutsideEvolve)
            } else if !valid_trials_spec(passed_trials, total_trials) {
                Option::Some(SimRefusal::InvalidTrialCounts)
            } else {
                Option::None
            }
        },
    }
}

/// Pure total specification of `reconcile_predictions`.
pub open spec fn reconcile_predictions_spec(
    evolve_mask: u64,
    held_out_mask: u64,
    predicted_mask: u64,
    passed_evolve_tasks_mask: u64,
    passed_trials: u64,
    total_trials: u64,
) -> Result<PredictionOutcome, SimRefusal> {
    match reconcile_refusal_spec(
        evolve_mask,
        held_out_mask,
        predicted_mask,
        passed_trials,
        total_trials,
    ) {
        Option::Some(r) => Result::Err(r),
        Option::None => Result::Ok(reconcile_outcome_spec(
            evolve_mask,
            predicted_mask,
            passed_evolve_tasks_mask,
            passed_trials,
            total_trials,
        )),
    }
}

/// Spec view of a vector of `SimEntryRecord`s.
pub open spec fn entries_view(entries: Seq<SimEntryRecord>) -> Seq<SimEntrySpec> {
    entries.map_values(|e: SimEntryRecord| e@)
}

/// Total recorded attempts across a sequence of SIM entries.
pub open spec fn total_attempts_spec(entries: Seq<SimEntrySpec>) -> nat
    decreases entries.len(),
{
    if entries.len() == 0 {
        0
    } else {
        total_attempts_spec(entries.drop_last()) + entries.last().attempts.len()
    }
}

/// Saturating `usize` projection of `total_attempts_spec(entries)`.
pub open spec fn saturating_total_attempts_spec(entries: Seq<SimEntrySpec>) -> usize {
    let total = total_attempts_spec(entries);
    if total <= usize::MAX as nat {
        total as usize
    } else {
        usize::MAX
    }
}

/// Strip all attempt histories while preserving every root-cause heading's
/// `problem_key` and `opened_round` (`SimCondition::ProblemOnly`, §3.3).
pub open spec fn strip_attempts_spec(entries: Seq<SimEntrySpec>) -> Seq<SimEntrySpec> {
    entries.map_values(|e: SimEntrySpec| SimEntrySpec {
        problem_key: e.problem_key,
        opened_round: e.opened_round,
        attempts: Seq::empty(),
    })
}

/// Exact `SimCondition::ProblemOnly` state update on an accepted round:
/// preserves all existing root-cause headings with empty attempt histories,
/// and opens a new heading `(attempt.problem_key, attempt.round, [])` iff
/// `attempt.problem_key` is not already tracked.
pub open spec fn record_problem_only_spec(
    entries: Seq<SimEntrySpec>,
    attempt: SimAttemptRecord,
) -> Seq<SimEntrySpec> {
    let stripped = strip_attempts_spec(entries);
    if has_problem_key_before(entries, entries.len() as int, attempt.problem_key) {
        stripped
    } else {
        stripped.push(SimEntrySpec {
            problem_key: attempt.problem_key,
            opened_round: attempt.round,
            attempts: Seq::empty(),
        })
    }
}

/// Round-budget validity predicate for `apply_crsi_round`.
pub open spec fn valid_round_budget_spec(remaining_rounds: u64, max_rounds: u64) -> bool {
    max_rounds > 0u64
        && max_rounds <= HARD_MAX_CRSI_ROUNDS
        && remaining_rounds > 0u64
        && remaining_rounds <= max_rounds
}

/// Candidate-budget validity predicate for `apply_crsi_round`:
/// `max_candidates_per_round` must be in `1..=HARD_MAX_CRSI_CANDIDATES`, and
/// `candidate_count` may be `0` when all proposals were screened out
/// (`NoneAccepted`) or up to `max_candidates_per_round`.
pub open spec fn valid_candidate_budget_spec(
    candidate_count: u64,
    max_candidates_per_round: u64,
) -> bool {
    max_candidates_per_round > 0u64
        && max_candidates_per_round <= HARD_MAX_CRSI_CANDIDATES
        && candidate_count <= max_candidates_per_round
}

/// Exact deterministic refusal specification for `apply_crsi_round`.
pub open spec fn crsi_round_refusal_spec(
    remaining_rounds: u64,
    max_rounds: u64,
    candidate_count: u64,
    max_candidates_per_round: u64,
    selection: SimRoundSelection,
) -> Option<SimRefusal> {
    if !valid_round_budget_spec(remaining_rounds, max_rounds) {
        Option::Some(SimRefusal::RoundBudgetExhausted)
    } else if !valid_candidate_budget_spec(candidate_count, max_candidates_per_round) {
        Option::Some(SimRefusal::CandidateOutOfBounds)
    } else {
        match selection {
            SimRoundSelection::NoneAccepted => Option::None,
            SimRoundSelection::Accepted {
                candidate_idx,
                attempt,
                ..
            } => {
                if candidate_idx >= candidate_count {
                    Option::Some(SimRefusal::CandidateOutOfBounds)
                } else if !valid_trials_spec(
                    attempt.outcome.passed_trials,
                    attempt.outcome.total_trials,
                ) {
                    Option::Some(SimRefusal::InvalidTrialCounts)
                } else {
                    Option::None
                }
            },
        }
    }
}

/// Whether `condition` retains any SIM entries across rounds (§3.3, Table C.3).
pub open spec fn condition_retains_entries(condition: SimCondition) -> bool {
    match condition {
        SimCondition::ColdStart => false,
        SimCondition::HarnessTransfer => false,
        SimCondition::ProblemOnly => true,
        SimCondition::FullSim => true,
    }
}

/// Whether `condition` exposes attempt modifications, outcomes, and provenance.
pub open spec fn condition_exposes_attempts(condition: SimCondition) -> bool {
    match condition {
        SimCondition::ColdStart => false,
        SimCondition::HarnessTransfer => false,
        SimCondition::ProblemOnly => false,
        SimCondition::FullSim => true,
    }
}

/// Whether any entry in `entries[0..upto]` already has `problem_key`.
pub open spec fn has_problem_key_before(
    entries: Seq<SimEntrySpec>,
    upto: int,
    problem_key: u64,
) -> bool {
    exists|k: int| 0 <= k < upto && (#[trigger] entries[k]).problem_key == problem_key
}

/// Pure specification of appending one accepted attempt to SIM (§3.2, App. D.1):
/// appends to the first matching `problem_key` (preserving `opened_round` and
/// all prior attempts as an exact prefix), or opens a new entry at the end.
pub open spec fn append_attempt_to_first_match_spec(
    entries: Seq<SimEntrySpec>,
    idx: int,
    attempt: SimAttemptRecord,
) -> Seq<SimEntrySpec>
    decreases entries.len() - idx,
{
    if idx < 0 || idx >= entries.len() {
        entries.push(SimEntrySpec {
            problem_key: attempt.problem_key,
            opened_round: attempt.round,
            attempts: Seq::empty().push(attempt),
        })
    } else if entries[idx].problem_key == attempt.problem_key {
        entries.update(
            idx,
            SimEntrySpec {
                problem_key: entries[idx].problem_key,
                opened_round: entries[idx].opened_round,
                attempts: entries[idx].attempts.push(attempt),
            },
        )
    } else {
        append_attempt_to_first_match_spec(entries, idx + 1, attempt)
    }
}

pub open spec fn append_attempt_spec(
    entries: Seq<SimEntrySpec>,
    attempt: SimAttemptRecord,
) -> Seq<SimEntrySpec> {
    append_attempt_to_first_match_spec(entries, 0, attempt)
}

pub open spec fn merge_entries_spec(a: SimEntrySpec, b: SimEntrySpec) -> SimEntrySpec {
    SimEntrySpec {
        problem_key: a.problem_key,
        opened_round: if a.opened_round <= b.opened_round {
            a.opened_round
        } else {
            b.opened_round
        },
        attempts: a.attempts + b.attempts,
    }
}

pub open spec fn compare_scores_spec(p1: u64, t1: u64, p2: u64, t2: u64) -> ScoreOrder {
    let lhs: int = (p1 as int) * (t2 as int);
    let rhs: int = (p2 as int) * (t1 as int);
    if lhs < rhs {
        ScoreOrder::Less
    } else if lhs > rhs {
        ScoreOrder::Greater
    } else {
        ScoreOrder::Equal
    }
}

// ----------------------------------------------------------------------------
// Central Mathematical Proofs & Theorems
// ----------------------------------------------------------------------------

/// Theorem 1 (Held-Out Non-Interference Firewall):
/// Given any two combined observation worlds `(obs_a, held_obs_a)` and
/// `(obs_b, held_obs_b)` that agree on all `evolve_mask` bits
/// (`(obs_a & evolve_mask) == (obs_b & evolve_mask)`) while differing
/// arbitrarily on `held_out_mask` (both inside `obs_a`/`obs_b` and in
/// `held_obs_a`/`held_obs_b`), BOTH `gate_optimizer_feedback_spec` AND
/// `reconcile_predictions_spec` produce identical outputs and have zero
/// overlap with `held_out_mask` (§3.1, §3.2, Appendix B.2).
pub proof fn lemma_held_out_non_interference(
    split: TaskSplit,
    evolve_mask: u64,
    held_out_mask: u64,
    obs_a: u64,
    obs_b: u64,
    held_obs_a: u64,
    held_obs_b: u64,
    predicted_mask: u64,
    passed_trials: u64,
    total_trials: u64,
)
    requires
        (obs_a & evolve_mask) == (obs_b & evolve_mask),
    ensures
        gate_optimizer_feedback_spec(
            split,
            evolve_mask,
            held_out_mask,
            obs_a,
            held_obs_a,
        ) == gate_optimizer_feedback_spec(
            split,
            evolve_mask,
            held_out_mask,
            obs_b,
            held_obs_b,
        ),
        match gate_optimizer_feedback_spec(
            split,
            evolve_mask,
            held_out_mask,
            obs_a,
            held_obs_a,
        ) {
            Result::Ok(admitted) => {
                &&& split == TaskSplit::Evolve
                &&& valid_splits_spec(evolve_mask, held_out_mask)
                &&& admitted == (obs_a & evolve_mask)
                &&& (admitted & held_out_mask) == 0u64
                &&& (admitted & evolve_mask) == admitted
            },
            Result::Err(_) => {
                !valid_splits_spec(evolve_mask, held_out_mask) || split == TaskSplit::HeldOut
            },
        },
        reconcile_predictions_spec(
            evolve_mask,
            held_out_mask,
            predicted_mask,
            obs_a | (held_obs_a & held_out_mask),
            passed_trials,
            total_trials,
        ) == reconcile_predictions_spec(
            evolve_mask,
            held_out_mask,
            predicted_mask,
            obs_b | (held_obs_b & held_out_mask),
            passed_trials,
            total_trials,
        ),
        match reconcile_predictions_spec(
            evolve_mask,
            held_out_mask,
            predicted_mask,
            obs_a | (held_obs_a & held_out_mask),
            passed_trials,
            total_trials,
        ) {
            Result::Ok(out) => {
                &&& (out.fixed_mask & held_out_mask) == 0u64
                &&& (out.missed_mask & held_out_mask) == 0u64
            },
            Result::Err(_) => true,
        },
{
    assert((evolve_mask & held_out_mask) == 0u64
        && (obs_a & evolve_mask) == (obs_b & evolve_mask)
        ==> (((obs_a | (held_obs_a & held_out_mask)) & evolve_mask) == (obs_a & evolve_mask))
            && (((obs_b | (held_obs_b & held_out_mask)) & evolve_mask) == (obs_b & evolve_mask))
            && (((obs_a | (held_obs_a & held_out_mask)) & evolve_mask)
                == ((obs_b | (held_obs_b & held_out_mask)) & evolve_mask))
            && ((((obs_a | (held_obs_a & held_out_mask)) & evolve_mask) & held_out_mask) == 0u64)
            && ((((obs_a | (held_obs_a & held_out_mask)) & evolve_mask) & evolve_mask)
                == ((obs_a | (held_obs_a & held_out_mask)) & evolve_mask))) by (bit_vector);

    if valid_splits_spec(evolve_mask, held_out_mask)
        && predicted_within_evolve_spec(predicted_mask, evolve_mask)
    {
        lemma_prediction_partition(
            evolve_mask,
            held_out_mask,
            predicted_mask,
            obs_a | (held_obs_a & held_out_mask),
        );
    }
}

/// Corollary of Theorem 1: flipping any arbitrary subset `held_delta & held_out_mask`
/// of held-out bits in a combined observation mask `obs` leaves `obs & evolve_mask`
/// invariant and produces identical gated feedback and reconciled predictions.
pub proof fn lemma_held_out_xor_non_interference(
    split: TaskSplit,
    evolve_mask: u64,
    held_out_mask: u64,
    obs: u64,
    held_delta: u64,
    held_obs_a: u64,
    held_obs_b: u64,
    predicted_mask: u64,
    passed_trials: u64,
    total_trials: u64,
)
    requires
        valid_splits_spec(evolve_mask, held_out_mask),
    ensures
        ((obs ^ (held_delta & held_out_mask)) & evolve_mask) == (obs & evolve_mask),
        gate_optimizer_feedback_spec(
            split,
            evolve_mask,
            held_out_mask,
            obs,
            held_obs_a,
        ) == gate_optimizer_feedback_spec(
            split,
            evolve_mask,
            held_out_mask,
            obs ^ (held_delta & held_out_mask),
            held_obs_b,
        ),
        reconcile_predictions_spec(
            evolve_mask,
            held_out_mask,
            predicted_mask,
            obs,
            passed_trials,
            total_trials,
        ) == reconcile_predictions_spec(
            evolve_mask,
            held_out_mask,
            predicted_mask,
            obs ^ (held_delta & held_out_mask),
            passed_trials,
            total_trials,
        ),
{
    let obs_flipped = obs ^ (held_delta & held_out_mask);
    assert((evolve_mask & held_out_mask) == 0u64
        ==> (((obs ^ (held_delta & held_out_mask)) & evolve_mask) == (obs & evolve_mask)))
        by (bit_vector);
    lemma_held_out_non_interference(
        split,
        evolve_mask,
        held_out_mask,
        obs,
        obs_flipped,
        held_obs_a,
        held_obs_b,
        predicted_mask,
        passed_trials,
        total_trials,
    );
    lemma_held_out_non_interference(
        split,
        evolve_mask,
        held_out_mask,
        obs,
        obs_flipped,
        0u64,
        0u64,
        predicted_mask,
        passed_trials,
        total_trials,
    );
    assert((obs | (0u64 & held_out_mask)) == obs) by (bit_vector);
    assert((obs_flipped | (0u64 & held_out_mask)) == obs_flipped) by (bit_vector);
}

/// Bitwise partition lemma for pre-evaluation predictions vs post-evaluation
/// outcomes (`fixed` and `missed` partition `predicted` and never touch
/// `held_out_mask`).
pub proof fn lemma_prediction_partition(
    evolve_mask: u64,
    held_out_mask: u64,
    predicted_mask: u64,
    passed_evolve_tasks_mask: u64,
)
    requires
        valid_splits_spec(evolve_mask, held_out_mask),
        predicted_within_evolve_spec(predicted_mask, evolve_mask),
    ensures
        ((predicted_mask & (passed_evolve_tasks_mask & evolve_mask))
            & (predicted_mask & !(passed_evolve_tasks_mask & evolve_mask))) == 0u64,
        ((predicted_mask & (passed_evolve_tasks_mask & evolve_mask))
            | (predicted_mask & !(passed_evolve_tasks_mask & evolve_mask))) == predicted_mask,
        ((predicted_mask & (passed_evolve_tasks_mask & evolve_mask)) & held_out_mask) == 0u64,
        ((predicted_mask & !(passed_evolve_tasks_mask & evolve_mask)) & held_out_mask) == 0u64,
{
    assert((evolve_mask & held_out_mask) == 0u64
        && (predicted_mask & evolve_mask) == predicted_mask
        ==> ((predicted_mask & (passed_evolve_tasks_mask & evolve_mask))
            & (predicted_mask & !(passed_evolve_tasks_mask & evolve_mask))) == 0u64
            && ((predicted_mask & (passed_evolve_tasks_mask & evolve_mask))
                | (predicted_mask & !(passed_evolve_tasks_mask & evolve_mask))) == predicted_mask
            && ((predicted_mask & (passed_evolve_tasks_mask & evolve_mask)) & held_out_mask)
                == 0u64
            && ((predicted_mask & !(passed_evolve_tasks_mask & evolve_mask)) & held_out_mask)
                == 0u64) by (bit_vector);
}

/// Exact integer cross-multiplication overflow bound: for any `p <= t <= 10^9`,
/// `p * t_other <= 10^18`, strictly inside `u64::MAX`.
pub proof fn lemma_cross_product_no_overflow(p1: u64, t1: u64, p2: u64, t2: u64)
    requires
        valid_trials_spec(p1, t1),
        valid_trials_spec(p2, t2),
    ensures
        (p1 as int) * (t2 as int) <= 1_000_000_000_000_000_000int,
        (p2 as int) * (t1 as int) <= 1_000_000_000_000_000_000int,
        0 <= (p1 as int) * (t2 as int),
        0 <= (p2 as int) * (t1 as int),
{
    assert((p1 as int) <= 1_000_000_000int);
    assert((t1 as int) <= 1_000_000_000int);
    assert((p2 as int) <= 1_000_000_000int);
    assert((t2 as int) <= 1_000_000_000int);
    assert(0int <= (p1 as int) && (p1 as int) <= 1_000_000_000int
        && 0int <= (t2 as int) && (t2 as int) <= 1_000_000_000int
        ==> 0int <= (p1 as int) * (t2 as int)
            && (p1 as int) * (t2 as int) <= 1_000_000_000_000_000_000int) by (nonlinear_arith);
    assert(0int <= (p2 as int) && (p2 as int) <= 1_000_000_000int
        && 0int <= (t1 as int) && (t1 as int) <= 1_000_000_000int
        ==> 0int <= (p2 as int) * (t1 as int)
            && (p2 as int) * (t1 as int) <= 1_000_000_000_000_000_000int) by (nonlinear_arith);
}

/// Updating one entry's attempts by pushing one attempt increases
/// `total_attempts_spec` by exactly 1.
pub proof fn lemma_total_attempts_update_push(
    entries: Seq<SimEntrySpec>,
    idx: int,
    attempt: SimAttemptRecord,
)
    requires
        0 <= idx < entries.len(),
    ensures
        total_attempts_spec(
            entries.update(
                idx,
                SimEntrySpec {
                    problem_key: entries[idx].problem_key,
                    opened_round: entries[idx].opened_round,
                    attempts: entries[idx].attempts.push(attempt),
                },
            ),
        ) == total_attempts_spec(entries) + 1,
    decreases entries.len(),
{
    let updated = entries.update(
        idx,
        SimEntrySpec {
            problem_key: entries[idx].problem_key,
            opened_round: entries[idx].opened_round,
            attempts: entries[idx].attempts.push(attempt),
        },
    );
    if idx == entries.len() - 1 {
        assert(updated.drop_last() =~= entries.drop_last());
        assert(updated.last().attempts.len() == entries.last().attempts.len() + 1);
    } else {
        assert(updated.last() == entries.last());
        let sub_updated = entries.drop_last().update(
            idx,
            SimEntrySpec {
                problem_key: entries[idx].problem_key,
                opened_round: entries[idx].opened_round,
                attempts: entries[idx].attempts.push(attempt),
            },
        );
        assert(updated.drop_last() =~= sub_updated);
        lemma_total_attempts_update_push(entries.drop_last(), idx, attempt);
    }
}

/// Pushing a singleton entry at the end increases `total_attempts_spec` by 1.
pub proof fn lemma_total_attempts_push_new(
    entries: Seq<SimEntrySpec>,
    attempt: SimAttemptRecord,
)
    ensures
        total_attempts_spec(
            entries.push(SimEntrySpec {
                problem_key: attempt.problem_key,
                opened_round: attempt.round,
                attempts: Seq::empty().push(attempt),
            }),
        ) == total_attempts_spec(entries) + 1,
{
    let pushed = entries.push(SimEntrySpec {
        problem_key: attempt.problem_key,
        opened_round: attempt.round,
        attempts: Seq::empty().push(attempt),
    });
    assert(pushed.drop_last() =~= entries);
    assert(pushed.last().attempts.len() == 1);
}

/// Stripping attempts from any sequence of entries yields zero total attempts.
pub proof fn lemma_total_attempts_strip_zero(entries: Seq<SimEntrySpec>)
    ensures
        total_attempts_spec(strip_attempts_spec(entries)) == 0,
    decreases entries.len(),
{
    if entries.len() > 0 {
        let stripped = strip_attempts_spec(entries);
        assert(stripped.drop_last() =~= strip_attempts_spec(entries.drop_last()));
        assert(stripped.last().attempts.len() == 0);
        lemma_total_attempts_strip_zero(entries.drop_last());
    }
}

/// `SimCondition::ProblemOnly` invariants: recording an accepted round preserves
/// all existing root-cause headings with zero attempts, ensures `attempt.problem_key`
/// is present afterward, and keeps `total_attempts_spec == 0`.
pub proof fn lemma_record_problem_only_invariants(
    entries: Seq<SimEntrySpec>,
    attempt: SimAttemptRecord,
)
    ensures
        ({
            let next = record_problem_only_spec(entries, attempt);
            &&& total_attempts_spec(next) == 0
            &&& next.len() >= entries.len()
            &&& has_problem_key_before(next, next.len() as int, attempt.problem_key)
            &&& forall|k: int|
                0 <= k < entries.len() ==> (
                    (#[trigger] next[k]).problem_key == entries[k].problem_key
                    && next[k].opened_round == entries[k].opened_round
                    && next[k].attempts.len() == 0
                )
        }),
{
    lemma_total_attempts_strip_zero(entries);
    let stripped = strip_attempts_spec(entries);
    if has_problem_key_before(entries, entries.len() as int, attempt.problem_key) {
        let k = choose|k: int|
            0 <= k < entries.len() && (#[trigger] entries[k]).problem_key == attempt.problem_key;
        assert(0 <= k < stripped.len() && stripped[k].problem_key == attempt.problem_key);
    } else {
        let pushed = stripped.push(SimEntrySpec {
            problem_key: attempt.problem_key,
            opened_round: attempt.round,
            attempts: Seq::empty(),
        });
        assert(pushed.drop_last() =~= stripped);
        assert(pushed.last().attempts.len() == 0);
        let last_idx = entries.len() as int;
        assert(0 <= last_idx < pushed.len() && pushed[last_idx].problem_key == attempt.problem_key);
    }
}

/// Theorem 3 (Selected-Only Monotonic Append & History Preservation):
/// Appending an accepted attempt increases total recorded attempts by 1 and
/// preserves every existing entry's `problem_key`, `opened_round`, and prior
/// `attempts` sequence as an exact prefix.
pub proof fn lemma_append_attempt_preserves_history(
    entries: Seq<SimEntrySpec>,
    idx: int,
    attempt: SimAttemptRecord,
)
    requires
        0 <= idx <= entries.len(),
    ensures
        ({
            let next = append_attempt_to_first_match_spec(entries, idx, attempt);
            &&& total_attempts_spec(next) == total_attempts_spec(entries) + 1
            &&& next.len() >= entries.len()
            &&& forall|k: int|
                0 <= k < entries.len() ==> (
                    (#[trigger] next[k]).problem_key == entries[k].problem_key
                    && next[k].opened_round == entries[k].opened_round
                    && entries[k].attempts.len() <= next[k].attempts.len()
                    && next[k].attempts.subrange(0, entries[k].attempts.len() as int)
                        =~= entries[k].attempts
                )
        }),
    decreases entries.len() - idx,
{
    if idx == entries.len() {
        lemma_total_attempts_push_new(entries, attempt);
        let next = append_attempt_to_first_match_spec(entries, idx, attempt);
        assert forall|k: int| 0 <= k < entries.len() implies (
            (#[trigger] next[k]).problem_key == entries[k].problem_key
            && next[k].opened_round == entries[k].opened_round
            && entries[k].attempts.len() <= next[k].attempts.len()
            && next[k].attempts.subrange(0, entries[k].attempts.len() as int)
                =~= entries[k].attempts
        ) by {
            assert(next[k] == entries[k]);
            assert(entries[k].attempts.subrange(0, entries[k].attempts.len() as int)
                =~= entries[k].attempts);
        }
    } else if entries[idx].problem_key == attempt.problem_key {
        lemma_total_attempts_update_push(entries, idx, attempt);
        let next = append_attempt_to_first_match_spec(entries, idx, attempt);
        assert forall|k: int| 0 <= k < entries.len() implies (
            (#[trigger] next[k]).problem_key == entries[k].problem_key
            && next[k].opened_round == entries[k].opened_round
            && entries[k].attempts.len() <= next[k].attempts.len()
            && next[k].attempts.subrange(0, entries[k].attempts.len() as int)
                =~= entries[k].attempts
        ) by {
            if k == idx {
                assert(next[idx].attempts =~= entries[idx].attempts.push(attempt));
                assert(next[idx].attempts.subrange(0, entries[idx].attempts.len() as int)
                    =~= entries[idx].attempts);
            } else {
                assert(next[k] == entries[k]);
                assert(entries[k].attempts.subrange(0, entries[k].attempts.len() as int)
                    =~= entries[k].attempts);
            }
        }
    } else {
        lemma_append_attempt_preserves_history(entries, idx + 1, attempt);
    }
}

// ----------------------------------------------------------------------------
// Verified Executable Policy Gates & Operations
// ----------------------------------------------------------------------------

/// Validate disjointness and non-emptiness of `evolve` and `held_out` task masks.
pub fn validate_task_splits(evolve_mask: u64, held_out_mask: u64) -> (res: Result<(), SimRefusal>)
    ensures
        (res == Result::<(), SimRefusal>::Ok(())) <==> valid_splits_spec(evolve_mask, held_out_mask),
        (res == Result::<(), SimRefusal>::Err(SimRefusal::EmptyEvolveSplit))
            <==> (evolve_mask == 0u64),
        (res == Result::<(), SimRefusal>::Err(SimRefusal::SplitOverlap))
            <==> (evolve_mask != 0u64 && (evolve_mask & held_out_mask) != 0u64),
{
    if evolve_mask == 0u64 {
        Result::Err(SimRefusal::EmptyEvolveSplit)
    } else if (evolve_mask & held_out_mask) != 0u64 {
        Result::Err(SimRefusal::SplitOverlap)
    } else {
        Result::Ok(())
    }
}

/// Gate feedback flowing to the CRSI Proposer, Selector, or SIM update:
/// held-out requests are refused and held-out bits are provably annihilated
/// by `& evolve_mask` under disjoint splits.
pub fn gate_optimizer_feedback(
    split: TaskSplit,
    evolve_mask: u64,
    held_out_mask: u64,
    observed_evolve_mask: u64,
    observed_held_out_mask: u64,
) -> (res: Result<u64, SimRefusal>)
    ensures
        res == gate_optimizer_feedback_spec(
            split,
            evolve_mask,
            held_out_mask,
            observed_evolve_mask,
            observed_held_out_mask,
        ),
        match res {
            Result::Ok(admitted) => {
                &&& split == TaskSplit::Evolve
                &&& valid_splits_spec(evolve_mask, held_out_mask)
                &&& admitted == (observed_evolve_mask & evolve_mask)
                &&& (admitted & held_out_mask) == 0u64
                &&& (admitted & evolve_mask) == admitted
            },
            Result::Err(_) => {
                !valid_splits_spec(evolve_mask, held_out_mask) || split == TaskSplit::HeldOut
            },
        },
{
    match validate_task_splits(evolve_mask, held_out_mask) {
        Result::Err(e) => Result::Err(e),
        Result::Ok(()) => match split {
            TaskSplit::HeldOut => Result::Err(SimRefusal::HeldOutFeedbackLeak),
            TaskSplit::Evolve => {
                let combined_obs =
                    observed_evolve_mask | (observed_held_out_mask & held_out_mask);
                let admitted = combined_obs & evolve_mask;
                assert((evolve_mask & held_out_mask) == 0u64
                    ==> (((observed_evolve_mask | (observed_held_out_mask & held_out_mask))
                            & evolve_mask) == (observed_evolve_mask & evolve_mask))
                        && ((((observed_evolve_mask | (observed_held_out_mask & held_out_mask))
                            & evolve_mask) & held_out_mask) == 0u64)
                        && ((((observed_evolve_mask | (observed_held_out_mask & held_out_mask))
                            & evolve_mask) & evolve_mask)
                            == ((observed_evolve_mask | (observed_held_out_mask & held_out_mask))
                                & evolve_mask))) by (bit_vector);
                Result::Ok(admitted)
            },
        },
    }
}

/// Reconcile pre-evaluation task predictions against post-evaluation evolve
/// outcomes, enforcing the exact disjoint partition `fixed | missed == predicted`.
pub fn reconcile_predictions(
    evolve_mask: u64,
    held_out_mask: u64,
    predicted_mask: u64,
    passed_evolve_tasks_mask: u64,
    passed_trials: u64,
    total_trials: u64,
) -> (res: Result<PredictionOutcome, SimRefusal>)
    ensures
        res == reconcile_predictions_spec(
            evolve_mask,
            held_out_mask,
            predicted_mask,
            passed_evolve_tasks_mask,
            passed_trials,
            total_trials,
        ),
        match res {
            Result::Ok(out) => {
                &&& valid_splits_spec(evolve_mask, held_out_mask)
                &&& predicted_within_evolve_spec(predicted_mask, evolve_mask)
                &&& valid_trials_spec(passed_trials, total_trials)
                &&& out == reconcile_outcome_spec(
                    evolve_mask,
                    predicted_mask,
                    passed_evolve_tasks_mask,
                    passed_trials,
                    total_trials,
                )
                &&& (out.fixed_mask & out.missed_mask) == 0u64
                &&& (out.fixed_mask | out.missed_mask) == predicted_mask
                &&& (out.fixed_mask & held_out_mask) == 0u64
                &&& (out.missed_mask & held_out_mask) == 0u64
                &&& out.passed_trials <= out.total_trials
                &&& out.total_trials > 0u64
            },
            Result::Err(reason) => {
                reconcile_refusal_spec(
                    evolve_mask,
                    held_out_mask,
                    predicted_mask,
                    passed_trials,
                    total_trials,
                ) == Option::Some(reason)
            },
        },
{
    match validate_task_splits(evolve_mask, held_out_mask) {
        Result::Err(e) => Result::Err(e),
        Result::Ok(()) => {
            if (predicted_mask & evolve_mask) != predicted_mask {
                Result::Err(SimRefusal::PredictedOutsideEvolve)
            } else if total_trials == 0u64
                || total_trials > MAX_TRIALS_BOUND
                || passed_trials > total_trials
            {
                Result::Err(SimRefusal::InvalidTrialCounts)
            } else {
                proof {
                    lemma_prediction_partition(
                        evolve_mask,
                        held_out_mask,
                        predicted_mask,
                        passed_evolve_tasks_mask,
                    );
                }
                let effective_passed = passed_evolve_tasks_mask & evolve_mask;
                Result::Ok(PredictionOutcome {
                    predicted_mask,
                    fixed_mask: predicted_mask & effective_passed,
                    missed_mask: predicted_mask & (!effective_passed),
                    passed_trials,
                    total_trials,
                })
            }
        },
    }
}

/// Compare two `(passed, total)` trial outcomes using exact integer cross-products.
pub fn compare_trial_scores(
    p1: u64,
    t1: u64,
    p2: u64,
    t2: u64,
) -> (res: Result<ScoreOrder, SimRefusal>)
    ensures
        match res {
            Result::Ok(ord) => {
                &&& valid_trials_spec(p1, t1)
                &&& valid_trials_spec(p2, t2)
                &&& ord == compare_scores_spec(p1, t1, p2, t2)
            },
            Result::Err(reason) => {
                reason == SimRefusal::InvalidTrialCounts
                    && (!valid_trials_spec(p1, t1) || !valid_trials_spec(p2, t2))
            },
        },
{
    if t1 == 0u64 || t1 > MAX_TRIALS_BOUND || p1 > t1
        || t2 == 0u64 || t2 > MAX_TRIALS_BOUND || p2 > t2
    {
        Result::Err(SimRefusal::InvalidTrialCounts)
    } else {
        proof {
            lemma_cross_product_no_overflow(p1, t1, p2, t2);
        }
        let lhs: u64 = p1 * t2;
        let rhs: u64 = p2 * t1;
        if lhs < rhs {
            Result::Ok(ScoreOrder::Less)
        } else if lhs > rhs {
            Result::Ok(ScoreOrder::Greater)
        } else {
            Result::Ok(ScoreOrder::Equal)
        }
    }
}

/// Verified deep clone of a `SimEntryRecord` without relying on unverified
/// standard-library `Clone` derives over `Vec`.
pub fn clone_entry_record(entry: &SimEntryRecord) -> (out: SimEntryRecord)
    ensures
        out@ == entry@,
{
    let n = entry.attempts.len();
    let mut attempts: Vec<SimAttemptRecord> = Vec::with_capacity(n);
    let mut i: usize = 0;
    while i < n
        invariant
            0 <= i <= n,
            n == entry.attempts.len(),
            attempts@.len() == i as int,
            forall|k: int| 0 <= k < i as int ==> (#[trigger] attempts@[k]) == entry.attempts@[k],
        decreases n - i,
    {
        attempts.push(entry.attempts[i]);
        i += 1;
    }
    assert(attempts@ =~= entry.attempts@);
    SimEntryRecord {
        problem_key: entry.problem_key,
        opened_round: entry.opened_round,
        attempts,
    }
}

/// Verified deep clone of a slice of `SimEntryRecord`s.
pub fn clone_entry_records(entries: &[SimEntryRecord]) -> (out: Vec<SimEntryRecord>)
    ensures
        entries_view(out@) =~= entries_view(entries@),
        out@.len() == entries@.len(),
{
    let n = entries.len();
    let mut out: Vec<SimEntryRecord> = Vec::with_capacity(n);
    let mut i: usize = 0;
    while i < n
        invariant
            0 <= i <= n,
            n == entries.len(),
            out@.len() == i as int,
            forall|k: int| 0 <= k < i as int ==> (#[trigger] out@[k])@ == entries@[k]@,
        decreases n - i,
    {
        let cloned = clone_entry_record(&entries[i]);
        out.push(cloned);
        i += 1;
    }
    assert(entries_view(out@) =~= entries_view(entries@));
    out
}

/// Deterministically merge two SIM entries that share an identical normalized
/// `problem_key`, preserving `min(opened_round)` and concatenating all attempts
/// in order with zero history loss (§3.2, Appendix D.1).
pub fn merge_identical_problem_entries(
    a: &SimEntryRecord,
    b: &SimEntryRecord,
) -> (res: Result<SimEntryRecord, SimRefusal>)
    requires
        a.attempts@.len() + b.attempts@.len() <= usize::MAX as int,
    ensures
        match res {
            Result::Ok(merged) => {
                &&& a.problem_key == b.problem_key
                &&& merged@ == merge_entries_spec(a@, b@)
                &&& merged.attempts@.len() == a.attempts@.len() + b.attempts@.len()
            },
            Result::Err(reason) => {
                reason == SimRefusal::MismatchedRootCauseMerge && a.problem_key != b.problem_key
            },
        },
{
    if a.problem_key != b.problem_key {
        Result::Err(SimRefusal::MismatchedRootCauseMerge)
    } else {
        let na = a.attempts.len();
        let nb = b.attempts.len();
        let mut attempts: Vec<SimAttemptRecord> = Vec::with_capacity(na + nb);
        let mut i: usize = 0;
        while i < na
            invariant
                0 <= i <= na,
                na == a.attempts.len(),
                attempts@.len() == i as int,
                forall|k: int| 0 <= k < i as int ==> (#[trigger] attempts@[k]) == a.attempts@[k],
            decreases na - i,
        {
            attempts.push(a.attempts[i]);
            i += 1;
        }
        let mut j: usize = 0;
        while j < nb
            invariant
                0 <= j <= nb,
                na == a.attempts.len(),
                nb == b.attempts.len(),
                attempts@.len() == (na + j) as int,
                forall|k: int| 0 <= k < na as int ==> (#[trigger] attempts@[k]) == a.attempts@[k],
                forall|k: int|
                    0 <= k < j as int ==> attempts@[(na as int) + k] == (#[trigger] b.attempts@[k]),
            decreases nb - j,
        {
            attempts.push(b.attempts[j]);
            j += 1;
        }
        assert(attempts@ =~= a.attempts@ + b.attempts@);
        let opened_round = if a.opened_round <= b.opened_round {
            a.opened_round
        } else {
            b.opened_round
        };
        Result::Ok(SimEntryRecord {
            problem_key: a.problem_key,
            opened_round,
            attempts,
        })
    }
}

/// Helper lemma: when no entry in `ev[0..upto]` matches `attempt.problem_key`,
/// `append_attempt_to_first_match_spec(ev, 0, attempt)` unfolds cleanly to
/// `append_attempt_to_first_match_spec(ev, upto, attempt)`.
pub proof fn lemma_skip_non_matching_prefix(
    ev: Seq<SimEntrySpec>,
    upto: int,
    attempt: SimAttemptRecord,
)
    requires
        0 <= upto <= ev.len(),
        !has_problem_key_before(ev, upto, attempt.problem_key),
    ensures
        append_attempt_to_first_match_spec(ev, 0, attempt)
            == append_attempt_to_first_match_spec(ev, upto, attempt),
    decreases upto,
{
    if upto > 0 {
        assert(!has_problem_key_before(ev, upto - 1, attempt.problem_key)) by {
            if has_problem_key_before(ev, upto - 1, attempt.problem_key) {
                let k = choose|k: int| 0 <= k < upto - 1 && (#[trigger] ev[k]).problem_key == attempt.problem_key;
                assert(0 <= k < upto && ev[k].problem_key == attempt.problem_key);
            }
        }
        lemma_skip_non_matching_prefix(ev, upto - 1, attempt);
        assert(ev[upto - 1].problem_key != attempt.problem_key);
    }
}

/// Verified single-element push helper (avoids unverified `vec!` macro expansion).
fn with_pushed_attempt(
    mut v: Vec<SimAttemptRecord>,
    attempt: SimAttemptRecord,
) -> (out: Vec<SimAttemptRecord>)
    ensures
        out@ == v@.push(attempt),
{
    v.push(attempt);
    v
}

/// Append one accepted attempt to `entries` in-place specification style,
/// matching `append_attempt_spec` (existing entry updated or new entry opened).
pub fn append_accepted_attempt(
    entries: &[SimEntryRecord],
    attempt: SimAttemptRecord,
) -> (out: Vec<SimEntryRecord>)
    requires
        entries@.len() < usize::MAX as int,
        forall|k: int| 0 <= k < entries@.len() ==> (#[trigger] entries@[k]).attempts@.len() < usize::MAX as int,
    ensures
        entries_view(out@) =~= append_attempt_spec(entries_view(entries@), attempt),
        total_attempts_spec(entries_view(out@))
            == total_attempts_spec(entries_view(entries@)) + 1,
{
    proof {
        lemma_append_attempt_preserves_history(entries_view(entries@), 0, attempt);
    }
    let n = entries.len();
    let mut match_idx: Option<usize> = Option::None;
    let mut scan: usize = 0;
    while scan < n
        invariant
            0 <= scan <= n,
            n == entries.len(),
            match match_idx {
                Option::None => !has_problem_key_before(
                    entries_view(entries@),
                    scan as int,
                    attempt.problem_key,
                ),
                Option::Some(m) => {
                    &&& m < scan
                    &&& entries@[m as int].problem_key == attempt.problem_key
                    &&& !has_problem_key_before(
                        entries_view(entries@),
                        m as int,
                        attempt.problem_key,
                    )
                },
            },
        decreases n - scan,
    {
        if matches!(match_idx, Option::None) && entries[scan].problem_key == attempt.problem_key {
            match_idx = Option::Some(scan);
        }
        scan += 1;
    }

    let mut out = clone_entry_records(entries);
    match match_idx {
        Option::Some(m) => {
            proof {
                let ghost ev = entries_view(entries@);
                lemma_skip_non_matching_prefix(ev, m as int, attempt);
                assert(ev[m as int].problem_key == attempt.problem_key);
                assert(append_attempt_spec(ev, attempt)
                    == ev.update(
                        m as int,
                        SimEntrySpec {
                            problem_key: ev[m as int].problem_key,
                            opened_round: ev[m as int].opened_round,
                            attempts: ev[m as int].attempts.push(attempt),
                        },
                    ));
            }
            let mut updated_entry = clone_entry_record(&entries[m]);
            updated_entry.attempts.push(attempt);
            out.set(m, updated_entry);
            assert(entries_view(out@) =~= append_attempt_spec(entries_view(entries@), attempt));
            out
        },
        Option::None => {
            proof {
                let ghost ev = entries_view(entries@);
                lemma_skip_non_matching_prefix(ev, n as int, attempt);
            }
            let first_attempts = with_pushed_attempt(Vec::with_capacity(1), attempt);
            assert(first_attempts@ =~= Seq::empty().push(attempt));
            out.push(SimEntryRecord {
                problem_key: attempt.problem_key,
                opened_round: attempt.round,
                attempts: first_attempts,
            });
            assert(entries_view(out@) =~= append_attempt_spec(entries_view(entries@), attempt));
            out
        },
    }
}

/// Strip attempt histories from all entries while preserving `problem_key`
/// and `opened_round` (`SimCondition::ProblemOnly`).
pub fn strip_entry_records(entries: &[SimEntryRecord]) -> (out: Vec<SimEntryRecord>)
    ensures
        entries_view(out@) =~= strip_attempts_spec(entries_view(entries@)),
        total_attempts_spec(entries_view(out@)) == 0,
        out@.len() == entries@.len(),
{
    let n = entries.len();
    let mut out: Vec<SimEntryRecord> = Vec::with_capacity(n);
    let mut i: usize = 0;
    while i < n
        invariant
            0 <= i <= n,
            n == entries.len(),
            out@.len() == i as int,
            forall|k: int|
                0 <= k < i as int ==> (#[trigger] out@[k])@ == (SimEntrySpec {
                    problem_key: entries@[k].problem_key,
                    opened_round: entries@[k].opened_round,
                    attempts: Seq::empty(),
                }),
        decreases n - i,
    {
        out.push(SimEntryRecord {
            problem_key: entries[i].problem_key,
            opened_round: entries[i].opened_round,
            attempts: Vec::new(),
        });
        i += 1;
    }
    proof {
        assert(entries_view(out@) =~= strip_attempts_spec(entries_view(entries@)));
        lemma_total_attempts_strip_zero(entries_view(entries@));
    }
    out
}

/// Update SIM entries under `SimCondition::ProblemOnly`: strips attempt
/// histories and opens a new root-cause heading if `attempt.problem_key` is
/// not yet tracked.
pub fn record_problem_only_entry(
    entries: &[SimEntryRecord],
    attempt: SimAttemptRecord,
) -> (out: Vec<SimEntryRecord>)
    requires
        entries@.len() < usize::MAX as int,
    ensures
        entries_view(out@) =~= record_problem_only_spec(entries_view(entries@), attempt),
        total_attempts_spec(entries_view(out@)) == 0,
        has_problem_key_before(entries_view(out@), out@.len() as int, attempt.problem_key),
{
    let n = entries.len();
    let mut found = false;
    let mut scan: usize = 0;
    while scan < n
        invariant
            0 <= scan <= n,
            n == entries.len(),
            found <==> has_problem_key_before(
                entries_view(entries@),
                scan as int,
                attempt.problem_key,
            ),
        decreases n - scan,
    {
        if entries[scan].problem_key == attempt.problem_key {
            found = true;
            proof {
                assert(0 <= scan as int && (scan as int) < (scan + 1) as int);
                assert(entries_view(entries@)[scan as int].problem_key == attempt.problem_key);
            }
        } else {
            proof {
                if has_problem_key_before(
                    entries_view(entries@),
                    (scan + 1) as int,
                    attempt.problem_key,
                ) && !found
                {
                    let k = choose|k: int|
                        0 <= k < (scan + 1) as int
                            && (#[trigger] entries_view(entries@)[k]).problem_key
                                == attempt.problem_key;
                    assert(k < scan as int);
                    assert(has_problem_key_before(
                        entries_view(entries@),
                        scan as int,
                        attempt.problem_key,
                    ));
                }
            }
        }
        scan += 1;
    }

    let mut out = strip_entry_records(entries);
    if !found {
        out.push(SimEntryRecord {
            problem_key: attempt.problem_key,
            opened_round: attempt.round,
            attempts: Vec::new(),
        });
    }
    proof {
        assert(entries_view(out@) =~= record_problem_only_spec(entries_view(entries@), attempt));
        lemma_record_problem_only_invariants(entries_view(entries@), attempt);
    }
    out
}

/// Verified saturating sum of all recorded attempts across `entries`, proving
/// exact equality with `total_attempts_spec(entries_view(entries@))` whenever
/// the sum fits in `usize`.
pub fn count_total_attempts(entries: &[SimEntryRecord]) -> (sum: usize)
    ensures
        sum == saturating_total_attempts_spec(entries_view(entries@)),
        total_attempts_spec(entries_view(entries@)) <= usize::MAX as nat
            ==> (sum as nat) == total_attempts_spec(entries_view(entries@)),
{
    let n = entries.len();
    let mut acc: usize = 0;
    let mut i: usize = 0;
    while i < n
        invariant
            0 <= i <= n,
            n == entries.len(),
            acc == saturating_total_attempts_spec(entries_view(entries@).subrange(0, i as int)),
        decreases n - i,
    {
        let len_i = entries[i].attempts.len();
        proof {
            let ghost ev = entries_view(entries@);
            let ghost pref = ev.subrange(0, i as int);
            let ghost pref_next = ev.subrange(0, (i + 1) as int);
            assert(pref_next.drop_last() =~= pref);
            assert(pref_next.last() == ev[i as int]);
            assert(total_attempts_spec(pref_next)
                == total_attempts_spec(pref) + (len_i as nat));
        }
        if usize::MAX - acc < len_i {
            acc = usize::MAX;
        } else {
            acc += len_i;
        }
        i += 1;
    }
    proof {
        assert(entries_view(entries@).subrange(0, n as int) =~= entries_view(entries@));
    }
    acc
}

/// Execute one verified CRSI round transition (Equation 3 of §3.2), enforcing:
/// - exact bidirectional `<==>` refusal specification (`crsi_round_refusal_spec`),
/// - round fuel bounds (`0 < remaining_rounds <= max_rounds <= HARD_MAX_CRSI_ROUNDS`),
/// - candidate budget bounds (`0 < max_candidates <= HARD_MAX_CRSI_CANDIDATES`,
///   `candidate_count <= max_candidates`, and `candidate_idx < candidate_count` when accepted),
/// - stutter invariance when `NoneAccepted` (`H_r == H_{r-1}`),
/// - exact per-condition SIM transition semantics (§3.3, Appendix C.3):
///   - `ColdStart` / `HarnessTransfer`: SIM always empty (`len == 0`),
///   - `ProblemOnly`: root-cause headings retained/opened with zero attempts (`total_attempts == 0`),
///   - `FullSim`: selected-only monotonic append (`total_attempts + 1`).
pub fn apply_crsi_round(
    condition: SimCondition,
    current_harness_id: u64,
    entries: &[SimEntryRecord],
    budget: CrsiRoundBudget,
    selection: SimRoundSelection,
) -> (res: Result<CrsiRoundTransition, SimRefusal>)
    requires
        entries@.len() < usize::MAX as int,
        forall|k: int| 0 <= k < entries@.len() ==> (#[trigger] entries@[k]).attempts@.len() < usize::MAX as int,
    ensures
        res.is_ok() <==> crsi_round_refusal_spec(
            budget.remaining_rounds,
            budget.max_rounds,
            budget.candidate_count,
            budget.max_candidates_per_round,
            selection,
        ).is_none(),
        match res {
            Result::Ok(tr) => {
                &&& valid_round_budget_spec(budget.remaining_rounds, budget.max_rounds)
                &&& valid_candidate_budget_spec(
                    budget.candidate_count,
                    budget.max_candidates_per_round,
                )
                &&& tr.next_remaining_rounds == (budget.remaining_rounds - 1) as u64
                &&& match selection {
                    SimRoundSelection::NoneAccepted => {
                        &&& !tr.accepted
                        &&& tr.next_harness_id == current_harness_id
                        &&& match condition {
                            SimCondition::ColdStart | SimCondition::HarnessTransfer => {
                                tr.entries@.len() == 0
                                    && total_attempts_spec(entries_view(tr.entries@)) == 0
                            },
                            SimCondition::ProblemOnly => {
                                entries_view(tr.entries@)
                                    =~= strip_attempts_spec(entries_view(entries@))
                                    && total_attempts_spec(entries_view(tr.entries@)) == 0
                            },
                            SimCondition::FullSim => {
                                entries_view(tr.entries@) =~= entries_view(entries@)
                            },
                        }
                    },
                    SimRoundSelection::Accepted {
                        candidate_idx,
                        candidate_harness_id,
                        attempt,
                    } => {
                        &&& tr.accepted
                        &&& candidate_idx < budget.candidate_count
                        &&& valid_trials_spec(
                            attempt.outcome.passed_trials,
                            attempt.outcome.total_trials,
                        )
                        &&& tr.next_harness_id == candidate_harness_id
                        &&& match condition {
                            SimCondition::ColdStart | SimCondition::HarnessTransfer => {
                                tr.entries@.len() == 0
                                    && total_attempts_spec(entries_view(tr.entries@)) == 0
                            },
                            SimCondition::ProblemOnly => {
                                entries_view(tr.entries@)
                                    =~= record_problem_only_spec(entries_view(entries@), attempt)
                                    && total_attempts_spec(entries_view(tr.entries@)) == 0
                                    && has_problem_key_before(
                                        entries_view(tr.entries@),
                                        tr.entries@.len() as int,
                                        attempt.problem_key,
                                    )
                            },
                            SimCondition::FullSim => {
                                entries_view(tr.entries@)
                                    =~= append_attempt_spec(entries_view(entries@), attempt)
                                    && total_attempts_spec(entries_view(tr.entries@))
                                        == total_attempts_spec(entries_view(entries@)) + 1
                            },
                        }
                    },
                }
            },
            Result::Err(reason) => {
                crsi_round_refusal_spec(
                    budget.remaining_rounds,
                    budget.max_rounds,
                    budget.candidate_count,
                    budget.max_candidates_per_round,
                    selection,
                ) == Option::Some(reason)
            },
        },
{
    if budget.max_rounds == 0u64
        || budget.max_rounds > HARD_MAX_CRSI_ROUNDS
        || budget.remaining_rounds == 0u64
        || budget.remaining_rounds > budget.max_rounds
    {
        return Result::Err(SimRefusal::RoundBudgetExhausted);
    }
    if budget.max_candidates_per_round == 0u64
        || budget.max_candidates_per_round > HARD_MAX_CRSI_CANDIDATES
        || budget.candidate_count > budget.max_candidates_per_round
    {
        return Result::Err(SimRefusal::CandidateOutOfBounds);
    }

    let next_remaining_rounds: u64 = budget.remaining_rounds - 1u64;

    match selection {
        SimRoundSelection::NoneAccepted => {
            let next_entries = match condition {
                SimCondition::ColdStart | SimCondition::HarnessTransfer => Vec::new(),
                SimCondition::ProblemOnly => strip_entry_records(entries),
                SimCondition::FullSim => clone_entry_records(entries),
            };
            Result::Ok(CrsiRoundTransition {
                next_harness_id: current_harness_id,
                next_remaining_rounds,
                accepted: false,
                entries: next_entries,
            })
        },
        SimRoundSelection::Accepted {
            candidate_idx,
            candidate_harness_id,
            attempt,
        } => {
            if candidate_idx >= budget.candidate_count {
                return Result::Err(SimRefusal::CandidateOutOfBounds);
            }
            if attempt.outcome.total_trials == 0u64
                || attempt.outcome.total_trials > MAX_TRIALS_BOUND
                || attempt.outcome.passed_trials > attempt.outcome.total_trials
            {
                return Result::Err(SimRefusal::InvalidTrialCounts);
            }
            let next_entries = match condition {
                SimCondition::ColdStart | SimCondition::HarnessTransfer => Vec::new(),
                SimCondition::ProblemOnly => record_problem_only_entry(entries, attempt),
                SimCondition::FullSim => append_accepted_attempt(entries, attempt),
            };
            Result::Ok(CrsiRoundTransition {
                next_harness_id: candidate_harness_id,
                next_remaining_rounds,
                accepted: true,
                entries: next_entries,
            })
        },
    }
}

/// Compute the exact information projection exposed to Proposer & Selector
/// under each of the four transfer conditions (§3.3, Appendix C.3), computing
/// the saturating attempt count internally via verified `count_total_attempts`.
pub fn project_condition(
    condition: SimCondition,
    entries: &[SimEntryRecord],
) -> (summary: SimProjectionSummary)
    ensures
        match condition {
            SimCondition::ColdStart => {
                summary.visible_problems == 0
                    && summary.visible_attempts == 0
                    && !summary.exposes_outcomes_and_provenance
            },
            SimCondition::HarnessTransfer => {
                summary.visible_problems == 0
                    && summary.visible_attempts == 0
                    && !summary.exposes_outcomes_and_provenance
            },
            SimCondition::ProblemOnly => {
                summary.visible_problems == entries@.len()
                    && summary.visible_attempts == 0
                    && !summary.exposes_outcomes_and_provenance
            },
            SimCondition::FullSim => {
                summary.visible_problems == entries@.len()
                    && summary.visible_attempts
                        == saturating_total_attempts_spec(entries_view(entries@))
                    && (total_attempts_spec(entries_view(entries@)) <= usize::MAX as nat
                        ==> (summary.visible_attempts as nat)
                            == total_attempts_spec(entries_view(entries@)))
                    && summary.exposes_outcomes_and_provenance
            },
        },
{
    match condition {
        SimCondition::ColdStart => SimProjectionSummary {
            visible_problems: 0,
            visible_attempts: 0,
            exposes_outcomes_and_provenance: false,
        },
        SimCondition::HarnessTransfer => SimProjectionSummary {
            visible_problems: 0,
            visible_attempts: 0,
            exposes_outcomes_and_provenance: false,
        },
        SimCondition::ProblemOnly => SimProjectionSummary {
            visible_problems: entries.len(),
            visible_attempts: 0,
            exposes_outcomes_and_provenance: false,
        },
        SimCondition::FullSim => SimProjectionSummary {
            visible_problems: entries.len(),
            visible_attempts: count_total_attempts(entries),
            exposes_outcomes_and_provenance: true,
        },
    }
}

// ----------------------------------------------------------------------------
// Non-Vacuity Witnesses
// ----------------------------------------------------------------------------

pub open spec fn witness_unresolved_attempt() -> SimAttemptRecord {
    // Models Case P8 (§F.2.2): 2 tasks predicted (`0b0011`), 0 fixed, 2 missed,
    // yet accepted by selector and retained in SIM!
    SimAttemptRecord {
        round: 2u64,
        sample: 1u64,
        problem_key: 8u64,
        modification_hash: 0xABCDu64,
        outcome: PredictionOutcome {
            predicted_mask: 0b0011u64,
            fixed_mask: 0u64,
            missed_mask: 0b0011u64,
            passed_trials: 30u64,
            total_trials: 165u64,
        },
        domain_key: 1u64,
        policy_key: 2u64,
    }
}

/// Concrete non-vacuity witness discharging allow and refuse paths across
/// split hygiene, held-out non-interference (with distinct held-out bits),
/// prediction partitioning, exact cross-product score comparison, bidirectional
/// `apply_crsi_round` refusals, `ProblemOnly` heading tracking, and
/// unresolved-prediction SIM retention.
pub proof fn witness_sim_invariants()
    ensures
        valid_splits_spec(0b0011u64, 0b1100u64),
        split_refusal_spec(0u64, 0b1100u64) == Option::Some(SimRefusal::EmptyEvolveSplit),
        split_refusal_spec(0b0110u64, 0b0100u64) == Option::Some(SimRefusal::SplitOverlap),
        gate_optimizer_feedback_spec(TaskSplit::HeldOut, 0b0011u64, 0b1100u64, 0b0001u64, 0b1100u64)
            == Result::<u64, SimRefusal>::Err(SimRefusal::HeldOutFeedbackLeak),
        gate_optimizer_feedback_spec(TaskSplit::Evolve, 0b0011u64, 0b1100u64, 0b0001u64, 0b0000u64)
            == gate_optimizer_feedback_spec(
                TaskSplit::Evolve,
                0b0011u64,
                0b1100u64,
                0b1101u64,
                0b1100u64,
            ),
        reconcile_predictions_spec(0b0011u64, 0b1100u64, 0b0011u64, 0b0001u64, 1u64, 2u64)
            == reconcile_predictions_spec(0b0011u64, 0b1100u64, 0b0011u64, 0b1101u64, 1u64, 2u64),
        compare_scores_spec(22u64, 100u64, 20u64, 100u64) == ScoreOrder::Greater,
        compare_scores_spec(1u64, 3u64, 2u64, 6u64) == ScoreOrder::Equal,
        crsi_round_refusal_spec(0u64, 5u64, 1u64, 3u64, SimRoundSelection::NoneAccepted)
            == Option::Some(SimRefusal::RoundBudgetExhausted),
        crsi_round_refusal_spec(5u64, 5u64, 0u64, 3u64, SimRoundSelection::NoneAccepted).is_none(),
        crsi_round_refusal_spec(
            5u64,
            5u64,
            0u64,
            3u64,
            SimRoundSelection::Accepted {
                candidate_idx: 0u64,
                candidate_harness_id: 1u64,
                attempt: witness_unresolved_attempt(),
            },
        ) == Option::Some(SimRefusal::CandidateOutOfBounds),
        crsi_round_refusal_spec(
            5u64,
            5u64,
            1u64,
            3u64,
            SimRoundSelection::Accepted {
                candidate_idx: 0u64,
                candidate_harness_id: 1u64,
                attempt: witness_unresolved_attempt(),
            },
        ).is_none(),
        total_attempts_spec(append_attempt_spec(Seq::empty(), witness_unresolved_attempt())) == 1,
        total_attempts_spec(record_problem_only_spec(Seq::empty(), witness_unresolved_attempt()))
            == 0,
        record_problem_only_spec(Seq::empty(), witness_unresolved_attempt()).len() == 1,
{
    assert((0b0011u64 & 0b1100u64) == 0u64) by (bit_vector);
    assert((0b0110u64 & 0b0100u64) != 0u64) by (bit_vector);
    assert((0b0001u64 & 0b0011u64) == (0b1101u64 & 0b0011u64)) by (bit_vector);
    assert((0b0001u64 ^ (0b1100u64 & 0b1100u64)) == 0b1101u64) by (bit_vector);
    lemma_held_out_non_interference(
        TaskSplit::Evolve,
        0b0011u64,
        0b1100u64,
        0b0001u64,
        0b1101u64,
        0b0000u64,
        0b1100u64,
        0b0011u64,
        1u64,
        2u64,
    );
    lemma_held_out_xor_non_interference(
        TaskSplit::Evolve,
        0b0011u64,
        0b1100u64,
        0b0001u64,
        0b1100u64,
        0b0000u64,
        0b1100u64,
        0b0011u64,
        1u64,
        2u64,
    );
    lemma_append_attempt_preserves_history(Seq::empty(), 0, witness_unresolved_attempt());
    lemma_record_problem_only_invariants(Seq::empty(), witness_unresolved_attempt());
}

} // verus!
