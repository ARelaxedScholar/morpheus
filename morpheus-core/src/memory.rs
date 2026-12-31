use crate::spec::MarkState;
use vstd::prelude::*;

verus! {

// ============================================================================
// Morpheus Epistemic Provenance, Bi-Temporal Lifecycle & Store Compatibility
// Verified Pure Kernel (Phase 1).
//
// Refinement boundary:
//   - Inside this Verus module:
//     1. Total epistemic authority lattice (`Derived=0 < Observed=1 <
//        Verified=2 < Operator=3`), rank ordering, and greatest-lower-bound
//        `min_authority`.
//     2. Claim lifecycle state machine (`Active`, `Contested`, `Superseded`,
//        `Forgotten`) and record well-formedness invariants
//        (`valid_claim_record_spec`, `claim_is_live_spec`).
//     3. Admission control (`admit_claim`) binding `Operator` to direct
//        operator provenance, `Verified` to a promotable deterministic mark
//        (`mark_promotable`) plus evidence reference, and `Observed`/`Derived`
//        to an evidence reference.
//     4. Synthesis authority ceiling (`synthesized_authority`) guaranteeing
//        LLM synthesis always yields `Derived` and deterministic synthesis
//        yields `min(Observed, min(a, b))`, never exceeding inputs and never
//        minting `Verified` or `Operator`; plus `check_authority_relabel`
//        refusing unverified authority escalation.
//     5. Bi-temporal supersession/contestation (`apply_supersede_or_contest`)
//        and forgetting (`apply_forget`) with deterministic refusal priority,
//        historical validity preservation (`[valid_from_ms, at_ms)`), and
//        inductive sequence-level safety proving no finite trace of strictly
//        lower-authority operations can close, expire, or mutate the authority
//        of a live claim.
//     6. Store schema version compatibility (`evaluate_store_compat`) proving
//        `can_mutate_store(mode) <==> header.min_reader_version <= reader_version`.
//   - Outside this Verus module (`morpheus-runtime` / `morpheus-cli`):
//     Wall-clock millisecond sourcing, claim ID generation, SQLite/JSON
//     persistence, schema migration DDL execution, content hashing, embedding
//     retrieval, and LLM synthesis calls.
// ============================================================================

/// Epistemic authority lattice for memory claims.
///
/// Ordered strictly by rank: `Derived (0) < Observed (1) < Verified (2) < Operator (3)`.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum MemoryAuthority {
    /// Inferred or LLM-synthesized claim.
    Derived,
    /// Directly observed from a tool, file, or runtime event.
    Observed,
    /// Backed by a promotable deterministic verifier mark (`MarkState::Marked`).
    Verified,
    /// Directly stated or confirmed by the operator.
    Operator,
}

/// Lifecycle status of a claim in the bi-temporal memory kernel.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum ClaimStatus {
    /// Live and uncontested.
    Active,
    /// Live, but challenged by a strictly lower-authority claim.
    Contested,
    /// Closed and replaced by an equal-or-higher-authority claim at `at_ms`.
    Superseded { by_claim_id: u64, at_ms: u64 },
    /// Explicitly forgotten by an equal-or-higher-authority actor at `at_ms`.
    Forgotten { at_ms: u64 },
}

/// Verified kernel record for a single bi-temporal memory claim.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct ClaimKernelRecord {
    pub claim_id: u64,
    pub authority: MemoryAuthority,
    pub valid_from_ms: u64,
    pub valid_until_ms: Option<u64>,
    pub status: ClaimStatus,
    pub contested_by: Option<u64>,
}

/// Closed deterministic refusal vocabulary for memory kernel operations.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum MemoryRefusal {
    /// Attempted to mint an `Operator` claim without direct operator provenance.
    UnauthorizedOperatorMint,
    /// Attempted to mint a `Verified` claim without a promotable mark (`MarkState::Marked`).
    UnverifiedMarkRequired,
    /// Attempted to mint a `Verified`, `Observed`, or `Derived` claim without an evidence reference.
    MissingEvidenceRef,
    /// Attempted to supersede or contest a claim with itself.
    SelfSupersession,
    /// Attempted to supersede, contest, or forget an already closed claim.
    TargetAlreadyClosed,
    /// Challenger claim is not in `ClaimStatus::Active`.
    ChallengerNotActive,
    /// Transition timestamp precedes the target or challenger `valid_from_ms`.
    InvalidTemporalOrder,
    /// Actor authority is strictly below the target claim's authority for `apply_forget`.
    InsufficientAuthorityForForget,
    /// Attempted to relabel a claim to a higher authority without valid provenance.
    AuthorityEscalation,
}

/// Admission request for creating a new live claim.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct ClaimAdmissionRequest {
    pub claim_id: u64,
    pub requested_authority: MemoryAuthority,
    pub valid_from_ms: u64,
    pub operator_direct: bool,
    pub mark_state: MarkState,
    pub has_evidence_ref: bool,
}

/// Outcome of `apply_supersede_or_contest` when admitted.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum SupersessionOutcome {
    /// Challenger had `authority >= target.authority`; target is now closed.
    Superseded { updated_target: ClaimKernelRecord },
    /// Challenger had `authority < target.authority`; target remains live and is marked `Contested`.
    Contested { updated_target: ClaimKernelRecord },
}

/// On-disk memory store version header.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct StoreVersionHeader {
    pub store_version: u32,
    pub min_reader_version: u32,
}

/// Access mode permitted for a reader opening a store with a given version header.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum StoreAccessMode {
    /// Reader may read and write directly without migration.
    ReadWrite,
    /// Reader must migrate the store from `from_version` to `to_version` before mutating.
    ReadWriteAfterMigrate { from_version: u32, to_version: u32 },
    /// Reader is older than `min_reader_version` and must fall back to read-only access.
    ReadOnlyLegacyFallback,
}

/// Mutation operation used in inductive trace-level safety proofs.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum ClaimMutationOp {
    SupersedeOrContest {
        challenger: ClaimKernelRecord,
        at_ms: u64,
    },
    Forget {
        actor: MemoryAuthority,
        at_ms: u64,
    },
}

// ----------------------------------------------------------------------------
// Pure Specification Functions
// ----------------------------------------------------------------------------

/// Numeric rank in the authority lattice (`Derived=0 < Observed=1 < Verified=2 < Operator=3`).
pub open spec fn authority_rank_spec(a: MemoryAuthority) -> u8 {
    match a {
        MemoryAuthority::Derived => 0u8,
        MemoryAuthority::Observed => 1u8,
        MemoryAuthority::Verified => 2u8,
        MemoryAuthority::Operator => 3u8,
    }
}

/// Partial (and total) order `a >= b` on `MemoryAuthority`.
pub open spec fn authority_at_least_spec(a: MemoryAuthority, b: MemoryAuthority) -> bool {
    authority_rank_spec(a) >= authority_rank_spec(b)
}

/// Greatest lower bound `min(a, b)` in the `MemoryAuthority` lattice.
pub open spec fn min_authority_spec(a: MemoryAuthority, b: MemoryAuthority) -> MemoryAuthority {
    if authority_rank_spec(a) <= authority_rank_spec(b) {
        a
    } else {
        b
    }
}

/// Whether a claim is currently live (`Active` or `Contested`).
pub open spec fn claim_is_live_spec(claim: ClaimKernelRecord) -> bool {
    match claim.status {
        ClaimStatus::Active => true,
        ClaimStatus::Contested => true,
        ClaimStatus::Superseded { .. } => false,
        ClaimStatus::Forgotten { .. } => false,
    }
}

/// Structural and temporal well-formedness invariant of a `ClaimKernelRecord`.
pub open spec fn valid_claim_record_spec(claim: ClaimKernelRecord) -> bool {
    match claim.status {
        ClaimStatus::Active => {
            claim.valid_until_ms.is_none() && claim.contested_by.is_none()
        },
        ClaimStatus::Contested => {
            claim.valid_until_ms.is_none()
                && match claim.contested_by {
                    Option::Some(cid) => cid != claim.claim_id,
                    Option::None => false,
                }
        },
        ClaimStatus::Superseded { by_claim_id, at_ms } => {
            by_claim_id != claim.claim_id
                && claim.valid_from_ms <= at_ms
                && claim.valid_until_ms == Option::Some(at_ms)
                && match claim.contested_by {
                    Option::Some(cid) => cid != claim.claim_id,
                    Option::None => true,
                }
        },
        ClaimStatus::Forgotten { at_ms } => {
            claim.valid_from_ms <= at_ms
                && claim.valid_until_ms == Option::Some(at_ms)
                && match claim.contested_by {
                    Option::Some(cid) => cid != claim.claim_id,
                    Option::None => true,
                }
        },
    }
}

/// Bi-temporal half-open validity predicate: `valid_from_ms <= query_ms < valid_until_ms`
/// (or `valid_from_ms <= query_ms` when `valid_until_ms` is `None`).
pub open spec fn is_valid_at_spec(claim: ClaimKernelRecord, query_ms: u64) -> bool {
    claim.valid_from_ms <= query_ms
        && match claim.valid_until_ms {
            Option::None => true,
            Option::Some(until_ms) => query_ms < until_ms,
        }
}

/// Exact deterministic refusal reason for `admit_claim`, if any.
pub open spec fn admit_claim_refusal_spec(req: ClaimAdmissionRequest) -> Option<MemoryRefusal> {
    match req.requested_authority {
        MemoryAuthority::Operator => {
            if !req.operator_direct {
                Option::Some(MemoryRefusal::UnauthorizedOperatorMint)
            } else {
                Option::None
            }
        },
        MemoryAuthority::Verified => {
            if !crate::spec::mark_promotable(req.mark_state) {
                Option::Some(MemoryRefusal::UnverifiedMarkRequired)
            } else if !req.has_evidence_ref {
                Option::Some(MemoryRefusal::MissingEvidenceRef)
            } else {
                Option::None
            }
        },
        MemoryAuthority::Observed => {
            if !req.has_evidence_ref {
                Option::Some(MemoryRefusal::MissingEvidenceRef)
            } else {
                Option::None
            }
        },
        MemoryAuthority::Derived => {
            if !req.has_evidence_ref {
                Option::Some(MemoryRefusal::MissingEvidenceRef)
            } else {
                Option::None
            }
        },
    }
}

/// Pure total specification of `admit_claim`.
pub open spec fn admit_claim_spec(
    req: ClaimAdmissionRequest,
) -> Result<ClaimKernelRecord, MemoryRefusal> {
    match admit_claim_refusal_spec(req) {
        Option::Some(r) => Result::Err(r),
        Option::None => Result::Ok(ClaimKernelRecord {
            claim_id: req.claim_id,
            authority: req.requested_authority,
            valid_from_ms: req.valid_from_ms,
            valid_until_ms: Option::None,
            status: ClaimStatus::Active,
            contested_by: Option::None,
        }),
    }
}

/// Authority ceiling for synthesized claims:
/// - LLM synthesis always yields `Derived`.
/// - Deterministic synthesis yields `min(Observed, min(a, b))`.
pub open spec fn synthesized_authority_spec(
    is_llm: bool,
    a: MemoryAuthority,
    b: MemoryAuthority,
) -> MemoryAuthority {
    if is_llm {
        MemoryAuthority::Derived
    } else {
        min_authority_spec(MemoryAuthority::Observed, min_authority_spec(a, b))
    }
}

/// Whether relabeling a claim from `from` to `to` is authorized.
pub open spec fn authority_relabel_allowed_spec(
    from: MemoryAuthority,
    to: MemoryAuthority,
    operator_direct: bool,
    mark_state: MarkState,
    has_evidence_ref: bool,
) -> bool {
    authority_at_least_spec(from, to)
        || match to {
            MemoryAuthority::Operator => operator_direct,
            MemoryAuthority::Verified => crate::spec::mark_promotable(mark_state) && has_evidence_ref,
            MemoryAuthority::Observed => false,
            MemoryAuthority::Derived => true,
        }
}

/// Pure total specification of `check_authority_relabel`.
pub open spec fn check_authority_relabel_spec(
    from: MemoryAuthority,
    to: MemoryAuthority,
    operator_direct: bool,
    mark_state: MarkState,
    has_evidence_ref: bool,
) -> Result<MemoryAuthority, MemoryRefusal> {
    if authority_relabel_allowed_spec(from, to, operator_direct, mark_state, has_evidence_ref) {
        Result::Ok(to)
    } else {
        Result::Err(MemoryRefusal::AuthorityEscalation)
    }
}

/// Deterministic refusal priority for `apply_supersede_or_contest`:
/// 1. `SelfSupersession`
/// 2. `TargetAlreadyClosed`
/// 3. `ChallengerNotActive`
/// 4. `InvalidTemporalOrder`
pub open spec fn supersede_or_contest_refusal_spec(
    target: ClaimKernelRecord,
    challenger: ClaimKernelRecord,
    at_ms: u64,
) -> Option<MemoryRefusal> {
    if target.claim_id == challenger.claim_id {
        Option::Some(MemoryRefusal::SelfSupersession)
    } else if !claim_is_live_spec(target) {
        Option::Some(MemoryRefusal::TargetAlreadyClosed)
    } else if challenger.status != ClaimStatus::Active {
        Option::Some(MemoryRefusal::ChallengerNotActive)
    } else if at_ms < target.valid_from_ms || at_ms < challenger.valid_from_ms {
        Option::Some(MemoryRefusal::InvalidTemporalOrder)
    } else {
        Option::None
    }
}

/// Pure total specification of `apply_supersede_or_contest`.
pub open spec fn apply_supersede_or_contest_spec(
    target: ClaimKernelRecord,
    challenger: ClaimKernelRecord,
    at_ms: u64,
) -> Result<SupersessionOutcome, MemoryRefusal> {
    match supersede_or_contest_refusal_spec(target, challenger, at_ms) {
        Option::Some(r) => Result::Err(r),
        Option::None => {
            if authority_at_least_spec(challenger.authority, target.authority) {
                Result::Ok(SupersessionOutcome::Superseded {
                    updated_target: ClaimKernelRecord {
                        claim_id: target.claim_id,
                        authority: target.authority,
                        valid_from_ms: target.valid_from_ms,
                        valid_until_ms: Option::Some(at_ms),
                        status: ClaimStatus::Superseded {
                            by_claim_id: challenger.claim_id,
                            at_ms,
                        },
                        contested_by: target.contested_by,
                    },
                })
            } else {
                Result::Ok(SupersessionOutcome::Contested {
                    updated_target: ClaimKernelRecord {
                        claim_id: target.claim_id,
                        authority: target.authority,
                        valid_from_ms: target.valid_from_ms,
                        valid_until_ms: Option::None,
                        status: ClaimStatus::Contested,
                        contested_by: Option::Some(challenger.claim_id),
                    },
                })
            }
        },
    }
}

/// Extract the resulting `ClaimKernelRecord` from a `SupersessionOutcome`.
pub open spec fn supersession_outcome_record_spec(
    outcome: SupersessionOutcome,
) -> ClaimKernelRecord {
    match outcome {
        SupersessionOutcome::Superseded { updated_target } => updated_target,
        SupersessionOutcome::Contested { updated_target } => updated_target,
    }
}

/// Deterministic refusal priority for `apply_forget`:
/// 1. `InsufficientAuthorityForForget` (always enforced whenever `actor < target.authority`)
/// 2. `TargetAlreadyClosed`
/// 3. `InvalidTemporalOrder`
pub open spec fn forget_refusal_spec(
    target: ClaimKernelRecord,
    actor: MemoryAuthority,
    at_ms: u64,
) -> Option<MemoryRefusal> {
    if !authority_at_least_spec(actor, target.authority) {
        Option::Some(MemoryRefusal::InsufficientAuthorityForForget)
    } else if !claim_is_live_spec(target) {
        Option::Some(MemoryRefusal::TargetAlreadyClosed)
    } else if at_ms < target.valid_from_ms {
        Option::Some(MemoryRefusal::InvalidTemporalOrder)
    } else {
        Option::None
    }
}

/// Pure total specification of `apply_forget`.
pub open spec fn apply_forget_spec(
    target: ClaimKernelRecord,
    actor: MemoryAuthority,
    at_ms: u64,
) -> Result<ClaimKernelRecord, MemoryRefusal> {
    match forget_refusal_spec(target, actor, at_ms) {
        Option::Some(r) => Result::Err(r),
        Option::None => Result::Ok(ClaimKernelRecord {
            claim_id: target.claim_id,
            authority: target.authority,
            valid_from_ms: target.valid_from_ms,
            valid_until_ms: Option::Some(at_ms),
            status: ClaimStatus::Forgotten { at_ms },
            contested_by: target.contested_by,
        }),
    }
}

/// Pure specification of `evaluate_store_compat`.
pub open spec fn evaluate_store_compat_spec(
    reader_version: u32,
    header: StoreVersionHeader,
) -> StoreAccessMode {
    if reader_version < header.min_reader_version {
        StoreAccessMode::ReadOnlyLegacyFallback
    } else if header.store_version < reader_version {
        StoreAccessMode::ReadWriteAfterMigrate {
            from_version: header.store_version,
            to_version: reader_version,
        }
    } else {
        StoreAccessMode::ReadWrite
    }
}

/// Whether a `StoreAccessMode` permits store mutations.
pub open spec fn can_mutate_store_spec(mode: StoreAccessMode) -> bool {
    match mode {
        StoreAccessMode::ReadWrite => true,
        StoreAccessMode::ReadWriteAfterMigrate { .. } => true,
        StoreAccessMode::ReadOnlyLegacyFallback => false,
    }
}

/// Authority of a trace operation.
pub open spec fn op_authority_spec(op: ClaimMutationOp) -> MemoryAuthority {
    match op {
        ClaimMutationOp::SupersedeOrContest { challenger, .. } => challenger.authority,
        ClaimMutationOp::Forget { actor, .. } => actor,
    }
}

/// Single step of a claim mutation trace (refused ops leave the target unchanged).
pub open spec fn apply_claim_op_spec(
    target: ClaimKernelRecord,
    op: ClaimMutationOp,
) -> ClaimKernelRecord {
    match op {
        ClaimMutationOp::SupersedeOrContest { challenger, at_ms } => {
            match apply_supersede_or_contest_spec(target, challenger, at_ms) {
                Result::Ok(outcome) => supersession_outcome_record_spec(outcome),
                Result::Err(_) => target,
            }
        },
        ClaimMutationOp::Forget { actor, at_ms } => {
            match apply_forget_spec(target, actor, at_ms) {
                Result::Ok(updated) => updated,
                Result::Err(_) => target,
            }
        },
    }
}

/// Fold a finite sequence of `ClaimMutationOp`s onto an initial claim record.
pub open spec fn apply_claim_trace_spec(
    initial: ClaimKernelRecord,
    ops: Seq<ClaimMutationOp>,
) -> ClaimKernelRecord
    decreases ops.len(),
{
    if ops.len() == 0 {
        initial
    } else {
        let prev = apply_claim_trace_spec(initial, ops.drop_last());
        apply_claim_op_spec(prev, ops.last())
    }
}

// ----------------------------------------------------------------------------
// Central Mathematical Lemmas & Theorems
// ----------------------------------------------------------------------------

/// Lattice order laws for `MemoryAuthority`: reflexivity, antisymmetry,
/// transitivity, totality, and `min_authority_spec` as greatest lower bound.
pub proof fn lemma_authority_lattice_laws(
    a: MemoryAuthority,
    b: MemoryAuthority,
    c: MemoryAuthority,
)
    ensures
        authority_at_least_spec(a, a),
        (authority_at_least_spec(a, b) && authority_at_least_spec(b, a)) ==> a == b,
        (authority_at_least_spec(a, b) && authority_at_least_spec(b, c))
            ==> authority_at_least_spec(a, c),
        authority_at_least_spec(a, b) || authority_at_least_spec(b, a),
        authority_at_least_spec(a, min_authority_spec(a, b)),
        authority_at_least_spec(b, min_authority_spec(a, b)),
        (authority_at_least_spec(a, c) && authority_at_least_spec(b, c))
            ==> authority_at_least_spec(min_authority_spec(a, b), c),
{
}

/// Synthesis ceiling theorem: `synthesized_authority_spec` never mints
/// `Verified` or `Operator`, never exceeds either input, yields `Derived` for
/// LLM synthesis, and yields `min(Observed, min(a, b))` for deterministic
/// synthesis.
pub proof fn lemma_synthesized_authority_bounds(
    is_llm: bool,
    a: MemoryAuthority,
    b: MemoryAuthority,
)
    ensures
        is_llm ==> synthesized_authority_spec(is_llm, a, b) == MemoryAuthority::Derived,
        !is_llm ==> synthesized_authority_spec(is_llm, a, b)
            == min_authority_spec(MemoryAuthority::Observed, min_authority_spec(a, b)),
        synthesized_authority_spec(is_llm, a, b) != MemoryAuthority::Verified,
        synthesized_authority_spec(is_llm, a, b) != MemoryAuthority::Operator,
        authority_at_least_spec(MemoryAuthority::Observed, synthesized_authority_spec(is_llm, a, b)),
        authority_at_least_spec(a, synthesized_authority_spec(is_llm, a, b)),
        authority_at_least_spec(b, synthesized_authority_spec(is_llm, a, b)),
{
}

/// Bi-temporal preservation theorem for `apply_supersede_or_contest_spec`:
/// - On `Superseded`: target becomes closed with `valid_until_ms == Some(at_ms)`,
///   preserves historical validity for every `t < at_ms` (and specifically is
///   valid for `valid_from_ms <= t < at_ms`), and is invalid for all `t >= at_ms`.
/// - On `Contested`: target stays live with `valid_until_ms == None` and
///   identical validity for every `t: u64`.
pub proof fn lemma_supersede_or_contest_bitemporal(
    target: ClaimKernelRecord,
    challenger: ClaimKernelRecord,
    at_ms: u64,
)
    requires
        valid_claim_record_spec(target),
    ensures
        match apply_supersede_or_contest_spec(target, challenger, at_ms) {
            Result::Ok(SupersessionOutcome::Superseded { updated_target }) => {
                &&& authority_at_least_spec(challenger.authority, target.authority)
                &&& valid_claim_record_spec(updated_target)
                &&& !claim_is_live_spec(updated_target)
                &&& updated_target.valid_until_ms == Option::Some(at_ms)
                &&& updated_target.authority == target.authority
                &&& forall|t: u64|
                    t < at_ms ==> (is_valid_at_spec(updated_target, t)
                        <==> is_valid_at_spec(target, t))
                &&& forall|t: u64|
                    (target.valid_from_ms <= t && t < at_ms)
                        ==> is_valid_at_spec(updated_target, t)
                &&& forall|t: u64| t >= at_ms ==> !is_valid_at_spec(updated_target, t)
            },
            Result::Ok(SupersessionOutcome::Contested { updated_target }) => {
                &&& !authority_at_least_spec(challenger.authority, target.authority)
                &&& valid_claim_record_spec(updated_target)
                &&& claim_is_live_spec(updated_target)
                &&& updated_target.valid_until_ms.is_none()
                &&& updated_target.authority == target.authority
                &&& updated_target.contested_by == Option::Some(challenger.claim_id)
                &&& forall|t: u64|
                    is_valid_at_spec(updated_target, t) <==> is_valid_at_spec(target, t)
            },
            Result::Err(_) => supersede_or_contest_refusal_spec(target, challenger, at_ms).is_some(),
        },
{
}

/// Store version compatibility theorem: mutation is permitted if and only if
/// `header.min_reader_version <= reader_version`.
pub proof fn lemma_store_compat_mutation_gate(
    reader_version: u32,
    header: StoreVersionHeader,
)
    ensures
        can_mutate_store_spec(evaluate_store_compat_spec(reader_version, header))
            <==> header.min_reader_version <= reader_version,
{
}

/// Inductive sequence-level safety theorem:
/// No finite trace of `SupersedeOrContest` / `Forget` operations whose
/// challenger/actor authority is strictly lower than a live claim's authority
/// can ever close, expire (`valid_until_ms != None`), or mutate the authority
/// (or bi-temporal validity at any `t`) of that claim.
pub proof fn lemma_lower_authority_trace_never_closes_target(
    initial: ClaimKernelRecord,
    ops: Seq<ClaimMutationOp>,
)
    requires
        valid_claim_record_spec(initial),
        claim_is_live_spec(initial),
        forall|i: int|
            0 <= i < ops.len() ==> authority_rank_spec(op_authority_spec(#[trigger] ops[i]))
                < authority_rank_spec(initial.authority),
    ensures
        valid_claim_record_spec(apply_claim_trace_spec(initial, ops)),
        claim_is_live_spec(apply_claim_trace_spec(initial, ops)),
        apply_claim_trace_spec(initial, ops).valid_until_ms.is_none(),
        apply_claim_trace_spec(initial, ops).authority == initial.authority,
        apply_claim_trace_spec(initial, ops).claim_id == initial.claim_id,
        apply_claim_trace_spec(initial, ops).valid_from_ms == initial.valid_from_ms,
        forall|t: u64|
            is_valid_at_spec(apply_claim_trace_spec(initial, ops), t)
                <==> is_valid_at_spec(initial, t),
    decreases ops.len(),
{
    if ops.len() > 0 {
        let prefix = ops.drop_last();
        assert forall|i: int| 0 <= i < prefix.len() implies authority_rank_spec(
            op_authority_spec(#[trigger] prefix[i]),
        ) < authority_rank_spec(initial.authority) by {
            assert(prefix[i] == ops[i]);
        };
        lemma_lower_authority_trace_never_closes_target(initial, prefix);
        let prev = apply_claim_trace_spec(initial, prefix);
        let last_idx = ops.len() - 1;
        assert(ops[last_idx] == ops.last());
        assert(authority_rank_spec(op_authority_spec(ops.last()))
            < authority_rank_spec(prev.authority));
        match ops.last() {
            ClaimMutationOp::SupersedeOrContest { challenger, at_ms } => {
                lemma_supersede_or_contest_bitemporal(prev, challenger, at_ms);
            },
            ClaimMutationOp::Forget { actor, at_ms } => {
                assert(!authority_at_least_spec(actor, prev.authority));
                assert(apply_forget_spec(prev, actor, at_ms)
                    == Result::<ClaimKernelRecord, MemoryRefusal>::Err(
                        MemoryRefusal::InsufficientAuthorityForForget,
                    ));
            },
        }
    }
}

// ----------------------------------------------------------------------------
// Verified Executable Functions
// ----------------------------------------------------------------------------

/// Numeric rank in the authority lattice (`Derived=0 < Observed=1 < Verified=2 < Operator=3`).
pub fn authority_rank(a: MemoryAuthority) -> (rank: u8)
    ensures
        rank == authority_rank_spec(a),
        rank <= 3u8,
{
    match a {
        MemoryAuthority::Derived => 0u8,
        MemoryAuthority::Observed => 1u8,
        MemoryAuthority::Verified => 2u8,
        MemoryAuthority::Operator => 3u8,
    }
}

/// Returns `true` iff `a >= b` in the authority lattice.
pub fn authority_at_least(a: MemoryAuthority, b: MemoryAuthority) -> (ok: bool)
    ensures
        ok <==> authority_at_least_spec(a, b),
{
    authority_rank(a) >= authority_rank(b)
}

/// Returns the greatest lower bound `min(a, b)` in the authority lattice.
pub fn min_authority(a: MemoryAuthority, b: MemoryAuthority) -> (m: MemoryAuthority)
    ensures
        m == min_authority_spec(a, b),
        authority_at_least_spec(a, m),
        authority_at_least_spec(b, m),
        m == a || m == b,
{
    if authority_rank(a) <= authority_rank(b) {
        a
    } else {
        b
    }
}

/// Returns `true` iff `claim` is live (`Active` or `Contested`).
pub fn claim_is_live(claim: ClaimKernelRecord) -> (live: bool)
    ensures
        live <==> claim_is_live_spec(claim),
{
    match claim.status {
        ClaimStatus::Active => true,
        ClaimStatus::Contested => true,
        ClaimStatus::Superseded { .. } => false,
        ClaimStatus::Forgotten { .. } => false,
    }
}

/// Returns `true` iff `claim` satisfies all structural and temporal record invariants.
pub fn valid_claim_record(claim: ClaimKernelRecord) -> (valid: bool)
    ensures
        valid <==> valid_claim_record_spec(claim),
{
    match claim.status {
        ClaimStatus::Active => claim.valid_until_ms.is_none() && claim.contested_by.is_none(),
        ClaimStatus::Contested => {
            if claim.valid_until_ms.is_some() {
                false
            } else {
                match claim.contested_by {
                    Option::Some(cid) => cid != claim.claim_id,
                    Option::None => false,
                }
            }
        },
        ClaimStatus::Superseded { by_claim_id, at_ms } => {
            let until_ok = match claim.valid_until_ms {
                Option::Some(u) => u == at_ms,
                Option::None => false,
            };
            let contested_ok = match claim.contested_by {
                Option::Some(cid) => cid != claim.claim_id,
                Option::None => true,
            };
            by_claim_id != claim.claim_id && claim.valid_from_ms <= at_ms && until_ok
                && contested_ok
        },
        ClaimStatus::Forgotten { at_ms } => {
            let until_ok = match claim.valid_until_ms {
                Option::Some(u) => u == at_ms,
                Option::None => false,
            };
            let contested_ok = match claim.contested_by {
                Option::Some(cid) => cid != claim.claim_id,
                Option::None => true,
            };
            claim.valid_from_ms <= at_ms && until_ok && contested_ok
        },
    }
}

/// Evaluates whether `claim` is bi-temporally valid at `query_ms`.
pub fn is_valid_at(claim: ClaimKernelRecord, query_ms: u64) -> (valid: bool)
    ensures
        valid <==> is_valid_at_spec(claim, query_ms),
{
    if query_ms < claim.valid_from_ms {
        false
    } else {
        match claim.valid_until_ms {
            Option::None => true,
            Option::Some(until_ms) => query_ms < until_ms,
        }
    }
}

/// Executable helper matching `crate::spec::mark_promotable`.
fn is_mark_promotable_exec(state: MarkState) -> (ok: bool)
    ensures
        ok <==> crate::spec::mark_promotable(state),
{
    match state {
        MarkState::Pending => false,
        MarkState::VerificationFailed => false,
        MarkState::Marked => true,
    }
}

/// Admit a new claim into the memory kernel, enforcing epistemic provenance gates.
pub fn admit_claim(req: ClaimAdmissionRequest) -> (res: Result<ClaimKernelRecord, MemoryRefusal>)
    ensures
        res == admit_claim_spec(req),
        res.is_ok() <==> admit_claim_refusal_spec(req).is_none(),
        res.is_err() <==> admit_claim_refusal_spec(req).is_some(),
        match res {
            Result::Ok(rec) => {
                &&& valid_claim_record_spec(rec)
                &&& claim_is_live_spec(rec)
                &&& rec.status == ClaimStatus::Active
                &&& rec.authority == req.requested_authority
                &&& (rec.authority == MemoryAuthority::Operator ==> req.operator_direct)
                &&& (rec.authority == MemoryAuthority::Verified ==> (crate::spec::mark_promotable(
                    req.mark_state,
                ) && req.has_evidence_ref))
                &&& ((rec.authority == MemoryAuthority::Observed
                    || rec.authority == MemoryAuthority::Derived) ==> req.has_evidence_ref)
            },
            Result::Err(r) => admit_claim_refusal_spec(req) == Option::Some(r),
        },
{
    match req.requested_authority {
        MemoryAuthority::Operator => {
            if !req.operator_direct {
                return Result::Err(MemoryRefusal::UnauthorizedOperatorMint);
            }
        },
        MemoryAuthority::Verified => {
            if !is_mark_promotable_exec(req.mark_state) {
                return Result::Err(MemoryRefusal::UnverifiedMarkRequired);
            }
            if !req.has_evidence_ref {
                return Result::Err(MemoryRefusal::MissingEvidenceRef);
            }
        },
        MemoryAuthority::Observed => {
            if !req.has_evidence_ref {
                return Result::Err(MemoryRefusal::MissingEvidenceRef);
            }
        },
        MemoryAuthority::Derived => {
            if !req.has_evidence_ref {
                return Result::Err(MemoryRefusal::MissingEvidenceRef);
            }
        },
    }
    Result::Ok(ClaimKernelRecord {
        claim_id: req.claim_id,
        authority: req.requested_authority,
        valid_from_ms: req.valid_from_ms,
        valid_until_ms: Option::None,
        status: ClaimStatus::Active,
        contested_by: Option::None,
    })
}

/// Compute the maximum permissible authority for a synthesized claim.
pub fn synthesized_authority(
    is_llm: bool,
    a: MemoryAuthority,
    b: MemoryAuthority,
) -> (out: MemoryAuthority)
    ensures
        out == synthesized_authority_spec(is_llm, a, b),
        is_llm ==> out == MemoryAuthority::Derived,
        !is_llm ==> out == min_authority_spec(MemoryAuthority::Observed, min_authority_spec(a, b)),
        out != MemoryAuthority::Verified,
        out != MemoryAuthority::Operator,
        authority_at_least_spec(MemoryAuthority::Observed, out),
        authority_at_least_spec(a, out),
        authority_at_least_spec(b, out),
{
    let out = if is_llm {
        MemoryAuthority::Derived
    } else {
        min_authority(MemoryAuthority::Observed, min_authority(a, b))
    };
    proof {
        lemma_synthesized_authority_bounds(is_llm, a, b);
    }
    out
}

/// Check whether relabeling a claim from `from` to `to` is permitted, refusing
/// any unverified authority escalation with `MemoryRefusal::AuthorityEscalation`.
pub fn check_authority_relabel(
    from: MemoryAuthority,
    to: MemoryAuthority,
    operator_direct: bool,
    mark_state: MarkState,
    has_evidence_ref: bool,
) -> (res: Result<MemoryAuthority, MemoryRefusal>)
    ensures
        res == check_authority_relabel_spec(from, to, operator_direct, mark_state, has_evidence_ref),
        res.is_ok() <==> authority_relabel_allowed_spec(
            from,
            to,
            operator_direct,
            mark_state,
            has_evidence_ref,
        ),
        res.is_err() <==> !authority_relabel_allowed_spec(
            from,
            to,
            operator_direct,
            mark_state,
            has_evidence_ref,
        ),
        res.is_err() ==> res == Result::<MemoryAuthority, MemoryRefusal>::Err(
            MemoryRefusal::AuthorityEscalation,
        ),
{
    if authority_at_least(from, to) {
        return Result::Ok(to);
    }
    let allowed = match to {
        MemoryAuthority::Operator => operator_direct,
        MemoryAuthority::Verified => is_mark_promotable_exec(mark_state) && has_evidence_ref,
        MemoryAuthority::Observed => false,
        MemoryAuthority::Derived => true,
    };
    if allowed {
        Result::Ok(to)
    } else {
        Result::Err(MemoryRefusal::AuthorityEscalation)
    }
}

/// Supersede `target` with `challenger` at `at_ms` if `challenger.authority >= target.authority`,
/// otherwise transition `target` to `Contested` while keeping it live.
pub fn apply_supersede_or_contest(
    target: ClaimKernelRecord,
    challenger: ClaimKernelRecord,
    at_ms: u64,
) -> (res: Result<SupersessionOutcome, MemoryRefusal>)
    ensures
        res == apply_supersede_or_contest_spec(target, challenger, at_ms),
        res.is_ok() <==> supersede_or_contest_refusal_spec(target, challenger, at_ms).is_none(),
        res.is_err() <==> supersede_or_contest_refusal_spec(target, challenger, at_ms).is_some(),
        valid_claim_record_spec(target) ==> match res {
            Result::Ok(SupersessionOutcome::Superseded { updated_target }) => {
                &&& authority_at_least_spec(challenger.authority, target.authority)
                &&& valid_claim_record_spec(updated_target)
                &&& !claim_is_live_spec(updated_target)
                &&& updated_target.valid_until_ms == Option::Some(at_ms)
                &&& forall|t: u64|
                    (target.valid_from_ms <= t && t < at_ms)
                        ==> is_valid_at_spec(updated_target, t)
                &&& forall|t: u64| t >= at_ms ==> !is_valid_at_spec(updated_target, t)
            },
            Result::Ok(SupersessionOutcome::Contested { updated_target }) => {
                &&& !authority_at_least_spec(challenger.authority, target.authority)
                &&& valid_claim_record_spec(updated_target)
                &&& claim_is_live_spec(updated_target)
                &&& updated_target.valid_until_ms.is_none()
                &&& forall|t: u64|
                    is_valid_at_spec(updated_target, t) <==> is_valid_at_spec(target, t)
            },
            Result::Err(_) => true,
        },
{
    if target.claim_id == challenger.claim_id {
        return Result::Err(MemoryRefusal::SelfSupersession);
    }
    if !claim_is_live(target) {
        return Result::Err(MemoryRefusal::TargetAlreadyClosed);
    }
    let challenger_active = match challenger.status {
        ClaimStatus::Active => true,
        _ => false,
    };
    if !challenger_active {
        return Result::Err(MemoryRefusal::ChallengerNotActive);
    }
    if at_ms < target.valid_from_ms || at_ms < challenger.valid_from_ms {
        return Result::Err(MemoryRefusal::InvalidTemporalOrder);
    }
    let res = if authority_at_least(challenger.authority, target.authority) {
        Result::Ok(SupersessionOutcome::Superseded {
            updated_target: ClaimKernelRecord {
                claim_id: target.claim_id,
                authority: target.authority,
                valid_from_ms: target.valid_from_ms,
                valid_until_ms: Option::Some(at_ms),
                status: ClaimStatus::Superseded {
                    by_claim_id: challenger.claim_id,
                    at_ms,
                },
                contested_by: target.contested_by,
            },
        })
    } else {
        Result::Ok(SupersessionOutcome::Contested {
            updated_target: ClaimKernelRecord {
                claim_id: target.claim_id,
                authority: target.authority,
                valid_from_ms: target.valid_from_ms,
                valid_until_ms: Option::None,
                status: ClaimStatus::Contested,
                contested_by: Option::Some(challenger.claim_id),
            },
        })
    };
    proof {
        if valid_claim_record_spec(target) {
            lemma_supersede_or_contest_bitemporal(target, challenger, at_ms);
        }
    }
    res
}

/// Extract the updated `ClaimKernelRecord` from a `SupersessionOutcome`.
pub fn supersession_outcome_record(outcome: SupersessionOutcome) -> (rec: ClaimKernelRecord)
    ensures
        rec == supersession_outcome_record_spec(outcome),
{
    match outcome {
        SupersessionOutcome::Superseded { updated_target } => updated_target,
        SupersessionOutcome::Contested { updated_target } => updated_target,
    }
}

/// Forget a live claim at `at_ms`, refusing `InsufficientAuthorityForForget`
/// whenever `actor < target.authority`.
pub fn apply_forget(
    target: ClaimKernelRecord,
    actor: MemoryAuthority,
    at_ms: u64,
) -> (res: Result<ClaimKernelRecord, MemoryRefusal>)
    ensures
        res == apply_forget_spec(target, actor, at_ms),
        res.is_ok() <==> forget_refusal_spec(target, actor, at_ms).is_none(),
        res.is_err() <==> forget_refusal_spec(target, actor, at_ms).is_some(),
        !authority_at_least_spec(actor, target.authority) ==> res
            == Result::<ClaimKernelRecord, MemoryRefusal>::Err(
                MemoryRefusal::InsufficientAuthorityForForget,
            ),
        valid_claim_record_spec(target) ==> match res {
            Result::Ok(updated) => {
                &&& valid_claim_record_spec(updated)
                &&& !claim_is_live_spec(updated)
                &&& updated.valid_until_ms == Option::Some(at_ms)
                &&& updated.authority == target.authority
                &&& forall|t: u64|
                    (target.valid_from_ms <= t && t < at_ms) ==> is_valid_at_spec(updated, t)
                &&& forall|t: u64| t >= at_ms ==> !is_valid_at_spec(updated, t)
            },
            Result::Err(_) => true,
        },
{
    if !authority_at_least(actor, target.authority) {
        return Result::Err(MemoryRefusal::InsufficientAuthorityForForget);
    }
    if !claim_is_live(target) {
        return Result::Err(MemoryRefusal::TargetAlreadyClosed);
    }
    if at_ms < target.valid_from_ms {
        return Result::Err(MemoryRefusal::InvalidTemporalOrder);
    }
    Result::Ok(ClaimKernelRecord {
        claim_id: target.claim_id,
        authority: target.authority,
        valid_from_ms: target.valid_from_ms,
        valid_until_ms: Option::Some(at_ms),
        status: ClaimStatus::Forgotten { at_ms },
        contested_by: target.contested_by,
    })
}

/// Returns `true` iff `mode` permits store mutations.
pub fn can_mutate_store(mode: StoreAccessMode) -> (ok: bool)
    ensures
        ok <==> can_mutate_store_spec(mode),
{
    match mode {
        StoreAccessMode::ReadWrite => true,
        StoreAccessMode::ReadWriteAfterMigrate { .. } => true,
        StoreAccessMode::ReadOnlyLegacyFallback => false,
    }
}

/// Evaluate schema version compatibility for a reader opening a memory store.
pub fn evaluate_store_compat(
    reader_version: u32,
    header: StoreVersionHeader,
) -> (mode: StoreAccessMode)
    ensures
        mode == evaluate_store_compat_spec(reader_version, header),
        can_mutate_store_spec(mode) <==> header.min_reader_version <= reader_version,
        (mode == StoreAccessMode::ReadOnlyLegacyFallback) <==> reader_version
            < header.min_reader_version,
{
    let mode = if reader_version < header.min_reader_version {
        StoreAccessMode::ReadOnlyLegacyFallback
    } else if header.store_version < reader_version {
        StoreAccessMode::ReadWriteAfterMigrate {
            from_version: header.store_version,
            to_version: reader_version,
        }
    } else {
        StoreAccessMode::ReadWrite
    };
    proof {
        lemma_store_compat_mutation_gate(reader_version, header);
    }
    mode
}

// ----------------------------------------------------------------------------
// Non-Vacuity Witnesses
// ----------------------------------------------------------------------------

pub open spec fn witness_operator_claim() -> ClaimKernelRecord {
    ClaimKernelRecord {
        claim_id: 1u64,
        authority: MemoryAuthority::Operator,
        valid_from_ms: 100u64,
        valid_until_ms: Option::None,
        status: ClaimStatus::Active,
        contested_by: Option::None,
    }
}

pub open spec fn witness_verified_claim() -> ClaimKernelRecord {
    ClaimKernelRecord {
        claim_id: 2u64,
        authority: MemoryAuthority::Verified,
        valid_from_ms: 150u64,
        valid_until_ms: Option::None,
        status: ClaimStatus::Active,
        contested_by: Option::None,
    }
}

pub open spec fn witness_observed_claim() -> ClaimKernelRecord {
    ClaimKernelRecord {
        claim_id: 3u64,
        authority: MemoryAuthority::Observed,
        valid_from_ms: 200u64,
        valid_until_ms: Option::None,
        status: ClaimStatus::Active,
        contested_by: Option::None,
    }
}

pub open spec fn witness_derived_claim() -> ClaimKernelRecord {
    ClaimKernelRecord {
        claim_id: 4u64,
        authority: MemoryAuthority::Derived,
        valid_from_ms: 250u64,
        valid_until_ms: Option::None,
        status: ClaimStatus::Active,
        contested_by: Option::None,
    }
}

/// Concrete non-vacuity witness discharging every allow and refuse path across
/// authority lattice, admission, synthesis, relabeling, supersession/contestation,
/// forgetting, bi-temporal validity, store version compatibility, and the
/// inductive lower-authority trace theorem.
pub proof fn witness_memory_invariants()
    ensures
        // 1. Authority lattice
        authority_rank_spec(MemoryAuthority::Derived) == 0u8,
        authority_rank_spec(MemoryAuthority::Observed) == 1u8,
        authority_rank_spec(MemoryAuthority::Verified) == 2u8,
        authority_rank_spec(MemoryAuthority::Operator) == 3u8,
        min_authority_spec(MemoryAuthority::Operator, MemoryAuthority::Observed)
            == MemoryAuthority::Observed,
        // 2. Admission allow paths
        admit_claim_spec(ClaimAdmissionRequest {
            claim_id: 1u64,
            requested_authority: MemoryAuthority::Operator,
            valid_from_ms: 100u64,
            operator_direct: true,
            mark_state: MarkState::Pending,
            has_evidence_ref: false,
        }) == Result::<ClaimKernelRecord, MemoryRefusal>::Ok(witness_operator_claim()),
        admit_claim_spec(ClaimAdmissionRequest {
            claim_id: 2u64,
            requested_authority: MemoryAuthority::Verified,
            valid_from_ms: 150u64,
            operator_direct: false,
            mark_state: MarkState::Marked,
            has_evidence_ref: true,
        }) == Result::<ClaimKernelRecord, MemoryRefusal>::Ok(witness_verified_claim()),
        admit_claim_spec(ClaimAdmissionRequest {
            claim_id: 3u64,
            requested_authority: MemoryAuthority::Observed,
            valid_from_ms: 200u64,
            operator_direct: false,
            mark_state: MarkState::Pending,
            has_evidence_ref: true,
        }) == Result::<ClaimKernelRecord, MemoryRefusal>::Ok(witness_observed_claim()),
        admit_claim_spec(ClaimAdmissionRequest {
            claim_id: 4u64,
            requested_authority: MemoryAuthority::Derived,
            valid_from_ms: 250u64,
            operator_direct: false,
            mark_state: MarkState::Pending,
            has_evidence_ref: true,
        }) == Result::<ClaimKernelRecord, MemoryRefusal>::Ok(witness_derived_claim()),
        // 3. Admission refuse paths
        admit_claim_spec(ClaimAdmissionRequest {
            claim_id: 10u64,
            requested_authority: MemoryAuthority::Operator,
            valid_from_ms: 100u64,
            operator_direct: false,
            mark_state: MarkState::Marked,
            has_evidence_ref: true,
        }) == Result::<ClaimKernelRecord, MemoryRefusal>::Err(
            MemoryRefusal::UnauthorizedOperatorMint,
        ),
        admit_claim_spec(ClaimAdmissionRequest {
            claim_id: 11u64,
            requested_authority: MemoryAuthority::Verified,
            valid_from_ms: 100u64,
            operator_direct: true,
            mark_state: MarkState::Pending,
            has_evidence_ref: true,
        }) == Result::<ClaimKernelRecord, MemoryRefusal>::Err(
            MemoryRefusal::UnverifiedMarkRequired,
        ),
        admit_claim_spec(ClaimAdmissionRequest {
            claim_id: 12u64,
            requested_authority: MemoryAuthority::Verified,
            valid_from_ms: 100u64,
            operator_direct: false,
            mark_state: MarkState::Marked,
            has_evidence_ref: false,
        }) == Result::<ClaimKernelRecord, MemoryRefusal>::Err(MemoryRefusal::MissingEvidenceRef),
        admit_claim_spec(ClaimAdmissionRequest {
            claim_id: 13u64,
            requested_authority: MemoryAuthority::Observed,
            valid_from_ms: 100u64,
            operator_direct: false,
            mark_state: MarkState::Pending,
            has_evidence_ref: false,
        }) == Result::<ClaimKernelRecord, MemoryRefusal>::Err(MemoryRefusal::MissingEvidenceRef),
        // 4. Synthesis & relabeling
        synthesized_authority_spec(true, MemoryAuthority::Operator, MemoryAuthority::Operator)
            == MemoryAuthority::Derived,
        synthesized_authority_spec(false, MemoryAuthority::Operator, MemoryAuthority::Verified)
            == MemoryAuthority::Observed,
        synthesized_authority_spec(false, MemoryAuthority::Operator, MemoryAuthority::Derived)
            == MemoryAuthority::Derived,
        check_authority_relabel_spec(
            MemoryAuthority::Operator,
            MemoryAuthority::Observed,
            false,
            MarkState::Pending,
            false,
        ) == Result::<MemoryAuthority, MemoryRefusal>::Ok(MemoryAuthority::Observed),
        check_authority_relabel_spec(
            MemoryAuthority::Observed,
            MemoryAuthority::Verified,
            false,
            MarkState::Marked,
            true,
        ) == Result::<MemoryAuthority, MemoryRefusal>::Ok(MemoryAuthority::Verified),
        check_authority_relabel_spec(
            MemoryAuthority::Derived,
            MemoryAuthority::Observed,
            false,
            MarkState::Pending,
            true,
        ) == Result::<MemoryAuthority, MemoryRefusal>::Err(MemoryRefusal::AuthorityEscalation),
        check_authority_relabel_spec(
            MemoryAuthority::Observed,
            MemoryAuthority::Operator,
            false,
            MarkState::Marked,
            true,
        ) == Result::<MemoryAuthority, MemoryRefusal>::Err(MemoryRefusal::AuthorityEscalation),
        // 5. Supersede / contest allow + refuse paths
        apply_supersede_or_contest_spec(
            witness_operator_claim(),
            witness_operator_claim(),
            300u64,
        ) == Result::<SupersessionOutcome, MemoryRefusal>::Err(MemoryRefusal::SelfSupersession),
        apply_supersede_or_contest_spec(
            ClaimKernelRecord {
                claim_id: 20u64,
                authority: MemoryAuthority::Observed,
                valid_from_ms: 100u64,
                valid_until_ms: Option::Some(150u64),
                status: ClaimStatus::Forgotten { at_ms: 150u64 },
                contested_by: Option::None,
            },
            witness_operator_claim(),
            300u64,
        ) == Result::<SupersessionOutcome, MemoryRefusal>::Err(MemoryRefusal::TargetAlreadyClosed),
        apply_supersede_or_contest_spec(
            witness_observed_claim(),
            ClaimKernelRecord {
                claim_id: 21u64,
                authority: MemoryAuthority::Operator,
                valid_from_ms: 100u64,
                valid_until_ms: Option::None,
                status: ClaimStatus::Contested,
                contested_by: Option::Some(22u64),
            },
            300u64,
        ) == Result::<SupersessionOutcome, MemoryRefusal>::Err(MemoryRefusal::ChallengerNotActive),
        apply_supersede_or_contest_spec(
            witness_observed_claim(),
            witness_operator_claim(),
            150u64,
        ) == Result::<SupersessionOutcome, MemoryRefusal>::Err(
            MemoryRefusal::InvalidTemporalOrder,
        ),
        apply_supersede_or_contest_spec(
            witness_observed_claim(),
            witness_verified_claim(),
            300u64,
        ).is_ok(),
        apply_supersede_or_contest_spec(
            witness_operator_claim(),
            witness_verified_claim(),
            300u64,
        ).is_ok(),
        // 6. Forget allow + refuse paths
        apply_forget_spec(witness_operator_claim(), MemoryAuthority::Verified, 300u64)
            == Result::<ClaimKernelRecord, MemoryRefusal>::Err(
                MemoryRefusal::InsufficientAuthorityForForget,
            ),
        apply_forget_spec(
            ClaimKernelRecord {
                claim_id: 30u64,
                authority: MemoryAuthority::Observed,
                valid_from_ms: 100u64,
                valid_until_ms: Option::Some(150u64),
                status: ClaimStatus::Forgotten { at_ms: 150u64 },
                contested_by: Option::None,
            },
            MemoryAuthority::Operator,
            300u64,
        ) == Result::<ClaimKernelRecord, MemoryRefusal>::Err(MemoryRefusal::TargetAlreadyClosed),
        apply_forget_spec(witness_observed_claim(), MemoryAuthority::Operator, 150u64)
            == Result::<ClaimKernelRecord, MemoryRefusal>::Err(
                MemoryRefusal::InvalidTemporalOrder,
            ),
        apply_forget_spec(witness_observed_claim(), MemoryAuthority::Observed, 300u64).is_ok(),
        // 7. Store version compatibility
        evaluate_store_compat_spec(
            2u32,
            StoreVersionHeader {
                store_version: 2u32,
                min_reader_version: 1u32,
            },
        ) == StoreAccessMode::ReadWrite,
        evaluate_store_compat_spec(
            3u32,
            StoreVersionHeader {
                store_version: 2u32,
                min_reader_version: 1u32,
            },
        ) == (StoreAccessMode::ReadWriteAfterMigrate {
            from_version: 2u32,
            to_version: 3u32,
        }),
        evaluate_store_compat_spec(
            1u32,
            StoreVersionHeader {
                store_version: 3u32,
                min_reader_version: 2u32,
            },
        ) == StoreAccessMode::ReadOnlyLegacyFallback,
        can_mutate_store_spec(StoreAccessMode::ReadWrite),
        can_mutate_store_spec(StoreAccessMode::ReadWriteAfterMigrate {
            from_version: 1u32,
            to_version: 2u32,
        }),
        !can_mutate_store_spec(StoreAccessMode::ReadOnlyLegacyFallback),
{
    lemma_authority_lattice_laws(
        MemoryAuthority::Operator,
        MemoryAuthority::Verified,
        MemoryAuthority::Observed,
    );
    lemma_synthesized_authority_bounds(true, MemoryAuthority::Operator, MemoryAuthority::Verified);
    lemma_synthesized_authority_bounds(false, MemoryAuthority::Operator, MemoryAuthority::Verified);
    lemma_supersede_or_contest_bitemporal(
        witness_observed_claim(),
        witness_verified_claim(),
        300u64,
    );
    lemma_supersede_or_contest_bitemporal(
        witness_operator_claim(),
        witness_verified_claim(),
        300u64,
    );
    let trace = Seq::empty()
        .push(ClaimMutationOp::SupersedeOrContest {
            challenger: witness_verified_claim(),
            at_ms: 300u64,
        })
        .push(ClaimMutationOp::Forget {
            actor: MemoryAuthority::Observed,
            at_ms: 350u64,
        });
    lemma_lower_authority_trace_never_closes_target(witness_operator_claim(), trace);
    assert(claim_is_live_spec(apply_claim_trace_spec(witness_operator_claim(), trace)));
    assert(apply_claim_trace_spec(witness_operator_claim(), trace).valid_until_ms.is_none());
    assert(apply_claim_trace_spec(witness_operator_claim(), trace).authority
        == MemoryAuthority::Operator);
}

} // verus!
