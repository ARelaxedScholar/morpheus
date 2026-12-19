//! End-to-end tests for the formally-gated built-in loop.
//!
//! Everything here is offline: a `ScriptedProvider` replays tool calls and
//! final answers, while the real `DefaultSightPolicy`, `DefaultGrantPolicy`
//! and `DefaultBarricadePolicy` gates run in-process.

use morpheus_core::{FreehandMode, Grant, ModelTier, ReceiptsMode, RefusalReason};
use morpheus_runtime::builtin_loop::{
    preview_builtin_turn, run_builtin_loop, BuiltinEvent, BuiltinLoopRequest, CollectingSink,
};
use morpheus_runtime::providers::{Provider, ProviderRequest, ProviderResponse, ScriptedProvider};
use morpheus_runtime::sha256_hex;
use morpheus_runtime::tools::{DispatchConfig, DispatchTarget, ToolCall};
use morpheus_runtime::{CallContext, MemoryStore, MorpheusEngine, RowKind};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let unique = format!(
        "morpheus-builtin-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn narrow_grant(engine: &MorpheusEngine, role: &str, tier: ModelTier, parent_fuel: u64) -> Grant {
    let mut parent = engine.operator_grant();
    parent.max_fuel = parent_fuel;
    engine.grant_for_role(parent, role, tier, u64::MAX).unwrap()
}

fn context(
    engine: &MorpheusEngine,
    role: &str,
    tier: ModelTier,
    freehand: FreehandMode,
    receipts: ReceiptsMode,
) -> CallContext {
    let mut ctx = engine.context_for_role("req_builtin", role).unwrap();
    ctx.tier = tier;
    ctx.model = match tier {
        ModelTier::Frontier => "scripted-frontier".into(),
        ModelTier::Lower => "scripted-lower".into(),
    };
    ctx.policy.freehand = freehand;
    ctx.policy.receipts = receipts;
    ctx.receipt_handle_bound = receipts == ReceiptsMode::Handle;
    ctx
}

fn request<'a>(
    engine: &MorpheusEngine,
    role: &'a morpheus_runtime::RoleProfile,
    ctx: CallContext,
    grant: Grant,
    prompt: &str,
) -> BuiltinLoopRequest<'a> {
    let _ = engine;
    BuiltinLoopRequest::new(role, ctx, grant, prompt)
}

#[test]
fn multi_turn_read_write_edit_bash_completes_and_keeps_the_ledger_valid() {
    let dir = temp_dir("multi-turn");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier, 10);
    let ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    let provider = ScriptedProvider::new(
        "scripted",
        vec![
            ProviderResponse::tool_use(
                "writing",
                vec![ToolCall::new(
                    "c1",
                    "write",
                    json!({"path": "notes.txt", "content": "hello morpheus\n"}),
                )],
                10,
                2,
            ),
            ProviderResponse::tool_use(
                "reading",
                vec![ToolCall::new("c2", "read", json!({"path": "notes.txt"}))],
                12,
                2,
            ),
            ProviderResponse::tool_use(
                "editing",
                vec![ToolCall::new(
                    "c3",
                    "edit",
                    json!({"path": "notes.txt", "old_string": "hello", "new_string": "HELLO"}),
                )],
                14,
                2,
            ),
            ProviderResponse::tool_use(
                "checking",
                vec![ToolCall::new(
                    "c4",
                    "bash",
                    json!({"command": "cat notes.txt"}),
                )],
                16,
                2,
            ),
            ProviderResponse::final_text("done: HELLO morpheus", 18, 3),
        ],
    );
    let mut sink = CollectingSink::default();
    let result = run_builtin_loop(
        &engine,
        request(
            &engine,
            &profile,
            ctx,
            grant,
            "create notes.txt, then prove its contents",
        ),
        &provider,
        &mut sink,
    )
    .unwrap();

    assert_eq!(result.turns, 5);
    assert_eq!(result.final_text, "done: HELLO morpheus");
    assert_eq!(result.total_input_tokens, 70);
    assert_eq!(result.total_output_tokens, 11);
    assert_eq!(result.remaining_fuel, 5);
    assert_eq!(result.elided_bytes, 0);
    assert_eq!(
        result.tools,
        vec![
            "read",
            "search",
            "write",
            "edit",
            "bash",
            "webfetch",
            "list_skills",
            "load_skill",
            "edelweiss_verify",
        ]
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("notes.txt")).unwrap(),
        "HELLO morpheus\n"
    );
    assert_eq!(provider.call_count(), 5);

    // Every turn is gated before the provider call and observed afterwards.
    let shaped = result
        .ledger_rows
        .iter()
        .filter(|row| row.kind == RowKind::RequestShaped)
        .count();
    let observed = result
        .ledger_rows
        .iter()
        .filter(|row| row.kind == RowKind::ResponseObserved)
        .count();
    assert_eq!(shaped, 5);
    assert_eq!(observed, 5);
    assert!(engine.ledger().verify_chain().unwrap().verified);

    let tool_calls = sink
        .events
        .iter()
        .filter(|event| matches!(event, BuiltinEvent::ToolCall { .. }))
        .count();
    assert_eq!(tool_calls, 4);
    let fuel_events = sink
        .events
        .iter()
        .filter(|event| matches!(event, BuiltinEvent::Fuel { .. }))
        .count();
    assert_eq!(fuel_events, 5);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_only_builtin_child_refuses_write_and_bash() {
    let dir = temp_dir("read-only-child");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    // Deliberately wide: the loop must enforce read-only even if the caller
    // hands it an implementer grant with repo_write and terminal.
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier, 10);
    let mut ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    // Match what `morpheus run --read-only` shapes; the grant stays wide so
    // the loop's own read-only narrowing is still exercised.
    ctx.policy = profile.read_only().policy_axes().unwrap();

    for (tool, input) in [
        ("write", json!({"path": "blocked.txt", "content": "x"})),
        ("bash", json!({"command": "touch blocked.txt"})),
    ] {
        let provider = ScriptedProvider::new(
            "scripted",
            vec![ProviderResponse::tool_use(
                "attempt",
                vec![ToolCall::new("c1", tool, input)],
                10,
                2,
            )],
        );
        let mut sink = CollectingSink::default();
        let error = run_builtin_loop(
            &engine,
            request(&engine, &profile, ctx.clone(), grant, "try to write").with_read_only(true),
            &provider,
            &mut sink,
        )
        .unwrap_err();
        assert_eq!(
            error.refusal_reason(),
            Some(RefusalReason::ToolsetNotGranted),
            "{tool}: {error}"
        );
        assert!(error.to_string().contains(tool), "{tool}: {error}");
        assert!(
            !dir.join("blocked.txt").exists(),
            "read-only child wrote a file via {tool}"
        );
    }

    let preview = preview_builtin_turn(
        &engine,
        request(&engine, &profile, ctx, grant, "inspect").with_read_only(true),
    )
    .unwrap();
    for absent in ["write", "edit", "bash"] {
        assert!(
            !preview.tools.iter().any(|tool| tool == absent),
            "{:?}",
            preview.tools
        );
    }
    assert!(preview.tools.iter().any(|tool| tool == "edelweiss_verify"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn freehand_off_vs_on_shrinks_tools_bytes_and_prefix_tokens() {
    let dir = temp_dir("freehand-collapse");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier, 10);

    let off_ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    let off = preview_builtin_turn(
        &engine,
        request(&engine, &profile, off_ctx, grant, "inspect the tree"),
    )
    .unwrap();
    assert_eq!(
        off.tools,
        vec![
            "read",
            "search",
            "write",
            "edit",
            "bash",
            "webfetch",
            "list_skills",
            "load_skill",
            "edelweiss_verify",
        ]
    );
    assert_eq!(off.tools_count, 9);

    let mut on_ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::On,
        ReceiptsMode::Full,
    );
    on_ctx.request_id = "req_builtin_on".into();
    let on = preview_builtin_turn(
        &engine,
        request(&engine, &profile, on_ctx, grant, "inspect the tree"),
    )
    .unwrap();
    assert_eq!(on.tools, vec!["bash", "edelweiss_verify"]);
    assert_eq!(on.tools_count, 2);

    // The Freehand A2 collapse is a real reduction, not a label change.
    assert!(
        on.tools_bytes < off.tools_bytes,
        "tools_bytes {} !< {}",
        on.tools_bytes,
        off.tools_bytes
    );
    assert!(
        on.prefix_tokens < off.prefix_tokens,
        "prefix_tokens {} !< {}",
        on.prefix_tokens,
        off.prefix_tokens
    );
    assert!(on.prefix_bytes < off.prefix_bytes);
    // Prefix shrink is monotone: the shaped prefix never exceeds the raw one.
    assert!(on.prefix_tokens <= on.input_prefix_tokens);
    assert!(off.prefix_tokens <= off.input_prefix_tokens);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn freehand_on_lower_tier_is_refused_before_any_provider_call() {
    let dir = temp_dir("below-tier");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Lower, 10);
    let ctx = context(
        &engine,
        "implementer",
        ModelTier::Lower,
        FreehandMode::On,
        ReceiptsMode::Full,
    );
    let provider = ScriptedProvider::new(
        "scripted",
        vec![ProviderResponse::final_text("must not happen", 1, 1)],
    );
    let mut sink = CollectingSink::default();
    let error = run_builtin_loop(
        &engine,
        request(&engine, &profile, ctx, grant, "go fast"),
        &provider,
        &mut sink,
    )
    .unwrap_err();

    assert_eq!(
        error.refusal_reason(),
        Some(RefusalReason::BelowTierCrossover)
    );
    assert_eq!(
        provider.call_count(),
        0,
        "refusal must precede the provider"
    );
    let rows = engine.ledger().rows().unwrap();
    assert!(rows.iter().any(|row| row.kind == RowKind::DeliveryRefused
        && row.reason.as_deref() == Some("below_tier_crossover")));
    assert!(sink.events.iter().any(|event| matches!(
        event,
        BuiltinEvent::Refused {
            reason: RefusalReason::BelowTierCrossover,
            ..
        }
    )));

    let _ = std::fs::remove_dir_all(&dir);
}

fn read_note(engine: &MorpheusEngine, slug: &str) -> (bool, u64) {
    let card = engine.memory().read_card(slug).unwrap();
    (card.pending_echo, card.use_count)
}

/// Records the note's state from inside the model call, so the test can prove
/// the commit happens only after the provider returns.
struct ObservingProvider<'a> {
    inner: ScriptedProvider,
    memory: &'a MemoryStore,
    slug: String,
    seen: Mutex<Vec<(bool, u64)>>,
}

impl<'a> ObservingProvider<'a> {
    fn new(inner: ScriptedProvider, memory: &'a MemoryStore, slug: String) -> Self {
        Self {
            inner,
            memory,
            slug,
            seen: Mutex::new(Vec::new()),
        }
    }
}

impl Provider for ObservingProvider<'_> {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn complete(&self, request: &ProviderRequest) -> morpheus_runtime::Result<ProviderResponse> {
        let card = self.memory.read_card(&self.slug).unwrap();
        self.seen
            .lock()
            .unwrap()
            .push((card.pending_echo, card.use_count));
        self.inner.complete(request)
    }
}

/// A built-in refusal happens before the provider call, so the memory block
/// rendered for the turn must not spend its one-shot delivery.
#[test]
fn a_refused_builtin_turn_keeps_the_echo_and_the_use_count() {
    let dir = temp_dir("refuse-memory");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let note = engine
        .learn_note("the release is cut on Thursdays")
        .unwrap();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Lower, 10);
    let ctx = context(
        &engine,
        "implementer",
        ModelTier::Lower,
        FreehandMode::On,
        ReceiptsMode::Full,
    );
    let provider = ScriptedProvider::new(
        "scripted",
        vec![ProviderResponse::final_text("must not happen", 1, 1)],
    );
    let mut sink = CollectingSink::default();
    let error = run_builtin_loop(
        &engine,
        request(&engine, &profile, ctx, grant, "go fast"),
        &provider,
        &mut sink,
    )
    .unwrap_err();

    assert_eq!(
        error.refusal_reason(),
        Some(RefusalReason::BelowTierCrossover)
    );
    assert_eq!(
        provider.call_count(),
        0,
        "refusal must precede the provider"
    );
    let (pending, uses) = read_note(&engine, &note.slug);
    assert!(pending, "a refused turn must not consume the one-shot echo");
    assert_eq!(uses, 0, "a refused turn must not count as a use");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A built-in turn that reaches the provider delivers the note once, and a
/// later turn of a new loop does not deliver it again.
#[test]
fn a_successful_builtin_turn_delivers_the_echo_once() {
    let dir = temp_dir("deliver-memory");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let note = engine
        .learn_note("the release is cut on Thursdays")
        .unwrap();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier, 10);

    let mut first_ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    first_ctx.request_id = "req_builtin_deliver_1".into();
    let provider = ObservingProvider::new(
        ScriptedProvider::new(
            "scripted",
            vec![ProviderResponse::final_text("first answer", 10, 2)],
        ),
        engine.memory(),
        note.slug.clone(),
    );
    let mut sink = CollectingSink::default();
    run_builtin_loop(
        &engine,
        request(&engine, &profile, first_ctx, grant, "unrelated question"),
        &provider,
        &mut sink,
    )
    .unwrap();
    assert_eq!(provider.inner.call_count(), 1);
    assert_eq!(
        *provider.seen.lock().unwrap(),
        vec![(true, 0)],
        "the echo is still pending while the model runs"
    );
    let (pending, uses) = read_note(&engine, &note.slug);
    assert!(!pending, "a started turn clears the one-shot echo");
    assert_eq!(uses, 1, "delivery counts exactly once");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A second turn does not count as another first delivery.
#[test]
fn a_second_builtin_turn_does_not_deliver_the_note_again() {
    let dir = temp_dir("deliver-memory-twice");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let note = engine
        .learn_note("the release is cut on Thursdays")
        .unwrap();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier, 10);
    let mut sink = CollectingSink::default();

    let mut first_ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    first_ctx.request_id = "req_builtin_twice_1".into();
    let provider = ScriptedProvider::new(
        "scripted",
        vec![ProviderResponse::final_text("first answer", 10, 2)],
    );
    run_builtin_loop(
        &engine,
        request(&engine, &profile, first_ctx, grant, "unrelated question"),
        &provider,
        &mut sink,
    )
    .unwrap();
    let (pending, uses) = read_note(&engine, &note.slug);
    assert!(!pending);
    assert_eq!(uses, 1);

    let mut second_ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    second_ctx.request_id = "req_builtin_twice_2".into();
    let provider = ScriptedProvider::new(
        "scripted",
        vec![ProviderResponse::final_text("second answer", 10, 2)],
    );
    run_builtin_loop(
        &engine,
        request(
            &engine,
            &profile,
            second_ctx,
            grant,
            "another unrelated question",
        ),
        &provider,
        &mut sink,
    )
    .unwrap();
    let (pending, uses) = read_note(&engine, &note.slug);
    assert!(!pending);
    assert_eq!(uses, 1, "a second turn must not re-deliver the same note");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn receipts_handle_elides_large_output_and_read_handle_recovers_it() {
    let dir = temp_dir("handle-receipts");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier, 10);
    let ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Handle,
    );

    let big = "x".repeat(4000);
    let expected_handle = format!("sha256:{}", sha256_hex(big.as_bytes()));
    let provider = ScriptedProvider::new(
        "scripted",
        vec![
            ProviderResponse::tool_use(
                "",
                vec![ToolCall::new(
                    "c1",
                    "bash",
                    json!({"command": "head -c 4000 /dev/zero | tr '\\0' x"}),
                )],
                10,
                2,
            ),
            // Two small turns age the 4000-byte receipt past the 2-turn inline window.
            ProviderResponse::tool_use(
                "",
                vec![ToolCall::new(
                    "c2",
                    "bash",
                    json!({"command": "echo step2"}),
                )],
                12,
                2,
            ),
            ProviderResponse::tool_use(
                "",
                vec![ToolCall::new(
                    "c3",
                    "bash",
                    json!({"command": "echo step3"}),
                )],
                12,
                2,
            ),
            ProviderResponse::tool_use(
                "",
                vec![ToolCall::new(
                    "c4",
                    "read_handle",
                    json!({"handle": expected_handle}),
                )],
                12,
                2,
            ),
            ProviderResponse::final_text("recovered the receipt", 14, 3),
        ],
    );
    let mut sink = CollectingSink::default();
    let result = run_builtin_loop(
        &engine,
        request(
            &engine,
            &profile,
            ctx,
            grant,
            "dump a large receipt, then recover it",
        ),
        &provider,
        &mut sink,
    )
    .unwrap();

    assert_eq!(result.final_text, "recovered the receipt");
    assert_eq!(result.elided_bytes, 4000);
    assert!(result.tools.contains(&"read_handle".to_string()));

    // Immediately after turn 1, the 4000-byte result stays inline so the model
    // can read it without wasting a round-trip on read_handle.
    let second = &provider.requests()[1];
    let inline_on_turn_2 = second.messages.iter().flat_map(|m| &m.content).any(|b| {
        matches!(
            b,
            morpheus_runtime::providers::ContentBlock::ToolResult { content, .. } if content == &big
        )
    });
    assert!(
        inline_on_turn_2,
        "fresh 4000-byte receipt must remain inline on turn 2"
    );

    // Once two newer logical turns arrive, the older 4000-byte receipt is
    // folded into a handle stub before turn 4.
    let fourth = &provider.requests()[3];
    let mut found_stub = false;
    let mut found_raw = false;
    for message in fourth.messages.iter() {
        for block in &message.content {
            if let morpheus_runtime::providers::ContentBlock::ToolResult { content, .. } = block {
                if content.contains("receipt elided") && content.contains(&expected_handle) {
                    found_stub = true;
                }
                if content == &big {
                    found_raw = true;
                }
            }
        }
    }
    assert!(found_stub, "aged receipt must fold to a handle stub");
    assert!(
        !found_raw,
        "the raw 4000-byte body must not be re-sent once aged past the recent window"
    );

    // The recovery turn appended the full body via read_handle.
    let fifth = &provider.requests()[4];
    let recovered = fifth.messages.iter().flat_map(|message| &message.content).any(
        |block| matches!(block,
            morpheus_runtime::providers::ContentBlock::ToolResult { content, .. } if content == &big),
    );
    assert!(recovered, "read_handle must return the original bytes");

    let ledger_elisions: usize = result.ledger_rows.iter().map(|row| row.elided.len()).sum();
    assert_eq!(ledger_elisions, 1);
    assert!(engine
        .read_handle(&expected_handle)
        .unwrap()
        .iter()
        .all(|byte| *byte == b'x'));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fuel_exhaustion_stops_exactly_when_fuel_reaches_zero() {
    let dir = temp_dir("fuel");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier, 1);
    assert_eq!(grant.max_fuel, 1);
    let ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    let provider = ScriptedProvider::new(
        "scripted",
        vec![
            ProviderResponse::tool_use(
                "",
                vec![ToolCall::new("c1", "bash", json!({"command": "echo hi"}))],
                4,
                2,
            ),
            ProviderResponse::final_text("never reached", 1, 1),
        ],
    );
    let mut sink = CollectingSink::default();
    let error = run_builtin_loop(
        &engine,
        request(&engine, &profile, ctx, grant, "one turn only"),
        &provider,
        &mut sink,
    )
    .unwrap_err();

    assert_eq!(error.refusal_reason(), Some(RefusalReason::BudgetExhausted));
    assert_eq!(
        provider.call_count(),
        1,
        "the second turn must be refused before the provider call"
    );
    let rows = engine.ledger().rows().unwrap();
    let refusal = rows.last().unwrap();
    assert_eq!(refusal.kind, RowKind::DeliveryRefused);
    assert_eq!(refusal.reason.as_deref(), Some("budget_exhausted"));
    assert!(sink.events.iter().any(|event| matches!(
        event,
        BuiltinEvent::Refused {
            reason: RefusalReason::BudgetExhausted,
            ..
        }
    )));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn barricaded_role_refuses_prose_and_accepts_a_clean_json_verdict() {
    let dir = temp_dir("barricade");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("reviewer").unwrap().clone();
    let grant = narrow_grant(&engine, "reviewer", ModelTier::Frontier, 10);

    let prose_ctx = context(
        &engine,
        "reviewer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    let prose = ScriptedProvider::new(
        "scripted",
        vec![ProviderResponse::final_text(
            "I looked at the diff and it seems fine overall.",
            10,
            8,
        )],
    );
    let mut sink = CollectingSink::default();
    let error = run_builtin_loop(
        &engine,
        request(&engine, &profile, prose_ctx, grant, "review this"),
        &prose,
        &mut sink,
    )
    .unwrap_err();
    assert_eq!(
        error.refusal_reason(),
        Some(RefusalReason::MalformedBarricadeArtifact)
    );
    assert!(engine.ledger().rows().unwrap().iter().any(|row| {
        row.kind == RowKind::DeliveryRefused
            && row.reason.as_deref() == Some("malformed_barricade_artifact")
    }));

    let clean = r#"{
        "verdict": "PASS",
        "findings": [
            {"file": "src/lib.rs", "line": 4, "severity": "low",
             "invariant": "narrowing only", "repro": "cargo test"}
        ]
    }"#;
    let json_ctx = {
        let mut ctx = context(
            &engine,
            "reviewer",
            ModelTier::Frontier,
            FreehandMode::Off,
            ReceiptsMode::Full,
        );
        ctx.request_id = "req_builtin_json".into();
        ctx
    };
    let structured =
        ScriptedProvider::new("scripted", vec![ProviderResponse::final_text(clean, 10, 8)]);
    let mut sink = CollectingSink::default();
    let result = run_builtin_loop(
        &engine,
        request(&engine, &profile, json_ctx, grant, "review this"),
        &structured,
        &mut sink,
    )
    .unwrap();
    assert!(result.barricaded);
    let value: serde_json::Value = serde_json::from_str(&result.final_text).unwrap();
    assert_eq!(value["verdict"], json!("PASS"));
    assert_eq!(value["findings"][0]["severity"], json!("low"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn orchestrator_dispatch_runs_a_child_and_returns_its_output() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("orchestrator-dispatch");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("orchestrator").unwrap().clone();
    let grant = narrow_grant(&engine, "orchestrator", ModelTier::Frontier, 10);
    let ctx = context(
        &engine,
        "orchestrator",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Handle,
    );

    let script = dir.join("fake-dispatch.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '%s' '{\"status\":\"ok\",\"output\":\"implemented the change\"}'\n",
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script, permissions).unwrap();

    let dispatch = DispatchConfig {
        implementer: Some(DispatchTarget {
            harness: "morpheus".into(),
            model: "fake-model".into(),
            provider: None,
            base_url: None,
            api_key_env: None,
        }),
        tab: "main".into(),
        binary: Some(script),
        ..DispatchConfig::default()
    };

    let provider = ScriptedProvider::new(
        "scripted",
        vec![
            ProviderResponse::tool_use(
                "delegating",
                vec![ToolCall::new(
                    "d1",
                    "dispatch",
                    json!({"role": "implementer", "task": "implement the change"}),
                )],
                10,
                2,
            ),
            ProviderResponse::final_text("synthesized: implemented the change", 12, 3),
        ],
    );
    let req = request(&engine, &profile, ctx, grant, "implement the change")
        .with_dispatch(Some(dispatch));
    let mut sink = CollectingSink::default();
    let result = run_builtin_loop(&engine, req, &provider, &mut sink).unwrap();

    assert!(result.final_text.contains("implemented the change"));
    assert!(!result.barricaded);
    assert!(sink.events.iter().any(|event| matches!(
        event,
        BuiltinEvent::ToolCall { tool, .. } if tool == "dispatch"
    )));
    assert!(sink.events.iter().any(|event| matches!(
        event,
        BuiltinEvent::ToolResult { tool, is_error, .. } if tool == "dispatch" && !*is_error
    )));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn multi_turn_history_reaches_provider_with_stable_prefix() {
    use morpheus_runtime::{ContentBlock, Message, MessageRole};

    let dir = temp_dir("multi-turn-history");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier, 10);

    // Turn 1: empty history preserves exact single-turn behavior.
    let ctx1 = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Handle,
    );
    let provider1 = ScriptedProvider::new(
        "scripted",
        vec![ProviderResponse::final_text(
            "Noted: the secret codename is ZETA-9.",
            12,
            8,
        )],
    );
    let mut sink1 = CollectingSink::default();
    let turn1_prompt = "Remember the secret codename ZETA-9.";
    let res1 = run_builtin_loop(
        &engine,
        request(&engine, &profile, ctx1, grant, turn1_prompt),
        &provider1,
        &mut sink1,
    )
    .unwrap();
    assert_eq!(res1.final_text, "Noted: the secret codename is ZETA-9.");
    let reqs1 = provider1.requests();
    assert_eq!(reqs1.len(), 1);
    assert_eq!(
        reqs1[0].messages.len(),
        1,
        "empty history must keep exact single-turn behavior"
    );

    // Turn 2: pass Turn 1's user + assistant messages via `with_history`.
    let mut ctx2 = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Handle,
    );
    ctx2.request_id = "req_builtin_turn2".into();
    let history = vec![
        Message::user_text(turn1_prompt),
        Message::assistant_text(&res1.final_text),
    ];
    let provider2 = ScriptedProvider::new(
        "scripted",
        vec![ProviderResponse::final_text("The codename is ZETA-9.", 24, 6)],
    );
    let mut sink2 = CollectingSink::default();
    let turn2_prompt = "What was the secret codename?";
    let req2 =
        request(&engine, &profile, ctx2, grant, turn2_prompt).with_history(history.clone());
    let res2 = run_builtin_loop(&engine, req2, &provider2, &mut sink2).unwrap();
    assert_eq!(res2.final_text, "The codename is ZETA-9.");

    let reqs2 = provider2.requests();
    assert_eq!(reqs2.len(), 1);
    let sent = &reqs2[0].messages;
    assert_eq!(sent.len(), 3, "Turn 2 must see [turn1_user, turn1_assistant, turn2_user]");
    // Exact prefix stability for provider KV prompt caching.
    assert_eq!(sent[0], reqs1[0].messages[0]);
    assert_eq!(sent[1], history[1]);
    assert_eq!(sent[2].role, MessageRole::User);
    assert_eq!(sent[2].content, vec![ContentBlock::text(turn2_prompt)]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn multi_turn_history_with_handle_receipts_elides_stale_tool_results_cleanly() {
    use morpheus_runtime::{ContentBlock, Message, MessageRole};

    let dir = temp_dir("multi-turn-history-elision");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier, 10);
    let ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Handle,
    );

    let big_output = "x".repeat(20_000);
    let history = vec![
        Message::user_text("read huge.log"),
        Message::assistant_turn(
            "",
            &[ToolCall::new("old_c1", "read", json!({"path": "huge.log"}))],
        ),
        Message::tool_results(&[("old_c1".into(), big_output, false)]),
        Message::assistant_text("I read huge.log."),
        Message::user_text("turn 2"),
        Message::assistant_text("reply 2"),
        Message::user_text("turn 3"),
        Message::assistant_text("reply 3"),
        Message::user_text("turn 4"),
        Message::assistant_text("reply 4"),
    ];

    let provider = ScriptedProvider::new(
        "scripted",
        vec![ProviderResponse::final_text("still working cleanly", 30, 5)],
    );
    let mut sink = CollectingSink::default();
    let req = request(&engine, &profile, ctx, grant, "turn 5").with_history(history);
    let res = run_builtin_loop(&engine, req, &provider, &mut sink).unwrap();
    assert_eq!(res.final_text, "still working cleanly");
    assert!(
        res.elided_bytes >= 20_000,
        "stale tool output in prior history should elide cleanly under Handle receipts"
    );
    let sent = &provider.requests()[0].messages;
    assert_eq!(sent[0], Message::user_text("read huge.log"));
    assert_eq!(sent[2].role, MessageRole::Tool);
    match &sent[2].content[0] {
        ContentBlock::ToolResult { content, .. } => {
            assert!(
                content.contains("[receipt elided:"),
                "expected elided receipt stub, got: {content}"
            );
        }
        other => panic!("expected ToolResult, got {other:?}"),
    }
    assert_eq!(sent.last().unwrap(), &Message::user_text("turn 5"));

    let _ = std::fs::remove_dir_all(&dir);
}
