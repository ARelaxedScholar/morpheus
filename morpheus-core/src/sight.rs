use crate::spec::{
    AdapterCapabilities, BudgetMeterMode, EdgMode, FreehandMode, Grant, ModelTier, PolicyAxes,
    ReceiptsMode, RefusalReason, ShapedMetrics, SightDecision, SightRequest,
};
use vstd::prelude::*;

verus! {

/// The concrete sight policy: deterministic shape-or-refuse, fixed priority.
pub struct DefaultSightPolicy;

/// Executable saturating subtraction, total on all inputs.
fn sat_sub_exec(a: u64, b: u64) -> (r: u64)
    ensures
        r == crate::spec::sat_sub(a, b),
{
    if a >= b {
        a - b
    } else {
        0u64
    }
}

/// Tokens elided by a sighting: only an explicit elision request elides.
fn elided_token_count_exec(req: SightRequest) -> (n: u64)
    ensures
        n == crate::spec::elided_token_count(req),
{
    if req.elide_receipt_requested {
        req.elidable_tokens
    } else {
        0u64
    }
}

/// Executable shaping arithmetic, matching the frozen pure function.
fn compute_shaped_metrics_exec(req: SightRequest, remaining_fuel: u64) -> (m: ShapedMetrics)
    ensures
        m == crate::spec::compute_shaped_metrics(req, remaining_fuel),
{
    let elided = elided_token_count_exec(req);
    let step1 = sat_sub_exec(req.input_prefix_tokens, req.tool_strip_tokens);
    let step2 = sat_sub_exec(step1, req.prompt_strip_tokens);
    let step3 = sat_sub_exec(step2, elided);
    ShapedMetrics {
        output_prefix_tokens: step3,
        next_fuel: sat_sub_exec(remaining_fuel, 1u64),
        elided_tokens: elided,
    }
}

/// Executable predicate: the policy requests the freehand axis.
fn freehand_on(mode: FreehandMode) -> (b: bool)
    ensures
        b <==> (mode == FreehandMode::On),
{
    match mode {
        FreehandMode::On => true,
        FreehandMode::Off => false,
    }
}

/// Executable predicate: the policy requests handle receipts.
fn receipts_handle(mode: ReceiptsMode) -> (b: bool)
    ensures
        b <==> (mode == ReceiptsMode::Handle),
{
    match mode {
        ReceiptsMode::Handle => true,
        ReceiptsMode::Full => false,
    }
}

/// Executable predicate: the policy requests guarded reuse.
fn edg_gdr_ccs(mode: EdgMode) -> (b: bool)
    ensures
        b <==> (mode == EdgMode::GdrCcs),
{
    match mode {
        EdgMode::GdrCcs => true,
        EdgMode::Off => false,
    }
}

/// Executable predicate: the policy requests the budget meter.
fn budget_meter_visible(mode: BudgetMeterMode) -> (b: bool)
    ensures
        b <==> (mode == BudgetMeterMode::Visible),
{
    match mode {
        BudgetMeterMode::Visible => true,
        BudgetMeterMode::Off => false,
    }
}

/// Executable predicate: the route sits below the freehand crossover.
fn tier_is_lower(tier: ModelTier) -> (b: bool)
    ensures
        b <==> (tier == ModelTier::Lower),
{
    match tier {
        ModelTier::Lower => true,
        ModelTier::Frontier => false,
    }
}

/// Whether the adapter can natively enforce every requested policy axis.
fn adapter_supports_policy_exec(adapter: AdapterCapabilities, policy: PolicyAxes) -> (ok: bool)
    ensures
        ok <==> crate::spec::adapter_supports_policy(adapter, policy),
{
    let fh = freehand_on(policy.freehand);
    let rh = receipts_handle(policy.receipts);
    let eg = edg_gdr_ccs(policy.edg);
    let bm = budget_meter_visible(policy.budget_meter);
    (if fh {
        adapter.supports_freehand
    } else {
        true
    }) && (if rh {
        adapter.supports_handle_receipts
    } else {
        true
    }) && (if eg { adapter.supports_edg } else { true }) && (if bm {
        adapter.supports_budget_meter
    } else {
        true
    })
}

/// Whether the adapter has an official restriction mechanism for mask axes.
fn adapter_supports_axis_restriction_exec(
    adapter: AdapterCapabilities,
    policy: PolicyAxes,
) -> (ok: bool)
    ensures
        ok <==> crate::spec::adapter_supports_axis_restriction(adapter, policy),
{
    (policy.toolsets == 0u64 || adapter.supports_toolset_restriction)
        && (policy.prompt_sections == 0u64 || adapter.supports_prompt_section_restriction)
}

/// Whether the grant admits every boolean policy axis the policy requests.
fn grant_allows_policy_axes_exec(grant: Grant, policy: PolicyAxes) -> (ok: bool)
    ensures
        ok <==> crate::spec::grant_allows_policy_axes(grant, policy),
{
    let fh = freehand_on(policy.freehand);
    let rh = receipts_handle(policy.receipts);
    let eg = edg_gdr_ccs(policy.edg);
    let bm = budget_meter_visible(policy.budget_meter);
    (if fh { grant.allow_freehand } else { true }) && (if rh {
        grant.allow_handle_receipts
    } else {
        true
    }) && (if eg { grant.allow_edg } else { true }) && (if bm {
        grant.allow_budget_meter
    } else {
        true
    })
}

/// Whether the whole route (adapter plus grant) can serve every requested axis.
fn adapter_axis_available_exec(
    grant: Grant,
    adapter: AdapterCapabilities,
    policy: PolicyAxes,
) -> (ok: bool)
    ensures
        ok <==> crate::spec::adapter_axis_available(grant, adapter, policy),
{
    adapter_supports_policy_exec(adapter, policy)
        && adapter_supports_axis_restriction_exec(adapter, policy)
        && grant_allows_policy_axes_exec(grant, policy)
}

impl crate::spec::SightPolicy for DefaultSightPolicy {
    fn evaluate_sight(
        req: SightRequest,
        grant: Grant,
        adapter: AdapterCapabilities,
        current_epoch: u64,
        remaining_fuel: u64,
    ) -> (res: SightDecision) {
        proof {
            crate::spec::lemma_shaped_prefix_never_grows(req, remaining_fuel);
            if remaining_fuel > 0 {
                crate::spec::lemma_sat_sub_one(remaining_fuel);
            }
        }
        // Lazy, priority-ordered gate: each predicate is evaluated only after
        // every higher-priority gate has passed. Metrics are computed only on
        // the allow path.
        if !req.harness_known {
            SightDecision::Refused(RefusalReason::UnknownHarness)
        } else if req.policy_epoch != current_epoch || grant.policy_epoch != current_epoch {
            SightDecision::Refused(RefusalReason::StalePolicy)
        } else if remaining_fuel == 0u64 || remaining_fuel > grant.max_fuel {
            SightDecision::Refused(RefusalReason::BudgetExhausted)
        } else if freehand_on(req.policy.freehand) && tier_is_lower(req.tier) {
            SightDecision::Refused(RefusalReason::BelowTierCrossover)
        } else if !adapter_axis_available_exec(grant, adapter, req.policy) {
            SightDecision::Refused(RefusalReason::UnsupportedAdapterAxis)
        } else if (req.policy.toolsets & grant.toolsets) != req.policy.toolsets {
            SightDecision::Refused(RefusalReason::ToolsetNotGranted)
        } else if (req.policy.prompt_sections & grant.prompt_sections)
            != req.policy.prompt_sections
        {
            SightDecision::Refused(RefusalReason::PromptSectionNotGranted)
        } else if (req.elide_receipt_requested || receipts_handle(req.policy.receipts))
            && !req.receipt_handle_bound
        {
            SightDecision::Refused(RefusalReason::UnboundReceipt)
        } else {
            SightDecision::Allowed(compute_shaped_metrics_exec(req, remaining_fuel))
        }
    }
}

} // verus!
