use crate::spec::{BarricadeDecision, RefusalReason};
use vstd::prelude::*;

verus! {

/// The concrete artifact barricade: structured artifacts only when enabled.
pub struct DefaultBarricadePolicy;

impl crate::spec::BarricadePolicy for DefaultBarricadePolicy {
    fn evaluate_barricade(
        barricade_enabled: bool,
        schema_valid: bool,
        has_raw_prose: bool,
    ) -> (res: BarricadeDecision) {
        let res = if !barricade_enabled {
            BarricadeDecision::PassThrough
        } else if schema_valid && !has_raw_prose {
            BarricadeDecision::StructuredOnly
        } else {
            BarricadeDecision::Refused(RefusalReason::MalformedBarricadeArtifact)
        };
        assert(res
            == crate::spec::barricade_decision(barricade_enabled, schema_valid, has_raw_prose));
        res
    }
}

} // verus!
