use morpheus_core::{
    admit_claim, apply_forget, apply_supersede_or_contest, authority_at_least, authority_rank,
    can_mutate_store, check_authority_relabel, claim_is_live, evaluate_store_compat, is_valid_at,
    min_authority, supersession_outcome_record, synthesized_authority, valid_claim_record,
    ClaimAdmissionRequest, ClaimKernelRecord, ClaimMutationOp, ClaimStatus, MarkState,
    MemoryAuthority, MemoryRefusal, StoreAccessMode, StoreVersionHeader, SupersessionOutcome,
};

const ALL_AUTHORITIES: [MemoryAuthority; 4] = [
    MemoryAuthority::Derived,
    MemoryAuthority::Observed,
    MemoryAuthority::Verified,
    MemoryAuthority::Operator,
];

const ALL_MARK_STATES: [MarkState; 3] = [
    MarkState::Pending,
    MarkState::VerificationFailed,
    MarkState::Marked,
];

fn make_active(claim_id: u64, authority: MemoryAuthority, valid_from_ms: u64) -> ClaimKernelRecord {
    ClaimKernelRecord {
        claim_id,
        authority,
        valid_from_ms,
        valid_until_ms: None,
        status: ClaimStatus::Active,
        contested_by: None,
    }
}

#[test]
fn authority_lattice_total_order_and_min_glb() {
    assert_eq!(authority_rank(MemoryAuthority::Derived), 0);
    assert_eq!(authority_rank(MemoryAuthority::Observed), 1);
    assert_eq!(authority_rank(MemoryAuthority::Verified), 2);
    assert_eq!(authority_rank(MemoryAuthority::Operator), 3);

    for &a in &ALL_AUTHORITIES {
        assert!(authority_at_least(a, a));
        for &b in &ALL_AUTHORITIES {
            assert!(authority_at_least(a, b) || authority_at_least(b, a));
            if authority_at_least(a, b) && authority_at_least(b, a) {
                assert_eq!(a, b);
            }
            let m = min_authority(a, b);
            assert!(authority_at_least(a, m));
            assert!(authority_at_least(b, m));
            assert_eq!(m, min_authority(b, a));
            for &c in &ALL_AUTHORITIES {
                if authority_at_least(a, b) && authority_at_least(b, c) {
                    assert!(authority_at_least(a, c));
                }
                if authority_at_least(a, c) && authority_at_least(b, c) {
                    assert!(authority_at_least(m, c));
                }
            }
        }
    }
}

#[test]
fn admit_claim_exhaustive_provenance_matrix() {
    for &auth in &ALL_AUTHORITIES {
        for &operator_direct in &[false, true] {
            for &mark_state in &ALL_MARK_STATES {
                for &has_evidence_ref in &[false, true] {
                    let req = ClaimAdmissionRequest {
                        claim_id: 42,
                        requested_authority: auth,
                        valid_from_ms: 1_000,
                        operator_direct,
                        mark_state,
                        has_evidence_ref,
                    };
                    let res = admit_claim(req);
                    match auth {
                        MemoryAuthority::Operator => {
                            if operator_direct {
                                let rec = res.expect("operator_direct must admit Operator");
                                assert!(valid_claim_record(rec));
                                assert!(claim_is_live(rec));
                                assert_eq!(rec.status, ClaimStatus::Active);
                                assert_eq!(rec.authority, MemoryAuthority::Operator);
                                assert_eq!(rec.valid_until_ms, None);
                            } else {
                                assert_eq!(res, Err(MemoryRefusal::UnauthorizedOperatorMint));
                            }
                        }
                        MemoryAuthority::Verified => {
                            if mark_state != MarkState::Marked {
                                assert_eq!(res, Err(MemoryRefusal::UnverifiedMarkRequired));
                            } else if !has_evidence_ref {
                                assert_eq!(res, Err(MemoryRefusal::MissingEvidenceRef));
                            } else {
                                let rec = res.expect("Marked + evidence must admit Verified");
                                assert!(valid_claim_record(rec));
                                assert!(claim_is_live(rec));
                                assert_eq!(rec.authority, MemoryAuthority::Verified);
                            }
                        }
                        MemoryAuthority::Observed | MemoryAuthority::Derived => {
                            if !has_evidence_ref {
                                assert_eq!(res, Err(MemoryRefusal::MissingEvidenceRef));
                            } else {
                                let rec = res.expect("evidence must admit Observed/Derived");
                                assert!(valid_claim_record(rec));
                                assert!(claim_is_live(rec));
                                assert_eq!(rec.authority, auth);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn synthesized_authority_ceiling_exhaustive() {
    for &is_llm in &[false, true] {
        for &a in &ALL_AUTHORITIES {
            for &b in &ALL_AUTHORITIES {
                let out = synthesized_authority(is_llm, a, b);
                assert_ne!(out, MemoryAuthority::Verified);
                assert_ne!(out, MemoryAuthority::Operator);
                assert!(authority_at_least(MemoryAuthority::Observed, out));
                assert!(authority_at_least(a, out));
                assert!(authority_at_least(b, out));
                if is_llm {
                    assert_eq!(out, MemoryAuthority::Derived);
                } else {
                    assert_eq!(
                        out,
                        min_authority(MemoryAuthority::Observed, min_authority(a, b))
                    );
                }
            }
        }
    }
}

#[test]
fn check_authority_relabel_refuses_unverified_escalation() {
    for &from in &ALL_AUTHORITIES {
        for &to in &ALL_AUTHORITIES {
            for &operator_direct in &[false, true] {
                for &mark_state in &ALL_MARK_STATES {
                    for &has_evidence_ref in &[false, true] {
                        let res = check_authority_relabel(
                            from,
                            to,
                            operator_direct,
                            mark_state,
                            has_evidence_ref,
                        );
                        let expected_ok = authority_at_least(from, to)
                            || (to == MemoryAuthority::Operator && operator_direct)
                            || (to == MemoryAuthority::Verified
                                && mark_state == MarkState::Marked
                                && has_evidence_ref);
                        if expected_ok {
                            assert_eq!(res, Ok(to));
                        } else {
                            assert_eq!(res, Err(MemoryRefusal::AuthorityEscalation));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn supersede_or_contest_refusal_priority_order() {
    let closed_target = ClaimKernelRecord {
        claim_id: 10,
        authority: MemoryAuthority::Observed,
        valid_from_ms: 500,
        valid_until_ms: Some(600),
        status: ClaimStatus::Forgotten { at_ms: 600 },
        contested_by: None,
    };
    let inactive_same_id = ClaimKernelRecord {
        claim_id: 10,
        authority: MemoryAuthority::Operator,
        valid_from_ms: 700,
        valid_until_ms: None,
        status: ClaimStatus::Contested,
        contested_by: Some(99),
    };
    // Priority 1: SelfSupersession beats TargetAlreadyClosed, ChallengerNotActive, InvalidTemporalOrder.
    assert_eq!(
        apply_supersede_or_contest(closed_target, inactive_same_id, 100),
        Err(MemoryRefusal::SelfSupersession)
    );

    // Priority 2: TargetAlreadyClosed beats ChallengerNotActive and InvalidTemporalOrder.
    let inactive_other_id = ClaimKernelRecord {
        claim_id: 11,
        ..inactive_same_id
    };
    assert_eq!(
        apply_supersede_or_contest(closed_target, inactive_other_id, 100),
        Err(MemoryRefusal::TargetAlreadyClosed)
    );

    // Priority 3: ChallengerNotActive beats InvalidTemporalOrder.
    let live_target = make_active(10, MemoryAuthority::Observed, 500);
    assert_eq!(
        apply_supersede_or_contest(live_target, inactive_other_id, 100),
        Err(MemoryRefusal::ChallengerNotActive)
    );

    // Priority 4: InvalidTemporalOrder when at_ms precedes target or challenger valid_from_ms.
    let active_challenger = make_active(11, MemoryAuthority::Operator, 700);
    assert_eq!(
        apply_supersede_or_contest(live_target, active_challenger, 499),
        Err(MemoryRefusal::InvalidTemporalOrder)
    );
    assert_eq!(
        apply_supersede_or_contest(live_target, active_challenger, 699),
        Err(MemoryRefusal::InvalidTemporalOrder)
    );
}

#[test]
fn supersede_and_contest_bitemporal_semantics() {
    let target = make_active(1, MemoryAuthority::Verified, 100);
    let equal_challenger = make_active(2, MemoryAuthority::Verified, 150);
    let lower_challenger = make_active(3, MemoryAuthority::Observed, 150);

    // Equal authority supersedes and preserves historical validity in [100, 300).
    let superseded = match apply_supersede_or_contest(target, equal_challenger, 300) {
        Ok(SupersessionOutcome::Superseded { updated_target }) => updated_target,
        other => panic!("expected Superseded, got {other:?}"),
    };
    assert!(valid_claim_record(superseded));
    assert!(!claim_is_live(superseded));
    assert_eq!(superseded.valid_until_ms, Some(300));
    assert_eq!(
        superseded.status,
        ClaimStatus::Superseded {
            by_claim_id: 2,
            at_ms: 300
        }
    );
    for t in [0, 99, 100, 150, 299, 300, 301, 1000] {
        if t < 300 {
            assert_eq!(is_valid_at(superseded, t), is_valid_at(target, t));
        } else {
            assert!(!is_valid_at(superseded, t));
        }
    }

    // Lower authority contests, keeping valid_until_ms == None and identical validity for all t.
    let contested = match apply_supersede_or_contest(target, lower_challenger, 300) {
        Ok(SupersessionOutcome::Contested { updated_target }) => updated_target,
        other => panic!("expected Contested, got {other:?}"),
    };
    assert!(valid_claim_record(contested));
    assert!(claim_is_live(contested));
    assert_eq!(contested.valid_until_ms, None);
    assert_eq!(contested.status, ClaimStatus::Contested);
    assert_eq!(contested.contested_by, Some(3));
    for t in [0, 99, 100, 150, 299, 300, 301, 1000] {
        assert_eq!(is_valid_at(contested, t), is_valid_at(target, t));
    }
}

#[test]
fn apply_forget_enforces_authority_and_bitemporal_validity() {
    let target = make_active(5, MemoryAuthority::Verified, 200);
    for &actor in &[MemoryAuthority::Derived, MemoryAuthority::Observed] {
        assert_eq!(
            apply_forget(target, actor, 500),
            Err(MemoryRefusal::InsufficientAuthorityForForget)
        );
    }

    assert_eq!(
        apply_forget(target, MemoryAuthority::Operator, 199),
        Err(MemoryRefusal::InvalidTemporalOrder)
    );

    let forgotten = apply_forget(target, MemoryAuthority::Verified, 500).unwrap();
    assert!(valid_claim_record(forgotten));
    assert!(!claim_is_live(forgotten));
    assert_eq!(forgotten.valid_until_ms, Some(500));
    assert_eq!(forgotten.status, ClaimStatus::Forgotten { at_ms: 500 });
    assert!(!is_valid_at(forgotten, 199));
    assert!(is_valid_at(forgotten, 200));
    assert!(is_valid_at(forgotten, 499));
    assert!(!is_valid_at(forgotten, 500));

    // Re-forgetting a closed claim fails with TargetAlreadyClosed when actor >= authority,
    // and InsufficientAuthorityForForget when actor < authority.
    assert_eq!(
        apply_forget(forgotten, MemoryAuthority::Operator, 600),
        Err(MemoryRefusal::TargetAlreadyClosed)
    );
    assert_eq!(
        apply_forget(forgotten, MemoryAuthority::Observed, 600),
        Err(MemoryRefusal::InsufficientAuthorityForForget)
    );
}

#[test]
fn store_compat_exhaustive_version_grid() {
    for reader_version in 0u32..=6 {
        for store_version in 0u32..=6 {
            for min_reader_version in 0u32..=6 {
                let header = StoreVersionHeader {
                    store_version,
                    min_reader_version,
                };
                let mode = evaluate_store_compat(reader_version, header);
                assert_eq!(can_mutate_store(mode), min_reader_version <= reader_version);
                if reader_version < min_reader_version {
                    assert_eq!(mode, StoreAccessMode::ReadOnlyLegacyFallback);
                } else if store_version < reader_version {
                    assert_eq!(
                        mode,
                        StoreAccessMode::ReadWriteAfterMigrate {
                            from_version: store_version,
                            to_version: reader_version,
                        }
                    );
                } else {
                    assert_eq!(mode, StoreAccessMode::ReadWrite);
                }
            }
        }
    }
}

#[test]
fn lower_authority_trace_never_closes_or_mutates_authority() {
    let initial = make_active(100, MemoryAuthority::Operator, 1_000);
    let ops = [
        ClaimMutationOp::SupersedeOrContest {
            challenger: make_active(101, MemoryAuthority::Verified, 1_100),
            at_ms: 1_200,
        },
        ClaimMutationOp::Forget {
            actor: MemoryAuthority::Verified,
            at_ms: 1_300,
        },
        ClaimMutationOp::SupersedeOrContest {
            challenger: make_active(102, MemoryAuthority::Observed, 1_150),
            at_ms: 1_400,
        },
        ClaimMutationOp::Forget {
            actor: MemoryAuthority::Derived,
            at_ms: 1_500,
        },
        ClaimMutationOp::SupersedeOrContest {
            challenger: make_active(103, MemoryAuthority::Derived, 1_600),
            at_ms: 1_700,
        },
    ];

    let mut cur = initial;
    for op in ops {
        cur = match op {
            ClaimMutationOp::SupersedeOrContest { challenger, at_ms } => {
                match apply_supersede_or_contest(cur, challenger, at_ms) {
                    Ok(outcome) => supersession_outcome_record(outcome),
                    Err(_) => cur,
                }
            }
            ClaimMutationOp::Forget { actor, at_ms } => match apply_forget(cur, actor, at_ms) {
                Ok(updated) => updated,
                Err(_) => cur,
            },
        };
        assert!(valid_claim_record(cur));
        assert!(claim_is_live(cur));
        assert_eq!(cur.valid_until_ms, None);
        assert_eq!(cur.authority, initial.authority);
        assert_eq!(cur.claim_id, initial.claim_id);
        assert_eq!(cur.valid_from_ms, initial.valid_from_ms);
        for t in [0, 999, 1_000, 1_200, 1_700, 10_000] {
            assert_eq!(is_valid_at(cur, t), is_valid_at(initial, t));
        }
    }
}
