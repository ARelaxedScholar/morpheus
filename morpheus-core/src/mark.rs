use crate::spec::{MarkState, VerifierOutcome};
use vstd::prelude::*;

verus! {

/// The concrete mark policy: promotion follows a deterministic passing check.
pub struct DefaultMarkPolicy;

/// Executable form of the mark-admitting verdict predicate.
fn verdict_allows_mark_exec(outcome: VerifierOutcome) -> (ok: bool)
    ensures
        ok <==> crate::spec::verdict_allows_mark(outcome),
{
    outcome.deterministic && outcome.passed && outcome.artifact_hash_present
        && outcome.verifier_id_present
}

impl crate::spec::MarkPolicy for DefaultMarkPolicy {
    fn evaluate_mark(current: MarkState, outcome: VerifierOutcome) -> (next: MarkState) {
        let next = match current {
            MarkState::Pending => {
                if verdict_allows_mark_exec(outcome) {
                    MarkState::Marked
                } else {
                    MarkState::VerificationFailed
                }
            },
            MarkState::VerificationFailed => MarkState::VerificationFailed,
            MarkState::Marked => MarkState::Marked,
        };
        assert(next == crate::spec::next_mark_state(current, outcome));
        next
    }

    fn can_promote(state: MarkState) -> (ok: bool) {
        match state {
            MarkState::Pending => false,
            MarkState::VerificationFailed => false,
            MarkState::Marked => true,
        }
    }
}

} // verus!
