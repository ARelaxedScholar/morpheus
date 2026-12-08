use vstd::prelude::*;

verus! {

// ============================================================================
// Morpheus — frozen formal specification (Phase 1A).
//
// This file is the contract surface. It contains only pure Verus spec code:
// no executable implementation, no proof cheats, no opaque or external
// attributes, no unverified escape hatches, no FFI, no macros, no includes,
// no module redirection and no lint escapes.
//
// Domain (docs/contracts-spec.md):
//   - Grant:      what a child may do at the model boundary (narrowing only).
//   - Sight:      what the model saw, and the policy that shaped it.
//   - Mark:       what counts as done (deterministic verifier gated).
//   - Barricade:  structured-artifact-only crossing for barricaded roles.
//
// Every exec-side contract below is stated as a bidirectional (<==>)
// postcondition: the allow path and the refuse path are both pinned down, and
// no input is left without a determinate verdict.
// ============================================================================

// ----------------------------------------------------------------------------
// Closed refusal vocabulary (docs/contracts-spec.md §2.4)
// ----------------------------------------------------------------------------

/// The nine, and only nine, reasons a request or artifact may be refused.
///
/// `MalformedBarricadeArtifact` is the artifact-edge refusal (§3.2); the other
/// eight are model-boundary refusals (§1, §2).
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum RefusalReason {
    /// Requested tier-gated behaviour that the routed model cannot carry.
    BelowTierCrossover,
    /// A requested toolset bit is not granted.
    ToolsetNotGranted,
    /// A requested prompt-section bit is not granted.
    PromptSectionNotGranted,
    /// Receipt elision requested without a bound, verifiable handle.
    UnboundReceipt,
    /// Policy snapshot epoch no longer matches the current epoch.
    StalePolicy,
    /// Harness is not one of the known adapters.
    UnknownHarness,
    /// No fuel remains for another shaped call.
    BudgetExhausted,
    /// Requested axis cannot be enforced on this route, without interception.
    UnsupportedAdapterAxis,
    /// Barricaded role emitted something that is not a valid structured artifact.
    MalformedBarricadeArtifact,
}

// ----------------------------------------------------------------------------
// Domain types
// ----------------------------------------------------------------------------

/// Capability tier of the resolved model route, never guessed (§1 tier gate).
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum ModelTier {
    Lower,
    Frontier,
}

/// How a harness is bound. There are exactly two admissible tiers (§1.1):
/// a deterministic wire overlay, or an official headless/streaming CLI.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum AdapterTier {
    WireOverlay,
    NativeCli,
}

/// `freehand` axis: minimise prompt + tool surface.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum FreehandMode {
    Off,
    On,
}

/// `receipts` axis: return full payload, or a handle plus hash.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum ReceiptsMode {
    Full,
    Handle,
}

/// `edg` axis: guarded reuse / callback omission.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum EdgMode {
    Off,
    GdrCcs,
}

/// `budget_meter` axis: whether remaining budget is exposed to the model.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum BudgetMeterMode {
    Off,
    Visible,
}

/// What the bound adapter can enforce natively, without transport interception.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct AdapterCapabilities {
    pub supports_freehand: bool,
    pub supports_handle_receipts: bool,
    pub supports_edg: bool,
    pub supports_budget_meter: bool,
    pub supports_toolset_restriction: bool,
    pub supports_prompt_section_restriction: bool,
}

/// The policy snapshot applied to one request. Masks name the axes that ship.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct PolicyAxes {
    pub freehand: FreehandMode,
    /// Bitmask over the toolset catalogue.
    pub toolsets: u64,
    /// Bitmask over the system-prompt sections.
    pub prompt_sections: u64,
    pub receipts: ReceiptsMode,
    pub edg: EdgMode,
    pub budget_meter: BudgetMeterMode,
}

/// A child's authority at the model boundary. Formed by intersection only.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct Grant {
    pub toolsets: u64,
    pub prompt_sections: u64,
    pub workspaces: u64,
    pub allow_freehand: bool,
    pub allow_handle_receipts: bool,
    pub allow_edg: bool,
    pub allow_budget_meter: bool,
    pub policy_epoch: u64,
    pub max_fuel: u64,
}

/// One request as it arrives at the seam, before shaping.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct SightRequest {
    pub harness_known: bool,
    pub tier: ModelTier,
    pub adapter_tier: AdapterTier,
    pub policy: PolicyAxes,
    pub policy_epoch: u64,
    pub input_prefix_tokens: u64,
    pub elide_receipt_requested: bool,
    pub receipt_handle_bound: bool,
    pub elidable_tokens: u64,
    pub tool_strip_tokens: u64,
    pub prompt_strip_tokens: u64,
}

/// What shaping actually did to the request, recorded on the sight ledger.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct ShapedMetrics {
    pub output_prefix_tokens: u64,
    /// Fuel after this sighting: one unit is consumed per shaped call.
    pub next_fuel: u64,
    /// Prefix tokens removed by handle-based receipt elision.
    pub elided_tokens: u64,
}

/// The deterministic verdict of the sight gate.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum SightDecision {
    Allowed(ShapedMetrics),
    Refused(RefusalReason),
}

/// Mark state. `Marked` is the only promotable state, and it is absorbing.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum MarkState {
    Pending,
    VerificationFailed,
    Marked,
}

/// Facts a deterministic verifier reports about the produced artifact.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub struct VerifierOutcome {
    pub deterministic: bool,
    pub passed: bool,
    pub artifact_hash_present: bool,
    pub verifier_id_present: bool,
}

/// The barricade verdict at the artifact edge.
#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum BarricadeDecision {
    PassThrough,
    StructuredOnly,
    Refused(RefusalReason),
}

// ----------------------------------------------------------------------------
// Arithmetic helpers (total, saturating: specs are total functions)
// ----------------------------------------------------------------------------

/// Saturating subtraction on unsigned counts and bitmasks.
pub open spec fn sat_sub(a: u64, b: u64) -> u64 {
    if a >= b {
        (a - b) as u64
    } else {
        0u64
    }
}

/// `sat_sub(a, b) <= a`, for every input. Used to bound shaped token counts.
pub proof fn lemma_sat_sub_le(a: u64, b: u64)
    ensures
        sat_sub(a, b) <= a,
{
}

/// `sat_sub` by one is exact subtraction whenever fuel remains.
pub proof fn lemma_sat_sub_one(a: u64)
    requires
        a > 0,
    ensures
        sat_sub(a, 1u64) == (a - 1) as u64,
{
}

// ----------------------------------------------------------------------------
// Grant algebra (docs/contracts-spec.md §2)
// ----------------------------------------------------------------------------

/// `child` never exceeds `parent` in any coordinate authority is measured on:
/// mask subset, boolean narrowing, same policy epoch, no larger fuel ceiling.
pub open spec fn grant_subset(child: Grant, parent: Grant) -> bool {
    (child.toolsets & parent.toolsets) == child.toolsets
        && (child.prompt_sections & parent.prompt_sections) == child.prompt_sections
        && (child.workspaces & parent.workspaces) == child.workspaces
        && (child.allow_freehand ==> parent.allow_freehand)
        && (child.allow_handle_receipts ==> parent.allow_handle_receipts)
        && (child.allow_edg ==> parent.allow_edg)
        && (child.allow_budget_meter ==> parent.allow_budget_meter)
        && child.policy_epoch == parent.policy_epoch
        && child.max_fuel <= parent.max_fuel
}

/// The exact grant formation rule: intersection of parent, declaration, tier
/// policy and workspace policy. Nothing here can widen authority.
///
/// `allow_freehand` additionally requires the resolved route to be above the
/// tier crossover: `freehand: on` is admitted on `Frontier` only.
pub open spec fn narrowed_grant(
    parent: Grant,
    child_decl: Grant,
    tier: ModelTier,
    workspace_mask: u64,
) -> Grant {
    Grant {
        toolsets: parent.toolsets & child_decl.toolsets,
        prompt_sections: parent.prompt_sections & child_decl.prompt_sections,
        workspaces: (parent.workspaces & child_decl.workspaces) & workspace_mask,
        allow_freehand: parent.allow_freehand && child_decl.allow_freehand && (tier == ModelTier::Frontier),
        allow_handle_receipts: parent.allow_handle_receipts && child_decl.allow_handle_receipts,
        allow_edg: parent.allow_edg && child_decl.allow_edg,
        allow_budget_meter: parent.allow_budget_meter && child_decl.allow_budget_meter,
        policy_epoch: parent.policy_epoch,
        max_fuel: if parent.max_fuel <= child_decl.max_fuel {
            parent.max_fuel
        } else {
            child_decl.max_fuel
        },
    }
}

/// Every boolean policy axis the policy requests must be allowed by the grant.
pub open spec fn grant_allows_policy_axes(grant: Grant, policy: PolicyAxes) -> bool {
    (policy.freehand == FreehandMode::On ==> grant.allow_freehand)
        && (policy.receipts == ReceiptsMode::Handle ==> grant.allow_handle_receipts)
        && (policy.edg == EdgMode::GdrCcs ==> grant.allow_edg)
        && (policy.budget_meter == BudgetMeterMode::Visible ==> grant.allow_budget_meter)
}

// ----------------------------------------------------------------------------
// Adapter gate (docs/contracts-spec.md §1.1)
// ----------------------------------------------------------------------------

/// The policy axes the adapter can enforce natively.
pub open spec fn adapter_supports_policy(adapter: AdapterCapabilities, policy: PolicyAxes) -> bool {
    (policy.freehand == FreehandMode::On ==> adapter.supports_freehand)
        && (policy.receipts == ReceiptsMode::Handle ==> adapter.supports_handle_receipts)
        && (policy.edg == EdgMode::GdrCcs ==> adapter.supports_edg)
        && (policy.budget_meter == BudgetMeterMode::Visible ==> adapter.supports_budget_meter)
}

/// Mask-based axes need an official restriction mechanism on the bound adapter.
pub open spec fn adapter_supports_axis_restriction(
    adapter: AdapterCapabilities,
    policy: PolicyAxes,
) -> bool {
    (policy.toolsets != 0u64 ==> adapter.supports_toolset_restriction)
        && (policy.prompt_sections != 0u64 ==> adapter.supports_prompt_section_restriction)
}

/// The whole route (adapter capabilities plus grant) can serve every requested
/// axis natively. If any part says no, the axis is unsupported on this route.
pub open spec fn adapter_axis_available(
    grant: Grant,
    adapter: AdapterCapabilities,
    policy: PolicyAxes,
) -> bool {
    adapter_supports_policy(adapter, policy)
        && adapter_supports_axis_restriction(adapter, policy)
        && grant_allows_policy_axes(grant, policy)
}

// ----------------------------------------------------------------------------
// Sight gate: refusal predicates, in deterministic priority order
// (docs/contracts-spec.md §1, §2.4)
// ----------------------------------------------------------------------------

pub open spec fn refused_unknown_harness(req: SightRequest) -> bool {
    !req.harness_known
}

/// A request is stale when either side of the policy snapshot disagrees with
/// the current epoch: the request's epoch AND the grant's epoch must both be
/// current. A fresh request riding a stale grant is refused here.
pub open spec fn refused_stale_policy(req: SightRequest, grant: Grant, current_epoch: u64) -> bool {
    req.policy_epoch != current_epoch || grant.policy_epoch != current_epoch
}

/// Fuel must both remain and stay inside the grant's own ceiling. A caller
/// that reports more fuel than the grant ever issued is refused as
/// `BudgetExhausted`, never silently clamped.
pub open spec fn refused_budget_exhausted(grant: Grant, remaining_fuel: u64) -> bool {
    remaining_fuel == 0u64 || remaining_fuel > grant.max_fuel
}

/// `freehand: on` on a `Lower`-tier route is the measured-loss crossover refusal.
pub open spec fn refused_below_tier_crossover(req: SightRequest) -> bool {
    req.policy.freehand == FreehandMode::On && req.tier == ModelTier::Lower
}

/// The requested axis cannot be honoured natively on this route: the adapter
/// cannot enforce it, or the grant withholds it. Never silently degraded.
pub open spec fn refused_unsupported_adapter_axis(
    req: SightRequest,
    grant: Grant,
    adapter: AdapterCapabilities,
) -> bool {
    !adapter_axis_available(grant, adapter, req.policy)
}

pub open spec fn refused_toolset_not_granted(req: SightRequest, grant: Grant) -> bool {
    (req.policy.toolsets & grant.toolsets) != req.policy.toolsets
}

pub open spec fn refused_prompt_section_not_granted(req: SightRequest, grant: Grant) -> bool {
    (req.policy.prompt_sections & grant.prompt_sections) != req.policy.prompt_sections
}

/// Receipt elision (or `receipts: handle`) requires a bound handle to name the
/// elided payload, otherwise the ledger row would be unattributable.
pub open spec fn refused_unbound_receipt(req: SightRequest) -> bool {
    (req.elide_receipt_requested || req.policy.receipts == ReceiptsMode::Handle)
        && !req.receipt_handle_bound
}

/// The single deterministic refusal reason for a request, in fixed priority
/// order. Priority is part of the contract: the same request always yields the
/// same reason, so ledger rows are replayable and A/B attributable.
pub open spec fn sight_refusal_reason(
    req: SightRequest,
    grant: Grant,
    adapter: AdapterCapabilities,
    current_epoch: u64,
    remaining_fuel: u64,
) -> Option<RefusalReason> {
    if refused_unknown_harness(req) {
        Option::Some(RefusalReason::UnknownHarness)
    } else if refused_stale_policy(req, grant, current_epoch) {
        Option::Some(RefusalReason::StalePolicy)
    } else if refused_budget_exhausted(grant, remaining_fuel) {
        Option::Some(RefusalReason::BudgetExhausted)
    } else if refused_below_tier_crossover(req) {
        Option::Some(RefusalReason::BelowTierCrossover)
    } else if refused_unsupported_adapter_axis(req, grant, adapter) {
        Option::Some(RefusalReason::UnsupportedAdapterAxis)
    } else if refused_toolset_not_granted(req, grant) {
        Option::Some(RefusalReason::ToolsetNotGranted)
    } else if refused_prompt_section_not_granted(req, grant) {
        Option::Some(RefusalReason::PromptSectionNotGranted)
    } else if refused_unbound_receipt(req) {
        Option::Some(RefusalReason::UnboundReceipt)
    } else {
        Option::None
    }
}

// ----------------------------------------------------------------------------
// Shaping: what the model saw
// ----------------------------------------------------------------------------

/// Tokens actually elided: only an explicit elision request elides anything.
pub open spec fn elided_token_count(req: SightRequest) -> u64 {
    if req.elide_receipt_requested {
        req.elidable_tokens
    } else {
        0u64
    }
}

/// Deterministic shaping arithmetic. Token counts are removed with saturating
/// subtraction, so the shaped prefix can never exceed the input prefix, and
/// exactly one fuel unit is consumed by an allowed sighting.
pub open spec fn compute_shaped_metrics(
    req: SightRequest,
    remaining_fuel: u64,
) -> ShapedMetrics {
    ShapedMetrics {
        output_prefix_tokens: sat_sub(
            sat_sub(
                sat_sub(req.input_prefix_tokens, req.tool_strip_tokens),
                req.prompt_strip_tokens,
            ),
            elided_token_count(req),
        ),
        next_fuel: sat_sub(remaining_fuel, 1u64),
        elided_tokens: elided_token_count(req),
    }
}

/// Shaped prefix never grows, for any request and any fuel level.
pub proof fn lemma_shaped_prefix_never_grows(req: SightRequest, remaining_fuel: u64)
    ensures
        compute_shaped_metrics(req, remaining_fuel).output_prefix_tokens <= req.input_prefix_tokens,
{
    let step1 = sat_sub(req.input_prefix_tokens, req.tool_strip_tokens);
    let step2 = sat_sub(step1, req.prompt_strip_tokens);
    let step3 = sat_sub(step2, elided_token_count(req));
    lemma_sat_sub_le(req.input_prefix_tokens, req.tool_strip_tokens);
    lemma_sat_sub_le(step1, req.prompt_strip_tokens);
    lemma_sat_sub_le(step2, elided_token_count(req));
    assert(step3 <= step2);
    assert(step2 <= step1);
    assert(step1 <= req.input_prefix_tokens);
}

/// The whole sight verdict as a pure function.
pub open spec fn sight_decision(
    req: SightRequest,
    grant: Grant,
    adapter: AdapterCapabilities,
    current_epoch: u64,
    remaining_fuel: u64,
) -> SightDecision {
    match sight_refusal_reason(req, grant, adapter, current_epoch, remaining_fuel) {
        Option::Some(reason) => SightDecision::Refused(reason),
        Option::None => SightDecision::Allowed(compute_shaped_metrics(req, remaining_fuel)),
    }
}

pub open spec fn is_sight_allowed(decision: SightDecision) -> bool {
    match decision {
        SightDecision::Allowed(_) => true,
        SightDecision::Refused(_) => false,
    }
}

pub open spec fn is_sight_refused(decision: SightDecision) -> bool {
    match decision {
        SightDecision::Allowed(_) => false,
        SightDecision::Refused(_) => true,
    }
}

// ----------------------------------------------------------------------------
// Mark gate (docs/contracts-spec.md §3)
// ----------------------------------------------------------------------------

/// A mark requires a deterministic check, a passing verdict, and a fully
/// identified artifact (hash plus verifier id). Model judgement is not a mark.
pub open spec fn verdict_allows_mark(outcome: VerifierOutcome) -> bool {
    outcome.deterministic
        && outcome.passed
        && outcome.artifact_hash_present
        && outcome.verifier_id_present
}

/// State transition: `Marked` and `VerificationFailed` are absorbing; `Pending`
/// moves to `Marked` only on a mark-admitting outcome, else to failure.
pub open spec fn next_mark_state(current: MarkState, outcome: VerifierOutcome) -> MarkState {
    match current {
        MarkState::Pending => {
            if verdict_allows_mark(outcome) {
                MarkState::Marked
            } else {
                MarkState::VerificationFailed
            }
        },
        MarkState::VerificationFailed => MarkState::VerificationFailed,
        MarkState::Marked => MarkState::Marked,
    }
}

/// Promotion follows the mark, not the narrative.
pub open spec fn mark_promotable(state: MarkState) -> bool {
    match state {
        MarkState::Pending => false,
        MarkState::VerificationFailed => false,
        MarkState::Marked => true,
    }
}

// ----------------------------------------------------------------------------
// Artifact barricade (docs/contracts-spec.md §3.2)
// ----------------------------------------------------------------------------

/// With the barricade on, only a schema-valid, prose-free structured artifact
/// may cross; anything else is refused at the artifact edge.
pub open spec fn barricade_decision(
    barricade_enabled: bool,
    schema_valid: bool,
    has_raw_prose: bool,
) -> BarricadeDecision {
    if !barricade_enabled {
        BarricadeDecision::PassThrough
    } else if schema_valid && !has_raw_prose {
        BarricadeDecision::StructuredOnly
    } else {
        BarricadeDecision::Refused(RefusalReason::MalformedBarricadeArtifact)
    }
}

pub open spec fn is_barricade_refused(decision: BarricadeDecision) -> bool {
    match decision {
        BarricadeDecision::PassThrough => false,
        BarricadeDecision::StructuredOnly => false,
        BarricadeDecision::Refused(_) => true,
    }
}

// ============================================================================
// Exec contracts (frozen trait surface)
// ============================================================================

/// Grant formation and subset checking.
pub trait GrantPolicy {
    /// Intersect parent, declaration, tier policy and workspace policy.
    /// Narrowing only: no input can widen authority.
    fn narrow_grant(
        parent: Grant,
        child_decl: Grant,
        tier: ModelTier,
        workspace_mask: u64,
    ) -> (res: Grant)
        ensures
            res == narrowed_grant(parent, child_decl, tier, workspace_mask),
            grant_subset(res, parent),
            (res.toolsets & child_decl.toolsets) == res.toolsets,
            (res.prompt_sections & child_decl.prompt_sections) == res.prompt_sections,
            (res.workspaces & workspace_mask) == res.workspaces,
            // Bidirectional: each boolean axis is allowed iff both inputs allow
            // it (and, for freehand, iff the tier is above the crossover).
            res.allow_freehand <==> (parent.allow_freehand && child_decl.allow_freehand
                && tier == ModelTier::Frontier),
            res.allow_handle_receipts <==> (parent.allow_handle_receipts
                && child_decl.allow_handle_receipts),
            res.allow_edg <==> (parent.allow_edg && child_decl.allow_edg),
            res.allow_budget_meter <==> (parent.allow_budget_meter && child_decl.allow_budget_meter),
            // Epoch never advanced, fuel ceiling never raised.
            res.policy_epoch == parent.policy_epoch,
            res.max_fuel <= parent.max_fuel,
            res.max_fuel <= child_decl.max_fuel;

    /// True exactly when `child` is a subset of `parent` in every coordinate.
    fn check_grant_subset(child: Grant, parent: Grant) -> (ok: bool)
        ensures
            ok <==> grant_subset(child, parent);
}

/// The sight gate: shape or refuse, deterministically.
pub trait SightPolicy {
    fn evaluate_sight(
        req: SightRequest,
        grant: Grant,
        adapter: AdapterCapabilities,
        current_epoch: u64,
        remaining_fuel: u64,
    ) -> (res: SightDecision)
        ensures
            // The verdict is exactly the pure function of the inputs.
            res == sight_decision(req, grant, adapter, current_epoch, remaining_fuel),
            // Bidirectional: allowed iff there is no refusal reason, and
            // refused iff there is one.
            is_sight_allowed(res) <==> (sight_refusal_reason(
                req,
                grant,
                adapter,
                current_epoch,
                remaining_fuel,
            ) == Option::None),
            is_sight_refused(res) <==> (sight_refusal_reason(
                req,
                grant,
                adapter,
                current_epoch,
                remaining_fuel,
            ) != Option::None),
            // Allowed path: exactly the shaped metrics, no other payload.
            is_sight_allowed(res) ==> res == SightDecision::Allowed(compute_shaped_metrics(
                req,
                remaining_fuel,
            )),
            // Refused path: exactly the first applicable reason.
            is_sight_refused(res) ==> match sight_refusal_reason(
                req,
                grant,
                adapter,
                current_epoch,
                remaining_fuel,
            ) {
                Option::Some(reason) => res == SightDecision::Refused(reason),
                Option::None => false,
            },
            // An allowed request is always inside every grant coordinate.
            is_sight_allowed(res) ==> grant_allows_policy_axes(grant, req.policy),
            // Allowed means both epochs are current and fuel is inside the
            // grant's own ceiling, not merely nonzero.
            is_sight_allowed(res) ==> (grant.policy_epoch == current_epoch
                && req.policy_epoch == current_epoch
                && remaining_fuel > 0
                && remaining_fuel <= grant.max_fuel),
            is_sight_allowed(res) ==> (req.policy.toolsets & grant.toolsets) == req.policy.toolsets,
            is_sight_allowed(res) ==> (req.policy.prompt_sections & grant.prompt_sections)
                == req.policy.prompt_sections,
            is_sight_allowed(res) ==> (req.elide_receipt_requested ==> req.receipt_handle_bound),
            // Shaping never grows the prefix and consumes exactly one fuel unit.
            is_sight_allowed(res) ==> compute_shaped_metrics(req, remaining_fuel).output_prefix_tokens
                <= req.input_prefix_tokens,
            is_sight_allowed(res) ==> compute_shaped_metrics(req, remaining_fuel).next_fuel
                == sat_sub(remaining_fuel, 1u64),
            (is_sight_allowed(res) && remaining_fuel > 0) ==> compute_shaped_metrics(
                req,
                remaining_fuel,
            ).next_fuel == (remaining_fuel - 1) as u64;
}

/// The mark gate: a mark is recorded only after a deterministic check passes.
pub trait MarkPolicy {
    fn evaluate_mark(current: MarkState, outcome: VerifierOutcome) -> (next: MarkState)
        ensures
            next == next_mark_state(current, outcome),
            // Bidirectional: Marked iff it already was, or a pending attempt
            // just earned a mark. Refusal is the complement.
            (next == MarkState::Marked) <==> (current == MarkState::Marked || (current
                == MarkState::Pending && verdict_allows_mark(outcome))),
            (next == MarkState::VerificationFailed) <==> (current == MarkState::VerificationFailed
                || (current == MarkState::Pending && !verdict_allows_mark(outcome))),
            // No failed attempt ever becomes a mark.
            (next == MarkState::Marked) ==> current == MarkState::Marked || verdict_allows_mark(
                outcome,
            );

    /// True exactly for `Marked`: promotion follows the mark.
    fn can_promote(state: MarkState) -> (ok: bool)
        ensures
            ok <==> mark_promotable(state),
            ok <==> (state == MarkState::Marked);
}

/// The artifact barricade at the artifact edge.
pub trait BarricadePolicy {
    fn evaluate_barricade(
        barricade_enabled: bool,
        schema_valid: bool,
        has_raw_prose: bool,
    ) -> (res: BarricadeDecision)
        ensures
            res == barricade_decision(barricade_enabled, schema_valid, has_raw_prose),
            // Bidirectional: pass-through iff disabled; structured-only iff
            // enabled with a valid, prose-free artifact; refused otherwise.
            (res == BarricadeDecision::PassThrough) <==> !barricade_enabled,
            (res == BarricadeDecision::StructuredOnly) <==> (barricade_enabled && schema_valid
                && !has_raw_prose),
            is_barricade_refused(res) <==> (barricade_enabled && (!schema_valid || has_raw_prose)),
            // The only refusal reason at this edge is the barricade reason.
            is_barricade_refused(res) ==> res == BarricadeDecision::Refused(
                RefusalReason::MalformedBarricadeArtifact,
            );
}

// ============================================================================
// Non-vacuity witnesses
//
// Each witness discharges concrete instances of both the allow and the refuse
// path, so none of the contracts above is vacuously satisfied. These are pure
// proofs over the spec functions; they add no executable surface.
// ============================================================================

/// Concrete parent grant used by the Grant witnesses.
pub open spec fn witness_parent_grant() -> Grant {
    Grant {
        toolsets: 0b0111u64,
        prompt_sections: 0b0011u64,
        workspaces: 0b0011u64,
        allow_freehand: true,
        allow_handle_receipts: true,
        allow_edg: true,
        allow_budget_meter: true,
        policy_epoch: 7u64,
        max_fuel: 100u64,
    }
}

/// Concrete child declaration used by the Grant witnesses.
pub open spec fn witness_child_grant() -> Grant {
    Grant {
        toolsets: 0b0101u64,
        prompt_sections: 0b0001u64,
        workspaces: 0b0001u64,
        allow_freehand: true,
        allow_handle_receipts: true,
        allow_edg: false,
        allow_budget_meter: true,
        policy_epoch: 7u64,
        max_fuel: 50u64,
    }
}

/// A declaration that overreaches its parent (adds a toolset bit, a workspace
/// bit, and an axis the parent does not allow).
pub open spec fn witness_overreaching_grant() -> Grant {
    Grant {
        toolsets: 0b1000u64,
        prompt_sections: 0b0100u64,
        workspaces: 0b0100u64,
        allow_freehand: false,
        allow_handle_receipts: false,
        allow_edg: true,
        allow_budget_meter: false,
        policy_epoch: 8u64,
        max_fuel: 100u64,
    }
}

/// Grant non-vacuity: narrowing holds for the admissible declaration, fails for
/// the overreaching one, and grant subsetting is reflexive.
pub proof fn witness_grant_both_paths()
    ensures
        grant_subset(witness_child_grant(), witness_parent_grant()),
        !grant_subset(witness_overreaching_grant(), witness_parent_grant()),
        // Narrowing under a Lower tier never admits freehand.
        !narrowed_grant(
            witness_parent_grant(),
            witness_child_grant(),
            ModelTier::Lower,
            0b0001u64,
        ).allow_freehand,
        // Narrowing under a Frontier tier admits freehand exactly when the
        // declaration does, and never widens the masks.
        narrowed_grant(
            witness_parent_grant(),
            witness_child_grant(),
            ModelTier::Frontier,
            0b0001u64,
        ).allow_freehand,
        grant_subset(
            narrowed_grant(
                witness_parent_grant(),
                witness_child_grant(),
                ModelTier::Frontier,
                0b0001u64,
            ),
            witness_parent_grant(),
        ),
        // Policy axes: satisfied by the parent, refused by a grant that withholds.
        grant_allows_policy_axes(witness_parent_grant(), witness_policy()),
        !grant_allows_policy_axes(witness_overreaching_grant(), witness_policy()),
        grant_subset(witness_parent_grant(), witness_parent_grant()),
{
    assert((0b0101u64 & 0b0111u64) == 0b0101u64) by (bit_vector);
    assert((0b0001u64 & 0b0011u64) == 0b0001u64) by (bit_vector);
    assert((0b1000u64 & 0b0111u64) != 0b1000u64) by (bit_vector);
    assert((0b0100u64 & 0b0011u64) != 0b0100u64) by (bit_vector);
    assert((0b0111u64 & 0b0111u64) == 0b0111u64) by (bit_vector);
    assert((0b0011u64 & 0b0011u64) == 0b0011u64) by (bit_vector);
    // Composed workspace masks of `narrowed_grant`: ((0b0011 & 0b0001) & 0b0001).
    assert(((0b0011u64 & 0b0001u64) & 0b0001u64) == 0b0001u64) by (bit_vector);
    assert((0b0001u64 & 0b0011u64) == 0b0001u64) by (bit_vector);
    // And against the child declaration (narrowed.grant & declaration).
    assert((0b0101u64 & 0b0101u64) == 0b0101u64) by (bit_vector);
    // `grant_subset(narrowed, parent)` needs the exact mask shapes after the
    // narrowing intersection is unfolded.
    assert(((0b0111u64 & 0b0101u64) & 0b0111u64) == (0b0111u64 & 0b0101u64)) by (bit_vector);
    assert(((0b0011u64 & 0b0001u64) & 0b0011u64) == (0b0011u64 & 0b0001u64)) by (bit_vector);
    assert((((0b0011u64 & 0b0001u64) & 0b0001u64) & 0b0011u64) == ((0b0011u64
        & 0b0001u64) & 0b0001u64)) by (bit_vector);
}

/// Policy snapshot used by the Sight witnesses: every gate is satisfiable.
pub open spec fn witness_policy() -> PolicyAxes {
    PolicyAxes {
        freehand: FreehandMode::On,
        toolsets: 0b0001u64,
        prompt_sections: 0b0001u64,
        receipts: ReceiptsMode::Full,
        edg: EdgMode::Off,
        budget_meter: BudgetMeterMode::Visible,
    }
}

/// An adapter that can enforce every axis requested by `witness_policy()`.
pub open spec fn witness_full_adapter() -> AdapterCapabilities {
    AdapterCapabilities {
        supports_freehand: true,
        supports_handle_receipts: true,
        supports_edg: true,
        supports_budget_meter: true,
        supports_toolset_restriction: true,
        supports_prompt_section_restriction: true,
    }
}

/// A native-CLI adapter that can enforce only documented tool restriction.
pub open spec fn witness_limited_adapter() -> AdapterCapabilities {
    AdapterCapabilities {
        supports_freehand: false,
        supports_handle_receipts: false,
        supports_edg: false,
        supports_budget_meter: false,
        supports_toolset_restriction: true,
        supports_prompt_section_restriction: true,
    }
}

/// A grant that admits every axis of `witness_policy()`.
pub open spec fn witness_sight_grant() -> Grant {
    Grant {
        toolsets: 0b0011u64,
        prompt_sections: 0b0011u64,
        workspaces: 0b0001u64,
        allow_freehand: true,
        allow_handle_receipts: true,
        allow_edg: false,
        allow_budget_meter: true,
        policy_epoch: 3u64,
        max_fuel: 10u64,
    }
}

/// A grant whose policy epoch has gone stale while the request epoch is fresh.
pub open spec fn witness_stale_grant() -> Grant {
    Grant {
        toolsets: 0b0011u64,
        prompt_sections: 0b0011u64,
        workspaces: 0b0001u64,
        allow_freehand: true,
        allow_handle_receipts: true,
        allow_edg: false,
        allow_budget_meter: true,
        policy_epoch: 2u64,
        max_fuel: 10u64,
    }
}

/// A request with every gate satisfied: known harness, current epoch, fuel
/// remaining, frontier tier, fully capable adapter, in-grant policy masks.
pub open spec fn witness_allowed_request() -> SightRequest {
    SightRequest {
        harness_known: true,
        tier: ModelTier::Frontier,
        adapter_tier: AdapterTier::WireOverlay,
        policy: witness_policy(),
        policy_epoch: 3u64,
        input_prefix_tokens: 100u64,
        elide_receipt_requested: false,
        receipt_handle_bound: true,
        elidable_tokens: 5u64,
        tool_strip_tokens: 10u64,
        prompt_strip_tokens: 20u64,
    }
}

/// Sight non-vacuity: the allow path is satisfiable and produces exactly the
/// shaped arithmetic; each refusal predicate is satisfiable and is reported in
/// the documented priority order.
pub proof fn witness_sight_both_paths()
    ensures
        // Allow path: no reason, exact metrics, bounded prefix, one fuel burnt.
        sight_refusal_reason(
            witness_allowed_request(),
            witness_sight_grant(),
            witness_full_adapter(),
            3u64,
            5u64,
        ) == Option::None,
        sight_decision(
            witness_allowed_request(),
            witness_sight_grant(),
            witness_full_adapter(),
            3u64,
            5u64,
        ) == SightDecision::Allowed(ShapedMetrics {
            output_prefix_tokens: 70u64,
            next_fuel: 4u64,
            elided_tokens: 0u64,
        }),
        is_sight_allowed(sight_decision(
            witness_allowed_request(),
            witness_sight_grant(),
            witness_full_adapter(),
            3u64,
            5u64,
        )),
        compute_shaped_metrics(witness_allowed_request(), 5u64).next_fuel == 4u64,
        // Refuse path: unknown harness outranks everything else.
        sight_refusal_reason(
            witness_unknown_harness_request(),
            witness_sight_grant(),
            witness_full_adapter(),
            3u64,
            5u64,
        ) == Option::Some(RefusalReason::UnknownHarness),
        // Refuse path: stale policy.
        sight_refusal_reason(
            witness_allowed_request(),
            witness_sight_grant(),
            witness_full_adapter(),
            4u64,
            5u64,
        ) == Option::Some(RefusalReason::StalePolicy),
        // Refuse path: stale grant epoch, even though the request epoch is
        // fresh (the request says 3, the grant says 2, current is 3).
        sight_refusal_reason(
            witness_allowed_request(),
            witness_stale_grant(),
            witness_full_adapter(),
            3u64,
            5u64,
        ) == Option::Some(RefusalReason::StalePolicy),
        sight_decision(
            witness_allowed_request(),
            witness_stale_grant(),
            witness_full_adapter(),
            3u64,
            5u64,
        ) == SightDecision::Refused(RefusalReason::StalePolicy),
        // Refuse path: budget exhausted.
        sight_refusal_reason(
            witness_allowed_request(),
            witness_sight_grant(),
            witness_full_adapter(),
            3u64,
            0u64,
        ) == Option::Some(RefusalReason::BudgetExhausted),
        // Refuse path: reported fuel exceeds the grant's own ceiling (11 > 10).
        sight_refusal_reason(
            witness_allowed_request(),
            witness_sight_grant(),
            witness_full_adapter(),
            3u64,
            11u64,
        ) == Option::Some(RefusalReason::BudgetExhausted),
        sight_decision(
            witness_allowed_request(),
            witness_sight_grant(),
            witness_full_adapter(),
            3u64,
            11u64,
        ) == SightDecision::Refused(RefusalReason::BudgetExhausted),
        // Refuse path: lower tier requested freehand.
        sight_refusal_reason(
            witness_lower_tier_request(),
            witness_sight_grant(),
            witness_full_adapter(),
            3u64,
            5u64,
        ) == Option::Some(RefusalReason::BelowTierCrossover),
        // The refused path is an actual refused verdict, not just a reason.
        sight_decision(
            witness_lower_tier_request(),
            witness_sight_grant(),
            witness_full_adapter(),
            3u64,
            5u64,
        ) == SightDecision::Refused(RefusalReason::BelowTierCrossover),
        is_sight_refused(sight_decision(
            witness_lower_tier_request(),
            witness_sight_grant(),
            witness_full_adapter(),
            3u64,
            5u64,
        )),
        // Refuse path: adapter cannot enforce the requested axis.
        sight_refusal_reason(
            witness_allowed_request(),
            witness_sight_grant(),
            witness_limited_adapter(),
            3u64,
            5u64,
        ) == Option::Some(RefusalReason::UnsupportedAdapterAxis),
        // Refuse path: toolset bit outside the grant.
        sight_refusal_reason(
            witness_wider_toolset_request(),
            witness_sight_grant(),
            witness_full_adapter(),
            3u64,
            5u64,
        ) == Option::Some(RefusalReason::ToolsetNotGranted),
        // Refuse path: prompt-section bit outside the grant.
        sight_refusal_reason(
            witness_wider_prompt_request(),
            witness_sight_grant(),
            witness_full_adapter(),
            3u64,
            5u64,
        ) == Option::Some(RefusalReason::PromptSectionNotGranted),
        // Refuse path: elision requested without a bound handle.
        sight_refusal_reason(
            witness_unbound_receipt_request(),
            witness_sight_grant(),
            witness_full_adapter(),
            3u64,
            5u64,
        ) == Option::Some(RefusalReason::UnboundReceipt),
        // Priority is part of the contract: unknown harness beats stale policy.
        sight_refusal_reason(
            witness_unknown_harness_request(),
            witness_sight_grant(),
            witness_full_adapter(),
            4u64,
            0u64,
        ) == Option::Some(RefusalReason::UnknownHarness),
{
    // The concrete mask facts behind the allow path (0b01 subset of 0b11).
    assert((0b0001u64 & 0b0011u64) == 0b0001u64) by (bit_vector);
    // The concrete mask facts behind the toolset/prompt refusals.
    assert((0b0100u64 & 0b0011u64) != 0b0100u64) by (bit_vector);
    lemma_shaped_prefix_never_grows(witness_allowed_request(), 5u64);
}

pub open spec fn witness_unknown_harness_request() -> SightRequest {
    SightRequest {
        harness_known: false,
        tier: ModelTier::Frontier,
        adapter_tier: AdapterTier::NativeCli,
        policy: witness_policy(),
        policy_epoch: 3u64,
        input_prefix_tokens: 100u64,
        elide_receipt_requested: false,
        receipt_handle_bound: true,
        elidable_tokens: 5u64,
        tool_strip_tokens: 10u64,
        prompt_strip_tokens: 20u64,
    }
}

pub open spec fn witness_lower_tier_request() -> SightRequest {
    SightRequest {
        harness_known: true,
        tier: ModelTier::Lower,
        adapter_tier: AdapterTier::WireOverlay,
        policy: witness_policy(),
        policy_epoch: 3u64,
        input_prefix_tokens: 100u64,
        elide_receipt_requested: false,
        receipt_handle_bound: true,
        elidable_tokens: 5u64,
        tool_strip_tokens: 10u64,
        prompt_strip_tokens: 20u64,
    }
}

/// Requests a toolset bit (0b0010) the witness grant (0b0011) does not hold.
/// `witness_sight_grant` holds 0b0011, so use a policy mask of 0b0100 instead.
pub open spec fn witness_wider_toolset_request() -> SightRequest {
    SightRequest {
        harness_known: true,
        tier: ModelTier::Frontier,
        adapter_tier: AdapterTier::WireOverlay,
        policy: PolicyAxes {
            freehand: FreehandMode::On,
            toolsets: 0b0100u64,
            prompt_sections: 0b0001u64,
            receipts: ReceiptsMode::Full,
            edg: EdgMode::Off,
            budget_meter: BudgetMeterMode::Visible,
        },
        policy_epoch: 3u64,
        input_prefix_tokens: 100u64,
        elide_receipt_requested: false,
        receipt_handle_bound: true,
        elidable_tokens: 5u64,
        tool_strip_tokens: 10u64,
        prompt_strip_tokens: 20u64,
    }
}

/// Requests a prompt-section bit (0b0100) the witness grant (0b0011) lacks.
pub open spec fn witness_wider_prompt_request() -> SightRequest {
    SightRequest {
        harness_known: true,
        tier: ModelTier::Frontier,
        adapter_tier: AdapterTier::WireOverlay,
        policy: PolicyAxes {
            freehand: FreehandMode::On,
            toolsets: 0b0001u64,
            prompt_sections: 0b0100u64,
            receipts: ReceiptsMode::Full,
            edg: EdgMode::Off,
            budget_meter: BudgetMeterMode::Visible,
        },
        policy_epoch: 3u64,
        input_prefix_tokens: 100u64,
        elide_receipt_requested: false,
        receipt_handle_bound: true,
        elidable_tokens: 5u64,
        tool_strip_tokens: 10u64,
        prompt_strip_tokens: 20u64,
    }
}

/// Asks for elision without a bound handle.
pub open spec fn witness_unbound_receipt_request() -> SightRequest {
    SightRequest {
        harness_known: true,
        tier: ModelTier::Frontier,
        adapter_tier: AdapterTier::WireOverlay,
        policy: witness_policy(),
        policy_epoch: 3u64,
        input_prefix_tokens: 100u64,
        elide_receipt_requested: true,
        receipt_handle_bound: false,
        elidable_tokens: 5u64,
        tool_strip_tokens: 10u64,
        prompt_strip_tokens: 20u64,
    }
}

/// Mark non-vacuity: a good outcome marks a pending attempt; a bad outcome
/// fails it; both terminal states are absorbing; promotion tracks `Marked`.
pub proof fn witness_mark_both_paths()
    ensures
        verdict_allows_mark(witness_good_outcome()),
        !verdict_allows_mark(witness_bad_outcome()),
        next_mark_state(MarkState::Pending, witness_good_outcome()) == MarkState::Marked,
        next_mark_state(MarkState::Pending, witness_bad_outcome()) == MarkState::VerificationFailed,
        // No failed verdict ever becomes a mark.
        next_mark_state(MarkState::VerificationFailed, witness_good_outcome())
            == MarkState::VerificationFailed,
        // A mark is absorbing: re-evaluation never revokes it.
        next_mark_state(MarkState::Marked, witness_bad_outcome()) == MarkState::Marked,
        // Promotion is exactly the marked state.
        mark_promotable(MarkState::Marked),
        !mark_promotable(MarkState::Pending),
        !mark_promotable(MarkState::VerificationFailed),
{
}

pub open spec fn witness_good_outcome() -> VerifierOutcome {
    VerifierOutcome {
        deterministic: true,
        passed: true,
        artifact_hash_present: true,
        verifier_id_present: true,
    }
}

pub open spec fn witness_bad_outcome() -> VerifierOutcome {
    VerifierOutcome {
        deterministic: true,
        passed: false,
        artifact_hash_present: true,
        verifier_id_present: true,
    }
}

/// Barricade non-vacuity: all three verdicts are reachable, and the only
/// refusal at the artifact edge is `MalformedBarricadeArtifact`.
pub proof fn witness_barricade_all_paths()
    ensures
        barricade_decision(true, true, false) == BarricadeDecision::StructuredOnly,
        barricade_decision(true, false, false) == BarricadeDecision::Refused(
            RefusalReason::MalformedBarricadeArtifact,
        ),
        barricade_decision(true, true, true) == BarricadeDecision::Refused(
            RefusalReason::MalformedBarricadeArtifact,
        ),
        barricade_decision(false, false, true) == BarricadeDecision::PassThrough,
        !is_barricade_refused(barricade_decision(true, true, false)),
        !is_barricade_refused(barricade_decision(false, false, true)),
        is_barricade_refused(barricade_decision(true, false, false)),
{
}

} // verus!
