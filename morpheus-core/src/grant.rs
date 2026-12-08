use crate::spec::{Grant, ModelTier};
use vstd::prelude::*;

verus! {

/// The concrete grant policy: pure intersection, narrowing only.
pub struct DefaultGrantPolicy;

/// Executable predicate: the route is at or above the freehand crossover.
fn tier_is_frontier(tier: ModelTier) -> (b: bool)
    ensures
        b <==> (tier == ModelTier::Frontier),
{
    match tier {
        ModelTier::Frontier => true,
        ModelTier::Lower => false,
    }
}

/// Mask subset facts used by the narrowing proof.
proof fn lemma_and_subset(a: u64, b: u64)
    ensures
        (a & b) & a == (a & b),
        (a & b) & b == (a & b),
{
    assert(((a & b) & a) == (a & b)) by (bit_vector);
    assert(((a & b) & b) == (a & b)) by (bit_vector);
}

/// Workspace masks are intersected twice; the result is stable under each input.
proof fn lemma_and_subset_triple(a: u64, b: u64, c: u64)
    ensures
        (((a & b) & c) & a) == ((a & b) & c),
        (((a & b) & c) & b) == ((a & b) & c),
        (((a & b) & c) & c) == ((a & b) & c),
{
    assert((((a & b) & c) & a) == ((a & b) & c)) by (bit_vector);
    assert((((a & b) & c) & b) == ((a & b) & c)) by (bit_vector);
    assert((((a & b) & c) & c) == ((a & b) & c)) by (bit_vector);
}

/// Executable form of the narrowed `allow_freehand` coordinate.
fn freehand_narrowed(parent: bool, child_decl: bool, tier: ModelTier) -> (r: bool)
    ensures
        r <==> (parent && child_decl && tier == ModelTier::Frontier),
{
    parent && child_decl && tier_is_frontier(tier)
}

impl crate::spec::GrantPolicy for DefaultGrantPolicy {
    fn narrow_grant(
        parent: Grant,
        child_decl: Grant,
        tier: ModelTier,
        workspace_mask: u64,
    ) -> (res: Grant) {
        let pt = parent.toolsets;
        let ct = child_decl.toolsets;
        let pp = parent.prompt_sections;
        let cp = child_decl.prompt_sections;
        let pw = parent.workspaces;
        let cw = child_decl.workspaces;
        let t = pt & ct;
        let p = pp & cp;
        let w = (pw & cw) & workspace_mask;
        let f = freehand_narrowed(parent.allow_freehand, child_decl.allow_freehand, tier);
        let mf = if parent.max_fuel <= child_decl.max_fuel {
            parent.max_fuel
        } else {
            child_decl.max_fuel
        };
        let res = Grant {
            toolsets: t,
            prompt_sections: p,
            workspaces: w,
            allow_freehand: f,
            allow_handle_receipts: parent.allow_handle_receipts
                && child_decl.allow_handle_receipts,
            allow_edg: parent.allow_edg && child_decl.allow_edg,
            allow_budget_meter: parent.allow_budget_meter && child_decl.allow_budget_meter,
            policy_epoch: parent.policy_epoch,
            max_fuel: mf,
        };
        // Mask coordinates after intersection are stable under re-intersection
        // with either input: this is exactly what `grant_subset` demands.
        proof {
            lemma_and_subset(parent.toolsets, child_decl.toolsets);
            lemma_and_subset(parent.prompt_sections, child_decl.prompt_sections);
            lemma_and_subset_triple(parent.workspaces, child_decl.workspaces, workspace_mask);
        }
        // The narrowed grant is exactly the frozen formation rule.
        assert(res == crate::spec::narrowed_grant(parent, child_decl, tier, workspace_mask));
        assert(crate::spec::grant_subset(res, parent));
        res
    }

    fn check_grant_subset(child: Grant, parent: Grant) -> (ok: bool) {
        let ok = (child.toolsets & parent.toolsets) == child.toolsets
            && (child.prompt_sections & parent.prompt_sections) == child.prompt_sections
            && (child.workspaces & parent.workspaces) == child.workspaces
            && (!child.allow_freehand || parent.allow_freehand)
            && (!child.allow_handle_receipts || parent.allow_handle_receipts)
            && (!child.allow_edg || parent.allow_edg)
            && (!child.allow_budget_meter || parent.allow_budget_meter)
            && child.policy_epoch == parent.policy_epoch
            && child.max_fuel <= parent.max_fuel;
        assert(ok <==> crate::spec::grant_subset(child, parent));
        ok
    }
}

} // verus!
