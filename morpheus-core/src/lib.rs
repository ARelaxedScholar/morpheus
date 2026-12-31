//! Morpheus core: formally verified grant, sight, mark and barricade gates.
//!
//! The frozen contract surface lives in [`spec`]; the modules below provide the
//! concrete, Verus-verified implementations that satisfy it.

pub mod barricade;
pub mod grant;
pub mod mark;
pub mod memory;
pub mod sight;
pub mod sim;
pub mod spec;

pub use barricade::DefaultBarricadePolicy;
pub use grant::DefaultGrantPolicy;
pub use mark::DefaultMarkPolicy;
pub use memory::{
    admit_claim, apply_forget, apply_supersede_or_contest, authority_at_least, authority_rank,
    can_mutate_store, check_authority_relabel, claim_is_live, evaluate_store_compat, is_valid_at,
    min_authority, supersession_outcome_record, synthesized_authority, valid_claim_record,
    ClaimAdmissionRequest, ClaimKernelRecord, ClaimMutationOp, ClaimStatus, MemoryAuthority,
    MemoryRefusal, StoreAccessMode, StoreVersionHeader, SupersessionOutcome,
};
pub use sight::DefaultSightPolicy;
pub use sim::{
    append_accepted_attempt, apply_crsi_round, clone_entry_record, clone_entry_records,
    compare_trial_scores, gate_optimizer_feedback, merge_identical_problem_entries,
    project_condition, reconcile_predictions, validate_task_splits, CrsiRoundTransition,
    PredictionOutcome, ScoreOrder, SimAttemptRecord, SimCondition, SimEntryRecord,
    SimProjectionSummary, SimRefusal, SimRoundSelection, TaskSplit, HARD_MAX_CRSI_CANDIDATES,
    HARD_MAX_CRSI_ROUNDS, MAX_TRIALS_BOUND,
};

pub use spec::{
    AdapterCapabilities, AdapterTier, BarricadeDecision, BarricadePolicy, BudgetMeterMode, EdgMode,
    FreehandMode, Grant, GrantPolicy, MarkPolicy, MarkState, ModelTier, PolicyAxes, ReceiptsMode,
    RefusalReason, ShapedMetrics, SightDecision, SightPolicy, SightRequest, VerifierOutcome,
};
