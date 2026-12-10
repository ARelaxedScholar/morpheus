//! End-to-end tests for the runtime facade.
//!
//! These tests only exercise gates through `morpheus_core`; the runtime never
//! reapplies or bypasses policy logic.

use morpheus_core::{
    BudgetMeterMode, EdgMode, FreehandMode, Grant, MarkState, ModelTier, PolicyAxes, ReceiptsMode,
    RefusalReason,
};
use morpheus_runtime::builtin_loop::{preview_builtin_turn, BuiltinLoopRequest};
use morpheus_runtime::{
    sha256_hex, CallContext, CardDraft, MorpheusEngine, RowKind, RuntimeError,
};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let unique = format!(
        "morpheus-runtime-it-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn full_grant(epoch: u64) -> Grant {
    Grant {
        toolsets: u64::MAX,
        prompt_sections: u64::MAX,
        workspaces: u64::MAX,
        allow_freehand: true,
        allow_handle_receipts: true,
        allow_edg: true,
        allow_budget_meter: true,
        policy_epoch: epoch,
        max_fuel: 100,
    }
}

fn axes(
    freehand: FreehandMode,
    toolsets: u64,
    prompt_sections: u64,
    receipts: ReceiptsMode,
) -> PolicyAxes {
    PolicyAxes {
        freehand,
        toolsets,
        prompt_sections,
        receipts,
        edg: EdgMode::Off,
        budget_meter: BudgetMeterMode::Off,
    }
}

/// §1 tier gate: `freehand: on` on DeepSeek-V4.1-Flash (lower tier) is refused,
/// and the narrowed grant cannot admit freehand either.
#[test]
fn grant_narrowing_and_lower_tier_freehand_refusal() {
    let dir = temp_dir("tier-gate");
    let mut engine = MorpheusEngine::open(&dir, "host-a", "tab-1").unwrap();
    engine.set_policy_epoch(3);

    let frontier_grant = engine
        .grant_for_role(
            full_grant(3),
            "implementer",
            ModelTier::Frontier,
            u64::MAX,
        )
        .unwrap();
    assert!(frontier_grant.allow_freehand);
    assert!(frontier_grant.max_fuel <= 200);

    let lower_grant = engine
        .grant_for_role(full_grant(3), "implementer", ModelTier::Lower, u64::MAX)
        .unwrap();
    // Narrowed grants never widen authority, and Lower never admits freehand.
    assert!(!lower_grant.allow_freehand);

    let mut ctx = engine
        .context_for_role("req_lower", "implementer")
        .unwrap();
    ctx.tier = ModelTier::Lower;
    ctx.model = "deepseek-v4.1-flash".into();
    ctx.policy.freehand = FreehandMode::On;
    ctx.policy.receipts = ReceiptsMode::Full;
    ctx.receipt_handle_bound = true;
    ctx.remaining_fuel = 5;

    let err = engine
        .shape(&ctx, lower_grant, "reasonix", json!({"tools": []}))
        .unwrap_err();
    assert_eq!(
        err.refusal_reason(),
        Some(RefusalReason::BelowTierCrossover)
    );

    let rows = engine.ledger().rows().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].reason.as_deref(), Some("below_tier_crossover"));
    assert!(engine.ledger().verify_chain().unwrap().verified);

    // The same request on a frontier route with the frontier grant is shaped.
    ctx.tier = ModelTier::Frontier;
    ctx.model = "deepseek-v4.1-pro".into();
    let shaped = engine
        .shape(&ctx, frontier_grant, "reasonix", json!({"tools": []}))
        .unwrap();
    assert_eq!(shaped.policy.freehand, FreehandMode::On);
    assert!(engine.ledger().verify_chain().unwrap().verified);

    let _ = std::fs::remove_dir_all(&dir);
}

/// §1.1 adapter gate: `native_cli` cannot enforce `freehand: on`; refusal is
/// typed and no child process is spawned.
#[test]
fn native_cli_refuses_freehand_axis() {
    let dir = temp_dir("adapter-gate");
    let mut engine = MorpheusEngine::open(&dir, "host-a", "tab-1").unwrap();
    engine.set_policy_epoch(9);

    let mut ctx = engine.context_for_role("req_claude", "reviewer").unwrap();
    ctx.policy.freehand = FreehandMode::On;
    ctx.policy.receipts = ReceiptsMode::Full;
    ctx.remaining_fuel = 5;

    let err = engine
        .run_native_cli(&ctx, full_grant(9), "claude", "review this", &[], &dir)
        .unwrap_err();
    assert_eq!(
        err.refusal_reason(),
        Some(RefusalReason::UnsupportedAdapterAxis)
    );

    let rows = engine.ledger().rows().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].kind, morpheus_runtime::RowKind::DeliveryRefused);
    assert_eq!(rows[0].reason.as_deref(), Some("unsupported_adapter_axis"));
    assert!(engine.ledger().verify_chain().unwrap().verified);

    let _ = std::fs::remove_dir_all(&dir);
}

/// §1/§3.1 receipt contract: elision without a bound handle is refused; with a
/// bound handle the payload is replaced and remains retrievable.
#[test]
fn unbound_receipt_refusal_vs_bound_elision() {
    let dir = temp_dir("receipts");
    let engine = MorpheusEngine::open(&dir, "host-a", "tab-1").unwrap();
    let spec = "reasonix";
    let payload = "x".repeat(2048);
    let body = json!({
        "tools": [],
        "tool_receipts": [
            {"receipt_id": "r_1", "content": payload}
        ]
    });

    let policy = axes(FreehandMode::Off, 0, 0, ReceiptsMode::Full);
    let mut ctx = CallContext::new(
        "req_unbound",
        "reasonix",
        "deepseek",
        "deepseek-v4.1-pro",
        ModelTier::Frontier,
        policy,
    );
    ctx.policy_epoch = 0;
    ctx.remaining_fuel = 5;
    ctx.elide_receipt_requested = true;
    ctx.receipt_handle_bound = false;

    let err = engine
        .shape(&ctx, full_grant(0), spec, body.clone())
        .unwrap_err();
    assert_eq!(err.refusal_reason(), Some(RefusalReason::UnboundReceipt));

    ctx.request_id = "req_bound".into();
    ctx.receipt_handle_bound = true;
    let shaped = engine.shape(&ctx, full_grant(0), spec, body).unwrap();
    assert_eq!(shaped.elided.len(), 1);
    let handle = shaped.elided[0].handle.clone();
    assert_eq!(shaped.elided[0].bytes, 2048);
    assert_eq!(engine.read_handle(&handle).unwrap().len(), 2048);
    assert_eq!(shaped.body["tool_receipts"][0]["elided"], json!(true));
    assert!(engine.ledger().verify_chain().unwrap().verified);

    let _ = std::fs::remove_dir_all(&dir);
}

/// §3.2 barricade: prose is refused, structured reviewer artifacts pass, and
/// only Marked cards are promoted. Handoff packets verify.
#[test]
fn barricade_cards_index_and_handoff() {
    let dir = temp_dir("barricade-memory");
    let engine = MorpheusEngine::open(&dir, "host-a", "tab-1").unwrap();

    let prose = "I looked at the diff and it feels fine.\n";
    let err = engine.check_artifact("reviewer", prose).unwrap_err();
    assert_eq!(
        err.refusal_reason(),
        Some(RefusalReason::MalformedBarricadeArtifact)
    );

    let structured = r#"{
        "verdict": "PASS",
        "findings": [
            {"file": "src/lib.rs", "line": 4, "severity": "low",
             "invariant": "narrowing only", "repro": "cargo test"}
        ]
    }"#;
    let value = engine.check_artifact("reviewer", structured).unwrap();
    assert_eq!(value["verdict"], json!("PASS"));

    let receipt = engine.put_receipt(b"durable artifact body").unwrap();
    let draft = CardDraft {
        slug: Some("ownership-rules".into()),
        handle: receipt.handle.clone(),
        scope: "morpheus/runtime".into(),
        summary: "Ownership rules".into(),
        mark_ref: "mark_1".into(),
        body: "Durable body describing ownership and borrowing.".into(),
    };

    for blocked in [MarkState::Pending, MarkState::VerificationFailed] {
        let err = engine
            .memory()
            .promote_card(draft.clone(), blocked)
            .unwrap_err();
        assert!(matches!(err, RuntimeError::PromotionRejected(_)));
    }
    let err = engine.promote_card(draft.clone()).unwrap_err();
    assert!(matches!(err, RuntimeError::Memory(_)));

    let artifact = engine.workspace().join("artifact.txt");
    std::fs::write(&artifact, b"durable artifact body").unwrap();
    let expected = sha256_hex(b"durable artifact body");
    let report = engine
        .verify_and_record_file_hash(
            "req_card",
            "ownership-task",
            "durable artifact body is present",
            &artifact,
            &expected,
        )
        .unwrap();
    assert!(report.passed());
    let mut routed = draft;
    routed.mark_ref = "ownership-task".into();
    let card = engine.promote_card(routed).unwrap();
    assert_eq!(card.sha256, receipt.sha256);

    assert_eq!(engine.rebuild_index().unwrap(), 2);
    let hits = engine.search_cards("ownership", 10).unwrap();
    assert!(hits.iter().any(|hit| hit.slug == "ownership-rules"));
    // The passing check also left recallable memory with no manual promotion.
    let auto = engine.read_card("verified-ownership-task").unwrap();
    assert_eq!(auto.origin, "verified");
    // The summary is generated by the verifier, not taken from the claim.
    assert!(
        auto.summary.contains("artifact.txt") && auto.summary.contains("sha256"),
        "{}",
        auto.summary
    );
    assert!(!auto.summary.contains("durable artifact body is present"));
    assert!(!auto.body.contains("claim:"));
    assert!(!auto.mark_ref.is_empty());

    let packet = engine.handoff(
        "Keep the gates exactly as specified.",
        vec![receipt.handle],
        MarkState::Marked,
        "agy",
        "claude",
    );
    packet.verify().unwrap();

    let _ = std::fs::remove_dir_all(&dir);
}

/// §3 marks: a failed deterministic check is a `VerificationFailed` row, a
/// passing one is a `MarkRecorded` row; both keep the ledger chain valid.
#[test]
fn mark_recording_marks_only_passing_artifacts() {
    let dir = temp_dir("mark-record");
    let engine = MorpheusEngine::open(&dir, "host-a", "tab-1").unwrap();
    let artifact = dir.join("artifact.txt");
    std::fs::write(&artifact, b"verified output").unwrap();
    let expected = sha256_hex(b"verified output");

    let good = engine
        .verify_and_record_file_hash("req_good", "task_1", "hash matches", &artifact, &expected)
        .unwrap();
    assert!(good.passed());

    let bad = engine
        .verify_and_record_file_hash(
            "req_bad",
            "task_1",
            "hash matches",
            &artifact,
            &"0".repeat(64),
        )
        .unwrap();
    assert!(!bad.passed());

    let rows = engine.ledger().rows().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].kind, morpheus_runtime::RowKind::MarkRecorded);
    assert_eq!(rows[0].mark.as_ref().unwrap().mark_state, "Marked");
    assert_eq!(rows[1].kind, morpheus_runtime::RowKind::VerificationFailed);
    assert!(engine.ledger().verify_chain().unwrap().verified);

    let _ = std::fs::remove_dir_all(&dir);
}

/// Ledger tamper detection through the engine-owned log.
#[test]
fn ledger_tamper_detection_through_engine() {
    let dir = temp_dir("ledger-tamper");
    let engine = MorpheusEngine::open(&dir, "host-a", "tab-1").unwrap();
    let policy = axes(FreehandMode::Off, 0, 0, ReceiptsMode::Full);
    let mut ctx = CallContext::new(
        "req_1",
        "pi",
        "deepseek",
        "deepseek-v4.1-pro",
        ModelTier::Frontier,
        policy,
    );
    ctx.policy_epoch = 0;
    ctx.remaining_fuel = 2;
    engine
        .shape(&ctx, full_grant(0), "pi", json!({"tools": []}))
        .unwrap();

    let text = std::fs::read_to_string(engine.ledger().path()).unwrap();
    std::fs::write(
        engine.ledger().path(),
        text.replace("deepseek-v4.1-pro", "tampered-model"),
    )
    .unwrap();
    assert!(engine.ledger().verify_chain().is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

/// v0.2 §1/§2.4: a grant whose policy epoch is stale is refused even when the
/// request itself carries the current epoch. The refusal is typed and lands on
/// the ledger as a `DeliveryRefused` row.
#[test]
fn stale_grant_epoch_is_refused_even_with_a_fresh_request() {
    let dir = temp_dir("stale-grant");
    let mut engine = MorpheusEngine::open(&dir, "host-a", "tab-1").unwrap();
    engine.set_policy_epoch(5);

    let mut ctx = engine
        .context_for_role("req_stale_grant", "implementer")
        .unwrap();
    // `context_for_role` stamps the live epoch, so the request is fresh.
    assert_eq!(ctx.policy_epoch, 5);
    ctx.tier = ModelTier::Frontier;
    ctx.model = "deepseek-v4.1-pro".into();
    ctx.remaining_fuel = 5;

    // The grant was minted against epoch 4; it is stale relative to epoch 5.
    let grant = full_grant(4);
    assert_eq!(grant.policy_epoch, 4);

    let err = engine
        .shape(&ctx, grant, "reasonix", json!({"tools": []}))
        .unwrap_err();
    assert_eq!(err.refusal_reason(), Some(RefusalReason::StalePolicy));

    let rows = engine.ledger().rows().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].kind, RowKind::DeliveryRefused);
    assert_eq!(rows[0].reason.as_deref(), Some("stale_policy"));
    assert!(engine.ledger().verify_chain().unwrap().verified);

    let _ = std::fs::remove_dir_all(&dir);
}

/// v0.2 §2.4: reported fuel above the grant's own ceiling is refused as
/// `BudgetExhausted`, never clamped or accepted, and logged as a refusal.
#[test]
fn fuel_above_grant_ceiling_is_refused_as_budget_exhausted() {
    let dir = temp_dir("over-fuel");
    let engine = MorpheusEngine::open(&dir, "host-a", "tab-1").unwrap();

    let mut ctx = engine
        .context_for_role("req_over_fuel", "implementer")
        .unwrap();
    ctx.tier = ModelTier::Frontier;
    ctx.model = "deepseek-v4.1-pro".into();
    let grant = full_grant(0);
    assert_eq!(grant.max_fuel, 100);
    ctx.remaining_fuel = grant.max_fuel + 1;

    let err = engine
        .shape(&ctx, grant, "reasonix", json!({"tools": []}))
        .unwrap_err();
    assert_eq!(
        err.refusal_reason(),
        Some(RefusalReason::BudgetExhausted)
    );

    let rows = engine.ledger().rows().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].kind, RowKind::DeliveryRefused);
    assert_eq!(rows[0].reason.as_deref(), Some("budget_exhausted"));
    assert!(engine.ledger().verify_chain().unwrap().verified);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn verified_memory_rides_along_with_native_cli_prompts() {
    let dir = temp_dir("native-memory");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let body = "Artifact hashes are compared byte-for-byte before a mark is issued.";
    let receipt = engine.put_receipt(body.as_bytes()).unwrap();
    engine
        .memory()
        .promote_card(
            CardDraft {
                slug: Some("artifact-hashes".into()),
                handle: receipt.handle,
                scope: "verified".into(),
                summary: "Artifact hash rules".into(),
                mark_ref: "row".into(),
                body: body.into(),
            },
            MarkState::Marked,
        )
        .unwrap();

    let mut ctx = engine
        .context_for_role("req_native_mem", "implementer")
        .unwrap();
    // The profile elides oversized payloads to handles; bind one so the sight
    // gate sees the same shape a real turn would.
    ctx.receipt_handle_bound = true;
    let grant = engine
        .grant_for_role(engine.operator_grant(), "implementer", ctx.tier, 0b111)
        .unwrap();
    let preview = engine
        .preview_native_cli(
            &ctx,
            grant,
            "reasonix",
            "how are artifact hashes compared?",
            &[],
            &dir,
        )
        .unwrap();
    assert!(
        preview.args.iter().any(|arg| arg.contains("Memory (")),
        "native CLI prompt lost memory: {:?}",
        preview.args
    );
    assert!(preview
        .args
        .iter()
        .any(|arg| arg.contains("Artifact hash rules")));

    // The grant is the gate: no memory section, no recall.
    let memory_bit = (0..64)
        .find(|idx| {
            morpheus_runtime::prompt_section_names(1u64 << idx)
                .iter()
                .any(|name| name == "memory")
        })
        .map(|idx| 1u64 << idx)
        .expect("memory is a prompt section");
    let mut gated_ctx = ctx.clone();
    gated_ctx.policy.prompt_sections &= !memory_bit;
    let mut gated = grant;
    gated.prompt_sections &= !memory_bit;
    let preview = engine
        .preview_native_cli(
            &gated_ctx,
            gated,
            "reasonix",
            "how are artifact hashes compared?",
            &[],
            &dir,
        )
        .unwrap();
    assert!(
        !preview.args.iter().any(|arg| arg.contains("Memory (")),
        "memory must not fire when the section is not granted"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn learn_upgrades_the_mark_card_in_place() {
    let dir = temp_dir("learn-upgrade");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let artifact = dir.join("learn.txt");
    std::fs::write(&artifact, b"learn me").unwrap();
    let expected = sha256_hex(b"learn me");
    let report = engine
        .verify_and_record_file_hash(
            "req_learn",
            "learn-task",
            "the artifact contains learn me",
            &artifact,
            &expected,
        )
        .unwrap();
    assert!(report.passed());

    // verify already wrote a card; learning rewrites it, never duplicates it.
    let before = engine.memory().list_cards().unwrap();
    assert_eq!(before.len(), 1);
    let row = engine.latest_marked_row().unwrap().unwrap();
    let distilled = morpheus_runtime::DistilledCard {
        summary: "learn.txt is the learn-me fixture".into(),
        body: "The file learn.txt holds the bytes `learn me`; compare its hash before trusting it.".into(),
    };
    let card = engine.learn_card(&row, Some(&distilled)).unwrap();
    assert_eq!(card.summary, "learn.txt is the learn-me fixture");
    assert!(card.body.starts_with("The file learn.txt"));
    // Evidence survives the rewrite, so prose cannot erase provenance.
    assert!(card.body.contains(&format!("sha256: {expected}")));
    assert!(card.body.contains("verifier: file_sha256"));
    assert_eq!(card.mark_ref, row.row_sha256);
    assert_eq!(engine.memory().list_cards().unwrap().len(), 1);

    // A failed verification is a ledger row but not a Mark: it cannot be
    // learned from.
    let report = engine
        .verify_and_record_file_hash(
            "req_learn_fail",
            "learn-fail",
            "this never passes",
            &artifact,
            &"0".repeat(64),
        )
        .unwrap();
    assert!(!report.passed());
    let failed = engine
        .ledger()
        .rows()
        .unwrap()
        .into_iter()
        .find(|row| row.kind == RowKind::VerificationFailed)
        .expect("a failed row was recorded");
    assert!(engine.learn_card(&failed, None).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn operator_notes_need_no_mark_and_echo_on_the_next_turn() {
    let dir = temp_dir("learn-note");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let card = engine
        .learn_note("the release branch is cut on Thursdays")
        .unwrap();
    assert_eq!(card.origin, "operator");
    assert!(card.mark_ref.is_empty());
    assert!(card.pending_echo);

    // No Mark was recorded: the human is the source, not a verifier.
    assert!(!engine
        .ledger()
        .rows()
        .unwrap()
        .iter()
        .any(|row| row.kind == RowKind::MarkRecorded));

    // The next turn carries it even when the prompt shares no keyword.
    let block = engine
        .memory()
        .context_block(&dir, "totally unrelated question", 5, 1_400, true)
        .unwrap();
    assert!(block.contains("the release branch is cut on Thursdays"), "{block}");
    assert!(!engine.memory().read_card(&card.slug).unwrap().pending_echo);

    // After delivery it behaves like any other card: relevance-gated.
    let block = engine
        .memory()
        .context_block(&dir, "totally unrelated question", 5, 1_400, true)
        .unwrap();
    assert!(block.is_empty(), "{block}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn forgetting_a_verified_card_keeps_the_mark() {
    let dir = temp_dir("forget-verified");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let artifact = dir.join("forget.txt");
    std::fs::write(&artifact, b"forget me").unwrap();
    let expected = sha256_hex(b"forget me");
    engine
        .verify_and_record_file_hash(
            "req_forget",
            "forget-task",
            "the artifact contains forget me",
            &artifact,
            &expected,
        )
        .unwrap();
    let card = engine.memory().list_cards().unwrap().pop().unwrap();

    engine.forget_card(&card.slug).unwrap();
    assert!(engine.memory().list_cards().unwrap().is_empty());
    assert!(engine.forget_card(&card.slug).is_err());

    // The evidence is still there: the card can be rebuilt from the Mark.
    let row = engine.latest_marked_row().unwrap().unwrap();
    let rebuilt = engine.learn_card(&row, None).unwrap();
    assert_eq!(rebuilt.slug, card.slug);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_preview_shows_memory_without_delivering_it() {
    let dir = temp_dir("preview-memory");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let note = engine
        .learn_note("the release is cut on Thursdays")
        .unwrap();
    let role = engine.profile("implementer").unwrap().clone();
    let ctx = engine
        .context_for_role("req_preview", "implementer")
        .unwrap();
    let grant = engine
        .grant_for_role(engine.operator_grant(), "implementer", ctx.tier, 0b111)
        .unwrap();

    // The built-in preview renders the note...
    let req = BuiltinLoopRequest::new(&role, ctx.clone(), grant, "totally unrelated");
    let preview = preview_builtin_turn(&engine, req).unwrap();
    assert!(
        preview.request.system.contains("the release is cut on Thursdays"),
        "preview should show the note"
    );
    // ...but must not spend its one-shot delivery.
    let card = engine.memory().read_card(&note.slug).unwrap();
    assert!(card.pending_echo, "preview consumed the echo");
    assert_eq!(card.use_count, 0, "preview counted as use");

    // Same for the native CLI path.
    let mut ctx = ctx;
    ctx.receipt_handle_bound = true;
    let preview = engine
        .preview_native_cli(
            &ctx,
            grant,
            "reasonix",
            "totally unrelated",
            &[],
            &dir,
        )
        .unwrap();
    assert!(preview
        .args
        .iter()
        .any(|arg| arg.contains("the release is cut on Thursdays")));
    let card = engine.memory().read_card(&note.slug).unwrap();
    assert!(card.pending_echo);
    assert_eq!(card.use_count, 0);

    // A real turn is what delivers it.
    let block = engine
        .memory()
        .context_block(&dir, "totally unrelated", 5, 1_400, true)
        .unwrap();
    assert!(block.contains("the release is cut on Thursdays"));
    let card = engine.memory().read_card(&note.slug).unwrap();
    assert!(!card.pending_echo, "delivery clears the echo");
    assert_eq!(card.use_count, 1);

    let _ = std::fs::remove_dir_all(&dir);
}
