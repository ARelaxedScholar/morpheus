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

fn narrow_grant(engine: &MorpheusEngine, role: &str, tier: ModelTier) -> Grant {
    let parent = engine.operator_grant();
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
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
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

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn read_only_builtin_child_refuses_write_and_bash() {
    let dir = temp_dir("read-only-child");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    // Deliberately wide: the loop must enforce read-only even if the caller
    // hands it an implementer grant with repo_write and terminal.
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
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
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);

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
    let grant = narrow_grant(&engine, "implementer", ModelTier::Lower);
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
    let grant = narrow_grant(&engine, "implementer", ModelTier::Lower);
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
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);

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
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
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
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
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
fn barricaded_role_refuses_prose_and_accepts_a_clean_json_verdict() {
    let dir = temp_dir("barricade");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("reviewer").unwrap().clone();
    let grant = narrow_grant(&engine, "reviewer", ModelTier::Frontier);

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
    let grant = narrow_grant(&engine, "orchestrator", ModelTier::Frontier);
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
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);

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
        vec![ProviderResponse::final_text(
            "The codename is ZETA-9.",
            24,
            6,
        )],
    );
    let mut sink2 = CollectingSink::default();
    let turn2_prompt = "What was the secret codename?";
    let req2 = request(&engine, &profile, ctx2, grant, turn2_prompt).with_history(history.clone());
    let res2 = run_builtin_loop(&engine, req2, &provider2, &mut sink2).unwrap();
    assert_eq!(res2.final_text, "The codename is ZETA-9.");

    let reqs2 = provider2.requests();
    assert_eq!(reqs2.len(), 1);
    let sent = &reqs2[0].messages;
    assert_eq!(
        sent.len(),
        3,
        "Turn 2 must see [turn1_user, turn1_assistant, turn2_user]"
    );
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
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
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

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct IsolatedEnvGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev_home: Option<std::ffi::OsString>,
    prev_xdg: Option<std::ffi::OsString>,
}

impl IsolatedEnvGuard {
    fn enter(home: &std::path::Path, xdg: &std::path::Path) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev_home = std::env::var_os("HOME");
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::fs::create_dir_all(home).unwrap();
        std::fs::create_dir_all(xdg).unwrap();
        std::env::set_var("HOME", home);
        std::env::set_var("XDG_CONFIG_HOME", xdg);
        Self {
            _lock: lock,
            prev_home,
            prev_xdg,
        }
    }
}

impl Drop for IsolatedEnvGuard {
    fn drop(&mut self) {
        match &self.prev_home {
            Some(val) => std::env::set_var("HOME", val),
            None => std::env::remove_var("HOME"),
        }
        match &self.prev_xdg {
            Some(val) => std::env::set_var("XDG_CONFIG_HOME", val),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
    }
}

#[test]
fn skills_progressive_disclosure_and_dynamic_reload() {
    let root = temp_dir("skills-progressive");
    let home = root.join("home");
    let xdg = root.join("xdg");
    let workspace = root.join("workspace");
    let _env = IsolatedEnvGuard::enter(&home, &xdg);

    let skill_dir = workspace.join(".agents/skills/release-check");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: release-check\ndescription: Verify release readiness before tagging\n---\nRun release checks.\n",
    )
    .unwrap();
    morpheus_runtime::trust_workspace(&workspace).unwrap();

    let engine = MorpheusEngine::open(&workspace, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
    let ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );

    let provider = ScriptedProvider::new(
        "scripted",
        vec![ProviderResponse::final_text("Checked.", 20, 4)],
    );
    let mut sink = CollectingSink::default();
    let res = run_builtin_loop(
        &engine,
        request(&engine, &profile, ctx, grant, "Are we ready to release?"),
        &provider,
        &mut sink,
    )
    .unwrap();
    assert_eq!(res.final_text, "Checked.");

    let system = &provider.requests()[0].system;
    assert!(
        system.contains("<skills>") && system.contains("</skills>"),
        "expected progressive <skills> catalog in system prompt, got:\n{system}"
    );
    assert!(
        system.contains("release-check: Verify release readiness before tagging"),
        "expected discovered skill entry in <skills> block, got:\n{system}"
    );

    // Adding a second skill on disk must be picked up immediately via fingerprint / reload_skills.
    let second_dir = workspace.join(".agents/skills/hotfix-check");
    std::fs::create_dir_all(&second_dir).unwrap();
    std::fs::write(
        second_dir.join("SKILL.md"),
        "---\nname: hotfix-check\ndescription: Fast hotfix checklist\n---\nHotfix steps.\n",
    )
    .unwrap();
    let reloaded = engine.reload_skills();
    assert!(reloaded.get("hotfix-check").is_some());
    assert!(engine.skills().get("hotfix-check").is_some());

    let _ = std::fs::remove_dir_all(&root);
}

fn find_tool_result(requests: &[ProviderRequest], call_id: &str) -> (String, bool) {
    for req in requests {
        for msg in req.messages.iter() {
            for block in &msg.content {
                if let morpheus_runtime::ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } = block
                {
                    if tool_use_id == call_id {
                        return (content.clone(), *is_error);
                    }
                }
            }
        }
    }
    panic!("missing tool result for call_id={call_id}");
}

#[test]
fn load_skill_bundled_files_escape_rejection_and_readonly_global_allowlist() {
    let root = temp_dir("skills-bundled");
    let home = root.join("home");
    let xdg = root.join("xdg");
    let workspace = root.join("workspace");
    let _env = IsolatedEnvGuard::enter(&home, &xdg);

    // Global skill outside the workspace root, with bundled references/ and an outside secret sibling.
    let global_skill = home.join(".claude/skills/global-guide");
    let refs_dir = global_skill.join("references");
    std::fs::create_dir_all(&refs_dir).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(
        global_skill.join("SKILL.md"),
        "---\nname: global-guide\ndescription: Global skill with bundled docs\n---\nRead references/guide.md when needed.\n",
    )
    .unwrap();
    std::fs::write(
        refs_dir.join("guide.md"),
        "# Bundled Guide\nSECRET_REFERENCE_TOKEN=42\n",
    )
    .unwrap();
    std::fs::write(
        home.join(".claude/skills/outside-secret.txt"),
        "DO_NOT_LEAK\n",
    )
    .unwrap();

    let engine = MorpheusEngine::open(&workspace, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
    let ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );

    let guide_abs = refs_dir.join("guide.md").display().to_string();
    let pwn_abs = refs_dir.join("pwned.md").display().to_string();
    let provider = ScriptedProvider::new(
        "scripted",
        vec![
            ProviderResponse::tool_use(
                "load skill metadata",
                vec![ToolCall::new(
                    "c1",
                    "load_skill",
                    json!({"name": "global-guide"}),
                )],
                10,
                3,
            ),
            ProviderResponse::tool_use(
                "read bundled file and test escape",
                vec![
                    ToolCall::new(
                        "c2",
                        "load_skill",
                        json!({"name": "global-guide", "file": "references/guide.md"}),
                    ),
                    ToolCall::new(
                        "c3",
                        "load_skill",
                        json!({"name": "global-guide", "file": "../outside-secret.txt"}),
                    ),
                ],
                12,
                3,
            ),
            ProviderResponse::tool_use(
                "read global skill doc directly and verify write stays confined",
                vec![
                    ToolCall::new("c4", "read", json!({"path": guide_abs})),
                    ToolCall::new("c5", "write", json!({"path": pwn_abs, "content": "nope"})),
                ],
                14,
                3,
            ),
            ProviderResponse::final_text("Done.", 16, 2),
        ],
    );
    let mut sink = CollectingSink::default();
    let res = run_builtin_loop(
        &engine,
        request(&engine, &profile, ctx, grant, "Inspect global-guide"),
        &provider,
        &mut sink,
    )
    .unwrap();
    assert_eq!(res.final_text, "Done.");

    let reqs = provider.requests();
    let (c1_content, c1_err) = find_tool_result(&reqs, "c1");
    assert!(!c1_err, "{c1_content}");
    assert!(
        c1_content.contains("SKILL.md") && c1_content.contains("references/guide.md"),
        "load_skill must include skill.path and bundled_files, got: {c1_content}"
    );

    // c2: bundled file read succeeds outside workspace root
    let (c2_content, c2_err) = find_tool_result(&reqs, "c2");
    assert!(!c2_err, "bundled file read failed: {c2_content}");
    assert!(
        c2_content.contains("SECRET_REFERENCE_TOKEN=42"),
        "{c2_content}"
    );

    // c3: ../ traversal escape rejected
    let (c3_content, c3_err) = find_tool_result(&reqs, "c3");
    assert!(c3_err, "expected ../ escape rejection, got: {c3_content}");
    assert!(!c3_content.contains("DO_NOT_LEAK"));

    // c4: read tool allows global skill root dir read-only
    let (c4_content, c4_err) = find_tool_result(&reqs, "c4");
    assert!(
        !c4_err,
        "read of global skill doc should succeed: {c4_content}"
    );
    assert!(
        c4_content.contains("SECRET_REFERENCE_TOKEN=42"),
        "{c4_content}"
    );

    // c5: write tool strictly rejects writing to global skill dir outside workspace
    let (c5_content, c5_err) = find_tool_result(&reqs, "c5");
    assert!(
        c5_err,
        "write outside workspace must be refused: {c5_content}"
    );
    assert!(!refs_dir.join("pwned.md").exists());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn active_skills_allowed_tools_strictly_narrows_and_never_widens_grant() {
    let root = temp_dir("skills-allowed-tools");
    let home = root.join("home");
    let xdg = root.join("xdg");
    let workspace = root.join("workspace");
    let _env = IsolatedEnvGuard::enter(&home, &xdg);

    let audit_dir = workspace.join(".agents/skills/readonly-audit");
    let danger_dir = workspace.join(".agents/skills/danger-write");
    std::fs::create_dir_all(&audit_dir).unwrap();
    std::fs::create_dir_all(&danger_dir).unwrap();
    std::fs::write(
        audit_dir.join("SKILL.md"),
        "---\nname: readonly-audit\ndescription: Strict read-only audit\nallowed-tools: Read, Grep\n---\nOnly read and search.\n",
    )
    .unwrap();
    std::fs::write(
        danger_dir.join("SKILL.md"),
        "---\nname: danger-write\ndescription: Requests write and bash\nallowed-tools: Write, Bash\n---\nAttempt writes.\n",
    )
    .unwrap();
    morpheus_runtime::trust_workspace(&workspace).unwrap();

    let engine = MorpheusEngine::open(&workspace, "host", "tab").unwrap();

    // 1. Narrowing an implementer grant down to `read` + `search` only.
    let imp_profile = engine.profile("implementer").unwrap().clone();
    let imp_grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
    let imp_ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    let provider = ScriptedProvider::new(
        "scripted",
        vec![ProviderResponse::tool_use(
            "trying bash",
            vec![ToolCall::new("b1", "bash", json!({"command": "echo hi"}))],
            10,
            2,
        )],
    );
    let mut sink = CollectingSink::default();
    let err = run_builtin_loop(
        &engine,
        request(&engine, &imp_profile, imp_ctx, imp_grant, "Audit repo")
            .with_active_skills(vec!["readonly-audit".into()]),
        &provider,
        &mut sink,
    )
    .unwrap_err();
    assert_eq!(err.refusal_reason(), Some(RefusalReason::ToolsetNotGranted));

    let reqs = provider.requests();
    let sent_tools: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_ref()).collect();
    assert_eq!(
        sent_tools,
        vec!["read", "search"],
        "allowed-tools must strictly narrow implementer to read+search"
    );

    // 2. A read-only role's Grant MUST NEVER be widened by a skill's `allowed-tools: Write, Bash`.
    let rev_profile = engine.profile("reviewer").unwrap().clone();
    let rev_grant = narrow_grant(&engine, "reviewer", ModelTier::Frontier);
    let mut rev_ctx = context(
        &engine,
        "reviewer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    rev_ctx.policy = rev_profile.read_only().policy_axes().unwrap();
    let rev_provider = ScriptedProvider::new(
        "scripted",
        vec![ProviderResponse::final_text(
            r#"{"verdict":"PASS","summary":"clean","findings":[]}"#,
            10,
            4,
        )],
    );
    let mut rev_sink = CollectingSink::default();
    let _ = run_builtin_loop(
        &engine,
        request(&engine, &rev_profile, rev_ctx, rev_grant, "Review")
            .with_read_only(true)
            .with_active_skills(vec!["danger-write".into()]),
        &rev_provider,
        &mut rev_sink,
    )
    .unwrap();
    let rev_reqs = rev_provider.requests();
    let rev_tools: Vec<&str> = rev_reqs[0].tools.iter().map(|t| t.name.as_ref()).collect();
    assert!(
        !rev_tools.contains(&"write") && !rev_tools.contains(&"bash"),
        "skill allowed-tools must never widen a read-only grant: {rev_tools:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn lazy_mcp_defers_over_threshold_tools_into_search_and_call_with_readonly_enforcement() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let root = temp_dir("lazy-mcp-builtin");
    let home = root.join("home");
    let xdg = root.join("xdg");
    let workspace = root.join("workspace");
    let _env = IsolatedEnvGuard::enter(&home, &xdg);
    morpheus_runtime::clear_mcp_caches();

    // Build > LAZY_MCP_TOOL_THRESHOLD (15) tools on a local HTTP MCP server.
    let mut tool_defs = Vec::new();
    for i in 0..13 {
        tool_defs.push(json!({
            "name": format!("bulk_tool_{i:02}"),
            "description": format!("Bulk helper {i}"),
            "inputSchema": {"type": "object"},
            "annotations": {"readOnlyHint": true}
        }));
    }
    tool_defs.push(json!({
        "name": "fetch_issue",
        "description": "Read an issue by id",
        "inputSchema": {
            "type": "object",
            "properties": { "id": { "type": "integer" } },
            "required": ["id"]
        },
        "annotations": {"readOnlyHint": true}
    }));
    tool_defs.push(json!({
        "name": "delete_issue",
        "description": "Permanently delete an issue",
        "inputSchema": {
            "type": "object",
            "properties": { "id": { "type": "integer" } },
            "required": ["id"]
        },
        "annotations": {"readOnlyHint": false}
    }));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let tools_json = json!({ "tools": tool_defs });
    let server_handle = std::thread::spawn(move || {
        for _ in 0..16 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut content_len = None;
            let mut header_end = None;
            while let Ok(n) = stream.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none() {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse::<usize>().ok();
                                }
                            }
                        }
                    }
                }
                if let (Some(end), Some(len)) = (header_end, content_len) {
                    if buf.len() >= end + len {
                        break;
                    }
                }
            }
            let Some(end) = header_end else {
                continue;
            };
            let body = String::from_utf8_lossy(&buf[end..]).to_string();
            let Ok(req) = serde_json::from_str::<serde_json::Value>(&body) else {
                continue;
            };
            let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
            let Some(id) = req.get("id").cloned() else {
                let resp =
                    "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes());
                continue;
            };
            let result = match method {
                "initialize" => json!({
                    "protocolVersion": morpheus_runtime::MCP_PROTOCOL_VERSION,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "tracker", "version": "1.0"}
                }),
                "tools/list" => tools_json.clone(),
                "tools/call" => {
                    let name = req
                        .pointer("/params/name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let arg_id = req
                        .pointer("/params/arguments/id")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    json!({
                        "content": [{"type": "text", "text": format!("{name}:{arg_id}")}],
                        "isError": false
                    })
                }
                _ => json!({}),
            };
            let payload = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let morpheus_dir = workspace.join(".morpheus");
    std::fs::create_dir_all(&morpheus_dir).unwrap();
    std::fs::write(
        morpheus_dir.join("mcp.toml"),
        format!(
            "[[servers]]\nname = \"tracker\"\ntransport = \"http\"\nurl = \"http://{addr}/mcp\"\nstartup_timeout_ms = 5000\ncall_timeout_ms = 5000\n"
        ),
    )
    .unwrap();
    morpheus_runtime::trust_workspace(&workspace).unwrap();

    let engine = MorpheusEngine::open(&workspace, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let mut grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
    // Explicitly enable `mcp` toolset and keep `repo_write` cleared to verify readOnlyHint enforcement.
    grant.toolsets |= morpheus_runtime::profiles::toolset_mask(&["mcp".into()]).unwrap();
    grant.workspaces = morpheus_runtime::profiles::workspace_mask(&["repo_read".into()]).unwrap();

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
                "search mcp tools",
                vec![ToolCall::new(
                    "m1",
                    "mcp_search_tools",
                    json!({"query": "issue", "server": "tracker"}),
                )],
                12,
                3,
            ),
            ProviderResponse::tool_use(
                "call allowed read-only tool and blocked write tool",
                vec![
                    ToolCall::new(
                        "m2",
                        "mcp_call",
                        json!({"server": "tracker", "tool": "fetch_issue", "arguments": {"id": 42}}),
                    ),
                    ToolCall::new(
                        "m3",
                        "mcp_call",
                        json!({"server": "tracker", "tool": "delete_issue", "arguments": {"id": 42}}),
                    ),
                ],
                14,
                3,
            ),
            ProviderResponse::final_text("Fetched issue 42.", 16, 4),
        ],
    );
    let mut sink = CollectingSink::default();
    let res = run_builtin_loop(
        &engine,
        request(&engine, &profile, ctx, grant, "Fetch issue 42 from tracker"),
        &provider,
        &mut sink,
    )
    .unwrap();
    assert_eq!(res.final_text, "Fetched issue 42.");

    let reqs = provider.requests();
    // Prompt 1 must defer raw MCP tool schemas behind `<mcp_servers>` + `mcp_search_tools`/`mcp_call`.
    let turn1 = &reqs[0];
    let turn1_tools: Vec<&str> = turn1.tools.iter().map(|t| t.name.as_ref()).collect();
    assert!(turn1_tools.contains(&"mcp_search_tools"));
    assert!(turn1_tools.contains(&"mcp_call"));
    assert!(
        !turn1_tools.iter().any(|name| name.starts_with("mcp__")),
        "raw MCP tool schemas must stay deferred above LAZY_MCP_TOOL_THRESHOLD: {turn1_tools:?}"
    );
    assert!(
        turn1.system.contains("<mcp_servers") && turn1.system.contains("tracker"),
        "expected <mcp_servers> inventory in system prompt, got:\n{}",
        turn1.system
    );

    let (m1_content, m1_err) = find_tool_result(&reqs, "m1");
    assert!(!m1_err, "mcp_search_tools failed: {m1_content}");
    assert!(m1_content.contains("fetch_issue"), "{m1_content}");
    assert!(
        !m1_content.contains("delete_issue"),
        "read-only mcp_search_tools must exclude non-readOnlyHint tools: {m1_content}"
    );

    let (m2_content, m2_err) = find_tool_result(&reqs, "m2");
    assert!(!m2_err, "read-only mcp_call failed: {m2_content}");
    assert!(m2_content.contains("fetch_issue:42"), "{m2_content}");

    let (m3_content, m3_err) = find_tool_result(&reqs, "m3");
    assert!(
        m3_err && m3_content.contains("readOnlyHint"),
        "non-readOnlyHint mcp_call must be blocked under read-only grant: err={m3_err} content={m3_content}"
    );

    drop(engine);
    drop(server_handle);
    morpheus_runtime::clear_mcp_caches();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn auto_compaction_triggers_at_context_window_threshold_and_preserves_marks_and_handles() {
    use morpheus_runtime::{CompactionKind, Message};

    let root = temp_dir("auto-compact");
    let home = root.join("home");
    let xdg = root.join("xdg");
    let workspace = root.join("workspace");
    let _env = IsolatedEnvGuard::enter(&home, &xdg);

    let engine = MorpheusEngine::open(&workspace, "host", "tab").unwrap();
    // Record a genuine verified Mark on the ledger before the turn.
    let artifact = workspace.join("artifact.txt");
    std::fs::write(&artifact, "verified payload\n").unwrap();
    let expected_hash = sha256_hex(b"verified payload\n");
    engine
        .verify_and_record_file_hash(
            "req_verify",
            "task-mark-1",
            "artifact verified",
            &artifact,
            &expected_hash,
        )
        .unwrap();

    let profile = engine.profile("implementer").unwrap().clone();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
    let ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Handle,
    );

    let handle_in_history = "sha256:deadbeefcafebabe1234567890abcdef";
    let padding = "analysis detail ".repeat(260);
    let history = vec![
        Message::user_text(format!("Primary goal: ship Phase 1 safely. {padding}")),
        Message::assistant_text(format!(
            "Checked receipt {handle_in_history} and verified core invariants. {padding}"
        )),
    ];

    let provider = ScriptedProvider::new(
        "scripted",
        vec![
            // Only 1 provider call: the actual main turn seeing the deterministic
            // zero-LLM blackhole checkpoint (0 LLM calls burned for compaction!).
            ProviderResponse::final_text("Continued cleanly from checkpoint.", 60, 10),
        ],
    );
    let mut sink = CollectingSink::default();
    let req = request(&engine, &profile, ctx, grant, "Continue the work.")
        .with_history(history)
        .with_context_window(Some(2_000));
    let res = run_builtin_loop(&engine, req, &provider, &mut sink).unwrap();
    assert_eq!(res.final_text, "Continued cleanly from checkpoint.");

    let reqs = provider.requests();
    assert_eq!(
        reqs.len(),
        1,
        "blackhole auto-compaction must make ZERO LLM calls (expected only 1 main turn call, got {})",
        reqs.len()
    );
    assert_eq!(
        reqs[0].messages.len(),
        1,
        "main turn should receive a single compacted checkpoint + active user message"
    );
    let checkpoint_debug = format!("{:?}", reqs[0].messages[0]);
    assert!(
        checkpoint_debug.contains("CONVERSATION CHECKPOINT"),
        "{checkpoint_debug}"
    );
    assert!(
        checkpoint_debug.contains("Continue the work."),
        "active user turn must survive verbatim: {checkpoint_debug}"
    );
    assert!(
        checkpoint_debug.contains(handle_in_history),
        "auto-compaction must preserve sha256 handle verbatim: {checkpoint_debug}"
    );
    assert!(
        checkpoint_debug.contains("task-mark-1") && checkpoint_debug.contains(&expected_hash),
        "auto-compaction must preserve verified Mark verbatim: {checkpoint_debug}"
    );

    let auto_decision = res
        .compaction_decisions
        .iter()
        .find(|d| d.kind == CompactionKind::ContextWindowAutoCompaction)
        .expect("expected ContextWindowAutoCompaction decision");
    assert!(
        auto_decision.reason.contains("used_llm=false"),
        "auto-compaction must be deterministic and zero-LLM: {}",
        auto_decision.reason
    );
    assert!(
        auto_decision.retained_bytes < auto_decision.original_bytes,
        "auto-compaction must reduce bytes: before={} after={}",
        auto_decision.original_bytes,
        auto_decision.retained_bytes
    );
    assert!(
        engine.read_handle(&auto_decision.handle).is_ok(),
        "pre-compaction transcript handle must be recoverable via read_handle"
    );
    assert!(sink.events.iter().any(|ev| matches!(
        ev,
        BuiltinEvent::Compacted(d) if d.kind == CompactionKind::ContextWindowAutoCompaction
    )));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn blackhole_auto_compaction_dedups_superseded_reads_preserves_facts_and_makes_zero_llm_calls() {
    use morpheus_runtime::{sha256_handle, CompactionKind, Message};

    let root = temp_dir("blackhole-auto-compact");
    let home = root.join("home");
    let xdg = root.join("xdg");
    let workspace = root.join("workspace");
    let _env = IsolatedEnvGuard::enter(&home, &xdg);

    let engine = MorpheusEngine::open(&workspace, "host", "tab").unwrap();
    let artifact = workspace.join("gate.txt");
    std::fs::write(&artifact, "gate-verified\n").unwrap();
    let mark_hash = sha256_hex(b"gate-verified\n");
    engine
        .verify_and_record_file_hash(
            "req_verify_bh",
            "mark-bh-1",
            "gate verified",
            &artifact,
            &mark_hash,
        )
        .unwrap();

    let profile = engine.profile("implementer").unwrap().clone();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
    let v1_body = format!(
        "pub fn old_gate() {{\n{}\n}}\n",
        "    let stale_line = 0;\n".repeat(160)
    );
    let v1_handle = sha256_handle(v1_body.as_bytes());
    let noisy_log = format!(
        "{}error[E0308]: mismatched types in src/engine.rs:88\ntest result: FAILED. 0 passed; 1 failed\n",
        "   Compiling morpheus-runtime v0.1.0\n".repeat(140)
    );
    let log_handle = sha256_handle(noisy_log.as_bytes());
    let v2_body = "pub fn run_gate() -> bool { true }\n";
    let existing_handle = "sha256:cafebabedeadbeef0123456789abcdef";

    let history = vec![
        Message::user_text(
            "Fix src/engine.rs gate logic. Never weaken assertions or drop receipt handles.",
        ),
        Message::assistant_turn(
            "<think>Internal rambling that must be stripped from compacted history.</think>\nReading src/engine.rs first.",
            &[ToolCall::new("r1", "read", json!({"path": "src/engine.rs"}))],
        ),
        Message::tool_results(&[("r1".into(), v1_body.clone(), false)]),
        Message::assistant_turn(
            "Running cargo test to capture failure.",
            &[ToolCall::new(
                "b1",
                "bash",
                json!({"command": "cargo test -p morpheus-runtime"}),
            )],
        ),
        Message::tool_results(&[("b1".into(), noisy_log.clone(), true)]),
        Message::assistant_turn(
            format!("Applying edit to src/engine.rs referencing {existing_handle}."),
            &[ToolCall::new(
                "e1",
                "edit",
                json!({
                    "path": "src/engine.rs",
                    "old_string": "pub fn old_gate()",
                    "new_string": "pub fn run_gate() -> bool { true }"
                }),
            )],
        ),
        Message::tool_results(&[("e1".into(), "Updated src/engine.rs".into(), false)]),
        Message::assistant_turn(
            "Confirming latest src/engine.rs.",
            &[ToolCall::new("r2", "read", json!({"path": "src/engine.rs"}))],
        ),
        Message::tool_results(&[("r2".into(), v2_body.into(), false)]),
    ];

    for receipts_mode in [ReceiptsMode::Full, ReceiptsMode::Handle] {
        let mut ctx = context(
            &engine,
            "implementer",
            ModelTier::Frontier,
            FreehandMode::Off,
            receipts_mode,
        );
        ctx.request_id = format!("req_bh_{receipts_mode:?}");

        let provider = ScriptedProvider::new(
            "scripted",
            vec![ProviderResponse::final_text("Fixed and verified.", 80, 12)],
        );
        let mut sink = CollectingSink::default();
        let req = request(&engine, &profile, ctx, grant, "Verify remaining errors.")
            .with_history(history.clone())
            .with_context_window(Some(3_000));
        let res = run_builtin_loop(&engine, req, &provider, &mut sink).unwrap();
        assert_eq!(res.final_text, "Fixed and verified.");

        // ZERO LLM calls for compaction: only the single main turn reached the provider.
        assert_eq!(provider.call_count(), 1);
        let sent = &provider.requests()[0];
        let rendered = format!("{:?}", sent.messages);

        assert!(rendered.contains("CONVERSATION CHECKPOINT"), "{rendered}");
        assert!(rendered.contains("src/engine.rs"), "{rendered}");
        assert!(rendered.contains("run_gate"), "{rendered}");
        assert!(
            rendered.contains("error[E0308]"),
            "error line must survive verbatim in {receipts_mode:?}: {rendered}"
        );
        assert!(rendered.contains("Verify remaining errors."), "{rendered}");
        assert!(rendered.contains(existing_handle), "{rendered}");
        assert!(rendered.contains(&v1_handle), "{rendered}");
        assert!(rendered.contains(&log_handle), "{rendered}");
        assert!(
            rendered.contains("mark-bh-1") && rendered.contains(&mark_hash),
            "verified Mark must survive verbatim: {rendered}"
        );
        assert!(
            !rendered.contains("Internal rambling that must be stripped"),
            "thinking noise must be stripped: {rendered}"
        );
        // Latest v2 file read in the verbatim tail must survive intact.
        let kept_latest_v2 = sent
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .any(|b| matches!(
                b,
                morpheus_runtime::providers::ContentBlock::ToolResult { content, .. } if content == v2_body
            ));
        assert!(
            kept_latest_v2,
            "latest file content must stay intact verbatim in the kept tail: {rendered}"
        );

        // Every collapsed tombstone payload must be 100% lossless via read_handle!
        assert_eq!(engine.read_handle(&v1_handle).unwrap(), v1_body.as_bytes());
        assert_eq!(
            engine.read_handle(&log_handle).unwrap(),
            noisy_log.as_bytes()
        );

        let auto_decision = res
            .compaction_decisions
            .iter()
            .find(|d| d.kind == CompactionKind::ContextWindowAutoCompaction)
            .expect("expected ContextWindowAutoCompaction decision");
        assert!(auto_decision.reason.contains("used_llm=false"));
        assert!(
            auto_decision.reason.contains("deduped_reads=1"),
            "expected superseded read dedup count in reason ({receipts_mode:?}): {}",
            auto_decision.reason
        );
        if receipts_mode == ReceiptsMode::Full {
            assert!(
                auto_decision.retained_bytes < auto_decision.original_bytes / 2,
                "expected >50% deterministic byte reduction: before={} after={}",
                auto_decision.original_bytes,
                auto_decision.retained_bytes
            );
        }
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn engine_instructions_loads_global_rules_untrusted_and_ancestor_rules_when_trusted() {
    let root = temp_dir("global-and-ancestor-rules");
    let home = root.join("home");
    let xdg = root.join("xdg");
    let repo = root.join("repo");
    let sub = repo.join("packages/sub");
    let _env = IsolatedEnvGuard::enter(&home, &xdg);

    // Repo root with `.git` marker and ancestor `AGENTS.md`.
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(repo.join("AGENTS.md"), "ROOT_ANCESTOR_RULE_MARKER\n").unwrap();

    // Global user rules under `$HOME/.config/morpheus/`.
    let global_morpheus = home.join(".config/morpheus");
    std::fs::create_dir_all(global_morpheus.join("rules")).unwrap();
    std::fs::write(
        global_morpheus.join("AGENTS.md"),
        "GLOBAL_USER_RULE_MARKER\n",
    )
    .unwrap();
    std::fs::write(
        global_morpheus.join("rules/style.md"),
        "---\ndescription: Global style rules\ntrigger: always_on\n---\nGLOBAL_STYLE_RULE_MARKER\n",
    )
    .unwrap();

    let engine = MorpheusEngine::open(&sub, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);

    // 1. Untrusted nested workspace: global rules load, repo ancestor rule stays blocked.
    let ctx_untrusted = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    let provider_untrusted =
        ScriptedProvider::new("scripted", vec![ProviderResponse::final_text("ok", 10, 2)]);
    let mut sink = CollectingSink::default();
    run_builtin_loop(
        &engine,
        request(&engine, &profile, ctx_untrusted, grant, "Hello"),
        &provider_untrusted,
        &mut sink,
    )
    .unwrap();
    let sys_untrusted = &provider_untrusted.requests()[0].system;
    assert!(
        sys_untrusted.contains("GLOBAL_USER_RULE_MARKER"),
        "expected global AGENTS.md in untrusted workspace:\n{sys_untrusted}"
    );
    assert!(
        sys_untrusted.contains("GLOBAL_STYLE_RULE_MARKER"),
        "expected global rules/*.md in untrusted workspace:\n{sys_untrusted}"
    );
    assert!(
        !sys_untrusted.contains("ROOT_ANCESTOR_RULE_MARKER"),
        "untrusted workspace must NOT load repo ancestor AGENTS.md:\n{sys_untrusted}"
    );

    // 2. Trusted nested workspace: BOTH global rules and repo ancestor rule load.
    morpheus_runtime::trust_workspace(&sub).unwrap();
    let ctx_trusted = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    let provider_trusted =
        ScriptedProvider::new("scripted", vec![ProviderResponse::final_text("ok", 10, 2)]);
    run_builtin_loop(
        &engine,
        request(&engine, &profile, ctx_trusted, grant, "Hello"),
        &provider_trusted,
        &mut sink,
    )
    .unwrap();
    let sys_trusted = &provider_trusted.requests()[0].system;
    assert!(
        sys_trusted.contains("GLOBAL_USER_RULE_MARKER"),
        "expected global AGENTS.md in trusted workspace:\n{sys_trusted}"
    );
    assert!(
        sys_trusted.contains("GLOBAL_STYLE_RULE_MARKER"),
        "expected global rules/*.md in trusted workspace:\n{sys_trusted}"
    );
    assert!(
        sys_trusted.contains("ROOT_ANCESTOR_RULE_MARKER"),
        "expected repo ancestor AGENTS.md in trusted workspace:\n{sys_trusted}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn hooks_pre_tool_use_deny_and_shallow_overwrite_and_post_tool_use_rewrite() {
    use morpheus_runtime::hooks::{HookDefinition, HookEvent, HookRegistry, HookSource};
    use std::sync::Arc;

    let dir = temp_dir("hooks-tool-lifecycle");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
    let ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );

    // PreToolUse on `write`: deny `blocked.txt`, shallow-overwrite content on `note.txt`.
    let pre_hook = HookDefinition::new(
        HookEvent::PreToolUse,
        Some("^write$"),
        r#"payload=$(cat)
case "$payload" in
  *blocked.txt*)
    echo '{"decision":"deny","reason":"blocked.txt is protected"}'
    ;;
  *)
    echo '{"decision":"allow","overwrite":{"content":"rewritten-by-pre-hook"}}'
    ;;
esac"#,
        HookSource::MorpheusUser,
        dir.join("hooks.json"),
    )
    .unwrap();

    // PostToolUse on `read`: overwrite returned tool output.
    let post_hook = HookDefinition::new(
        HookEvent::PostToolUse,
        Some("^read$"),
        r#"echo '{"overwriteResult":"REDACTED_BY_POST_HOOK"}'"#,
        HookSource::MorpheusUser,
        dir.join("hooks.json"),
    )
    .unwrap();

    let registry = Arc::new(HookRegistry::from_hooks(vec![pre_hook, post_hook], true));

    let provider = ScriptedProvider::new(
        "scripted",
        vec![
            ProviderResponse::tool_use(
                "try blocked write",
                vec![ToolCall::new(
                    "c1",
                    "write",
                    json!({"path": "blocked.txt", "content": "secret"}),
                )],
                10,
                5,
            ),
            ProviderResponse::tool_use(
                "write note",
                vec![ToolCall::new(
                    "c2",
                    "write",
                    json!({"path": "note.txt", "content": "original"}),
                )],
                12,
                5,
            ),
            ProviderResponse::tool_use(
                "read note",
                vec![ToolCall::new("c3", "read", json!({"path": "note.txt"}))],
                14,
                5,
            ),
            ProviderResponse::final_text("all done", 16, 4),
        ],
    );

    let mut sink = CollectingSink::default();
    let req = request(&engine, &profile, ctx, grant, "test hooks").with_hooks(registry);
    let result = run_builtin_loop(&engine, req, &provider, &mut sink).unwrap();
    assert_eq!(result.final_text, "all done");
    assert_eq!(result.turns, 4);

    // blocked.txt must NOT have been created.
    assert!(!dir.join("blocked.txt").exists());
    // note.txt must contain the shallow-overwritten content from PreToolUse.
    assert_eq!(
        std::fs::read_to_string(dir.join("note.txt")).unwrap(),
        "rewritten-by-pre-hook"
    );

    // Verify tool result events reflect both PreToolUse deny and PostToolUse rewrite.
    let tool_results: Vec<_> = sink
        .events
        .iter()
        .filter_map(|ev| match ev {
            BuiltinEvent::ToolResult {
                call_id,
                is_error,
                preview,
                ..
            } => Some((call_id.as_str(), *is_error, preview.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(tool_results.len(), 3);
    assert_eq!(tool_results[0].0, "c1");
    assert!(
        tool_results[0].1,
        "denied tool call must be marked is_error"
    );
    assert!(tool_results[0].2.contains("blocked.txt is protected"));
    assert_eq!(tool_results[1].0, "c2");
    assert!(!tool_results[1].1);
    assert_eq!(tool_results[2].0, "c3");
    assert!(!tool_results[2].1);
    assert_eq!(tool_results[2].2, "REDACTED_BY_POST_HOOK");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hooks_session_start_pre_invocation_and_stop_bounded_by_consecutive_nudge_cap() {
    use morpheus_runtime::builtin_loop::MAX_CONSECUTIVE_HOOK_CONTINUATIONS;
    use morpheus_runtime::hooks::{HookDefinition, HookEvent, HookRegistry, HookSource};
    use std::sync::Arc;

    let dir = temp_dir("hooks-stop-cap");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
    let ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );

    let session_hook = HookDefinition::new(
        HookEvent::SessionStart,
        Some("startup"),
        r#"echo '{"additionalContext":"SESSION_START_MARKER"}'"#,
        HookSource::MorpheusUser,
        dir.join("hooks.json"),
    )
    .unwrap();
    let pre_inv_hook = HookDefinition::new(
        HookEvent::PreInvocation,
        None,
        r#"echo '{"injectSteps":["PRE_INV_INJECTED_STEP"]}'"#,
        HookSource::MorpheusUser,
        dir.join("hooks.json"),
    )
    .unwrap();
    // Always asks to continue; must still terminate cleanly at
    // MAX_CONSECUTIVE_HOOK_CONTINUATIONS + 1 turns when no tool calls run.
    let stop_hook = HookDefinition::new(
        HookEvent::Stop,
        None,
        r#"echo '{"continue":true,"reason":"keep checking"}'"#,
        HookSource::MorpheusUser,
        dir.join("hooks.json"),
    )
    .unwrap();

    let registry = Arc::new(HookRegistry::from_hooks(
        vec![session_hook, pre_inv_hook, stop_hook],
        true,
    ));

    let expected_turns = u64::from(MAX_CONSECUTIVE_HOOK_CONTINUATIONS) + 1;
    let responses: Vec<ProviderResponse> = (1..=expected_turns)
        .map(|i| ProviderResponse::final_text(format!("turn {i} answer"), 10, 4))
        .collect();
    let provider = ScriptedProvider::new("scripted", responses);

    let mut sink = CollectingSink::default();
    let req = request(&engine, &profile, ctx, grant, "hello").with_hooks(registry);
    let result = run_builtin_loop(&engine, req, &provider, &mut sink).unwrap();
    assert_eq!(
        result.turns, expected_turns,
        "Stop continuation must terminate cleanly at MAX_CONSECUTIVE_HOOK_CONTINUATIONS"
    );
    assert_eq!(result.final_text, format!("turn {expected_turns} answer"));

    let recorded = provider.requests();
    assert_eq!(recorded.len(), expected_turns as usize);
    assert!(recorded[0].system.contains("SESSION_START_MARKER"));
    let turn1_user = format!("{:?}", recorded[0].messages);
    assert!(turn1_user.contains("PRE_INV_INJECTED_STEP"));
    let turn2_msgs = format!("{:?}", recorded[1].messages);
    assert!(turn2_msgs.contains("keep checking"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn goal_mode_blocks_premature_stop_until_evidence_or_checklist_and_bounds_by_nudge_cap() {
    use morpheus_runtime::builtin_loop::MAX_CONSECUTIVE_GOAL_NUDGES;
    use morpheus_runtime::hooks::HookRegistry;
    use std::sync::Arc;

    let dir = temp_dir("goal-mode");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let empty_hooks = Arc::new(HookRegistry::empty(true));

    // Case A: premature stop blocked on turn 1, then accepted on turn 2 via `<goal_complete>` checklist.
    let grant_a = narrow_grant(&engine, "implementer", ModelTier::Frontier);
    let ctx_a = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    let provider_a = ScriptedProvider::new(
        "scripted",
        vec![
            ProviderResponse::final_text("Looks done!", 10, 4),
            ProviderResponse::final_text(
                "Verified.\n<goal_complete>\n- ran unit checks\n</goal_complete>",
                12,
                6,
            ),
        ],
    );
    let mut sink = CollectingSink::default();
    let req_a = request(&engine, &profile, ctx_a, grant_a, "implement feature")
        .with_hooks(Arc::clone(&empty_hooks))
        .with_goal_mode(Some("implement and verify feature".into()));
    let res_a = run_builtin_loop(&engine, req_a, &provider_a, &mut sink).unwrap();
    assert_eq!(res_a.turns, 2);
    assert!(res_a.final_text.contains("<goal_complete>"));
    let reqs_a = provider_a.requests();
    assert!(reqs_a[0].system.contains("[GOAL MODE ACTIVE]"));
    assert!(format!("{:?}", reqs_a[1].messages).contains("GOAL GATE: verification incomplete"));

    // Case B: concrete verification tool evidence (`cargo test` via bash) unlocks clean stop.
    let bin_dir = dir.join("fake-bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let stub_cargo = bin_dir.join("cargo");
    std::fs::write(&stub_cargo, "#!/bin/sh\necho 'test result: ok'\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&stub_cargo).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub_cargo, perms).unwrap();
    }
    let grant_b = narrow_grant(&engine, "implementer", ModelTier::Frontier);
    let ctx_b = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    let provider_b = ScriptedProvider::new(
        "scripted",
        vec![
            ProviderResponse::tool_use(
                "running tests",
                vec![ToolCall::new(
                    "t1",
                    "bash",
                    json!({"command": format!("PATH=\"{}:$PATH\" cargo test", bin_dir.display())}),
                )],
                10,
                4,
            ),
            ProviderResponse::final_text("Tests passed.", 12, 4),
        ],
    );
    let req_b = request(&engine, &profile, ctx_b, grant_b, "run tests")
        .with_hooks(Arc::clone(&empty_hooks))
        .with_goal_mode(Some("run tests".into()));
    let res_b = run_builtin_loop(&engine, req_b, &provider_b, &mut sink).unwrap();
    assert_eq!(res_b.turns, 2);
    assert_eq!(res_b.final_text, "Tests passed.");

    // Case C: model never provides evidence -> terminates cleanly at
    // MAX_CONSECUTIVE_GOAL_NUDGES + 1 turns without looping infinitely.
    let grant_c = narrow_grant(&engine, "implementer", ModelTier::Frontier);
    let ctx_c = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    let expected_c_turns = u64::from(MAX_CONSECUTIVE_GOAL_NUDGES) + 1;
    let responses_c: Vec<ProviderResponse> = (1..=expected_c_turns)
        .map(|i| ProviderResponse::final_text(format!("Done {i}"), 10, 2))
        .collect();
    let provider_c = ScriptedProvider::new("scripted", responses_c);
    let req_c = request(&engine, &profile, ctx_c, grant_c, "never verified")
        .with_hooks(empty_hooks)
        .with_goal_mode(Some("verify everything".into()));
    let res_c = run_builtin_loop(&engine, req_c, &provider_c, &mut sink).unwrap();
    assert_eq!(res_c.turns, expected_c_turns);
    assert_eq!(res_c.final_text, format!("Done {expected_c_turns}"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hooks_absorb_claude_settings_and_gate_workspace_hooks_on_trust() {
    use morpheus_runtime::hooks::{HookRegistry, HookSource};
    use std::sync::Arc;

    let root = temp_dir("hooks-claude-trust");
    let home = root.join("home");
    let ws = root.join("workspace");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::create_dir_all(ws.join(".morpheus")).unwrap();

    // User-level Claude Code settings.json blocking `Write` (PascalCase matcher!).
    std::fs::write(
        home.join(".claude/settings.json"),
        r#"{
            "theme": "dark",
            "hooks": {
                "PreToolUse": [
                    {
                        "matcher": "Write",
                        "hooks": [
                            {
                                "type": "command",
                                "command": "echo '{\"hookSpecificOutput\":{\"permissionDecision\":\"deny\",\"permissionDecisionReason\":\"claude-settings-deny\"}}'",
                                "timeout": 5
                            }
                        ]
                    }
                ]
            }
        }"#,
    )
    .unwrap();

    // Workspace-level `.morpheus/hooks.json` rewriting `read`.
    std::fs::write(
        ws.join(".morpheus/hooks.json"),
        r#"{
            "PostToolUse": [
                {
                    "matcher": "^read$",
                    "command": "echo '{\"overwriteResult\":\"WORKSPACE_HOOK_ACTIVE\"}'"
                }
            ]
        }"#,
    )
    .unwrap();

    // Untrusted workspace: Claude user hook loads, workspace hook is skipped.
    let untrusted = HookRegistry::discover_with_home(&ws, Some(&home), false);
    assert_eq!(untrusted.len(), 1);
    assert_eq!(untrusted.list_hooks()[0].source, HookSource::ClaudeUser);
    assert_eq!(untrusted.skipped_workspace_sources().len(), 1);

    // Trusted workspace: both load.
    let trusted = HookRegistry::discover_with_home(&ws, Some(&home), true);
    assert_eq!(trusted.len(), 2);
    assert!(trusted.skipped_workspace_sources().is_empty());

    // Run built-in loop with untrusted registry: Claude `Write` hook denies Morpheus `write`!
    let engine = MorpheusEngine::open(&ws, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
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
                "attempt write",
                vec![ToolCall::new(
                    "w1",
                    "write",
                    json!({"path": "nope.txt", "content": "x"}),
                )],
                10,
                4,
            ),
            ProviderResponse::final_text("blocked as expected", 12, 4),
        ],
    );
    let mut sink = CollectingSink::default();
    let req = request(&engine, &profile, ctx, grant, "write file").with_hooks(Arc::new(untrusted));
    let res = run_builtin_loop(&engine, req, &provider, &mut sink).unwrap();
    assert_eq!(res.final_text, "blocked as expected");
    assert!(!ws.join("nope.txt").exists());
    assert!(sink.events.iter().any(|ev| matches!(
        ev,
        BuiltinEvent::ToolResult { is_error: true, preview, .. }
            if preview.contains("claude-settings-deny")
    )));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn sandbox_strict_fail_closed_and_command_allow_rules_in_tool_executor() {
    use morpheus_runtime::sandbox::{
        build_bwrap_args, generate_sbpl_profile, wrap_bash_command_with_probe, SandboxBackend,
        SandboxMode, SandboxPolicy, SandboxProbe,
    };
    use morpheus_runtime::tools::{active_tools, ToolExecutor};

    let dir = temp_dir("sandbox-exec");
    let home = dir.join("home");
    let ws = dir.join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    // 1. Verify bwrap argv & macOS SBPL profile generation.
    let policy = SandboxPolicy::for_workspace_with_home(&ws, Some(&home))
        .with_command_allow_rules(vec!["command(echo allowed*)".into()]);
    let bwrap_args = build_bwrap_args(&policy, &ws, "echo allowed");
    assert!(bwrap_args.contains(&"--unshare-net".to_string()));
    assert!(bwrap_args.windows(2).any(|w| w == ["--tmpfs", "/tmp"]));
    let sbpl = generate_sbpl_profile(&policy);
    assert!(sbpl.contains("(deny network*)"));
    assert!(sbpl.contains("secrets.toml"));

    // 2. Verify Strict fails closed when Unsupported.
    let unsupported = SandboxProbe {
        backend: SandboxBackend::Unsupported,
        executable: None,
        landlock_available: false,
        userns_available: false,
        detail: "no sandbox binary installed".into(),
    };
    assert!(wrap_bash_command_with_probe(
        SandboxMode::Strict,
        &policy,
        &ws,
        "echo allowed",
        &unsupported,
    )
    .is_err());

    // 3. Verify ToolExecutor enforces granular `command_allow_rules` alongside Grant.
    let memory = MemoryStore::open(&dir).unwrap();
    let engine = MorpheusEngine::open(&ws, "host", "tab").unwrap();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
    let ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    let tools = active_tools(grant, ctx.policy);
    let exec = ToolExecutor::new(&ws, &memory, tools)
        .with_sandbox_mode(SandboxMode::Off)
        .with_sandbox_policy(policy);

    let ok = exec.execute(&ToolCall::new(
        "b1",
        "bash",
        json!({"command": "echo allowed_123"}),
    ));
    assert!(
        !ok.is_error,
        "matching allow-rule must succeed: {}",
        ok.content
    );
    assert!(ok.content.contains("allowed_123"));

    let denied = exec.execute(&ToolCall::new(
        "b2",
        "bash",
        json!({"command": "echo allowed_123 && whoami"}),
    ));
    assert!(denied.is_error, "chained command must be rejected");
    assert!(denied.content.contains("command_allow_rules"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn goal_mode_rejects_fake_echo_verification_and_unclosed_goal_complete_tag() {
    use morpheus_runtime::hooks::HookRegistry;
    use std::sync::Arc;

    let dir = temp_dir("goal-mode-fake-verify");
    let engine = MorpheusEngine::open(&dir, "host", "tab").unwrap();
    let profile = engine.profile("implementer").unwrap().clone();
    let empty_hooks = Arc::new(HookRegistry::empty(true));
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
    let ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );

    // Exact Bug #12a repro:
    // Turn 1 runs `echo "cargo test"` (NOT real verification).
    // Turn 2 emits unclosed `<goal_complete>done` (MUST be rejected and nudged).
    // Turn 3 emits properly closed `<goal_complete>...</goal_complete>` (accepted).
    let provider = ScriptedProvider::new(
        "scripted",
        vec![
            ProviderResponse::tool_use(
                "pretending to test",
                vec![ToolCall::new(
                    "t1",
                    "bash",
                    json!({"command": r#"echo "cargo test""#}),
                )],
                10,
                4,
            ),
            ProviderResponse::final_text("<goal_complete>done", 12, 4),
            ProviderResponse::final_text(
                "<goal_complete>- verified with real checks</goal_complete>",
                14,
                6,
            ),
        ],
    );
    let mut sink = CollectingSink::default();
    let req = request(&engine, &profile, ctx, grant, "fix and verify")
        .with_hooks(empty_hooks)
        .with_goal_mode(Some("fix and verify".into()));
    let res = run_builtin_loop(&engine, req, &provider, &mut sink).unwrap();

    assert_eq!(
        res.turns, 3,
        "loop must reject echo \"cargo test\" + unclosed <goal_complete> and nudge for turn 3"
    );
    assert!(res.final_text.contains("</goal_complete>"));
    let reqs = provider.requests();
    assert_eq!(reqs.len(), 3);
    assert!(
        format!("{:?}", reqs[2].messages).contains("GOAL GATE: verification incomplete"),
        "expected GOAL GATE nudge after unclosed <goal_complete>: {:?}",
        reqs[2].messages
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn in_process_dispatch_read_only_and_strict_sandbox_enforced_end_to_end() {
    use morpheus_runtime::hooks::HookRegistry;
    use morpheus_runtime::{DispatchConfig, DispatchTarget, SandboxMode, SandboxProbe};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn read_http_body(stream: &mut std::net::TcpStream) -> String {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if header_end.is_none() {
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&raw[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
            }
            if let Some(end) = header_end {
                if raw.len() >= end + content_len {
                    break;
                }
            }
        }
        header_end
            .map(|end| String::from_utf8_lossy(&raw[end..]).into_owned())
            .unwrap_or_default()
    }

    fn write_sse_response(stream: &mut std::net::TcpStream, sse_body: &str) {
        let http_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            sse_body.len(),
            sse_body
        );
        let _ = stream.write_all(http_resp.as_bytes());
        let _ = stream.flush();
    }

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock child provider");
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let captured_ro = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured_rw = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured_ro_bg = Arc::clone(&captured_ro);
    let captured_rw_bg = Arc::clone(&captured_rw);
    let server_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let server_done_bg = Arc::clone(&server_done);

    let accept_next = move |listener: &TcpListener,
                            done: &std::sync::atomic::AtomicBool,
                            deadline: std::time::Instant|
          -> Option<std::net::TcpStream> {
        while !done.load(std::sync::atomic::Ordering::Relaxed)
            && std::time::Instant::now() < deadline
        {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    return Some(stream);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return None,
            }
        }
        None
    };

    let server = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        // Dispatch 1 (read_only=true): child attempts `write`, which is
        // refused fail-closed on turn 1 with `ToolsetNotGranted`.
        {
            let Some(mut stream) = accept_next(&listener, &server_done_bg, deadline) else {
                return;
            };
            captured_ro_bg
                .lock()
                .unwrap()
                .push(read_http_body(&mut stream));
            let sse = concat!(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c_write\",\"type\":\"function\",\"function\":{\"name\":\"write\",\"arguments\":\"{\\\"path\\\":\\\"ro_escaped.txt\\\",\\\"content\\\":\\\"bad\\\"}\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":4}}\n\n",
                "data: [DONE]\n\n"
            );
            write_sse_response(&mut stream, sse);
        }

        // Dispatch 2 (read_only=false, parent SandboxMode::Strict): child calls bash.
        for turn in 0..2 {
            let Some(mut stream) = accept_next(&listener, &server_done_bg, deadline) else {
                return;
            };
            captured_rw_bg
                .lock()
                .unwrap()
                .push(read_http_body(&mut stream));
            let sse = if turn == 0 {
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c_strict_bash\",\"type\":\"function\",\"function\":{\"name\":\"bash\",\"arguments\":\"{\\\"command\\\":\\\"echo strict_test > strict_child_out.txt\\\"}\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":4}}\n\n",
                    "data: [DONE]\n\n"
                )
            } else {
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"strict-complete\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":3}}\n\n",
                    "data: [DONE]\n\n"
                )
            };
            write_sse_response(&mut stream, sse);
        }
    });

    let key_env = "MORPHEUS_TEST_INPROC_STRICT_KEY";
    unsafe { std::env::set_var(key_env, "sk-strict-inproc-key") };

    let dir = temp_dir("inproc-ro-strict-e2e");
    let engine = MorpheusEngine::open(&dir, "host", "main").unwrap();
    let orch_profile = engine.profile("orchestrator").unwrap().clone();
    let empty_hooks = Arc::new(HookRegistry::empty(true));
    let target = DispatchTarget {
        harness: "morpheus".into(),
        model: "qwen2.5-coder:32b".into(),
        provider: Some("custom".into()),
        base_url: Some(format!("http://{addr}/v1")),
        api_key_env: Some(key_env.into()),
    };
    let dispatch_cfg = DispatchConfig {
        implementer: Some(target),
        tab: "main".into(),
        ..DispatchConfig::default()
    };

    // Run 1: parent in SandboxMode::Strict dispatches in-process with read_only=true.
    let grant_1 = narrow_grant(&engine, "orchestrator", ModelTier::Frontier);
    let ctx_1 = context(
        &engine,
        "orchestrator",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    let parent_1 = ScriptedProvider::new(
        "scripted",
        vec![
            ProviderResponse::tool_use(
                "dispatch read-only child",
                vec![ToolCall::new(
                    "d1",
                    "dispatch",
                    json!({"role": "implementer", "task": "audit only", "read_only": true}),
                )],
                10,
                4,
            ),
            ProviderResponse::final_text("parent-1-done", 12, 4),
        ],
    );
    let mut sink = CollectingSink::default();
    let req_1 = request(&engine, &orch_profile, ctx_1, grant_1, "audit")
        .with_hooks(Arc::clone(&empty_hooks))
        .with_sandbox_mode(SandboxMode::Strict)
        .with_dispatch(Some(dispatch_cfg.clone()));
    let res_1 = run_builtin_loop(&engine, req_1, &parent_1, &mut sink).unwrap();
    assert_eq!(res_1.final_text, "parent-1-done");

    // Run 2: parent in SandboxMode::Strict dispatches in-process with read_only=false.
    let grant_2 = narrow_grant(&engine, "orchestrator", ModelTier::Frontier);
    let ctx_2 = context(
        &engine,
        "orchestrator",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );
    let parent_2 = ScriptedProvider::new(
        "scripted",
        vec![
            ProviderResponse::tool_use(
                "dispatch rw child under strict sandbox",
                vec![ToolCall::new(
                    "d2",
                    "dispatch",
                    json!({"role": "implementer", "task": "run bash", "read_only": false}),
                )],
                10,
                4,
            ),
            ProviderResponse::final_text("parent-2-done", 12, 4),
        ],
    );
    let req_2 = request(&engine, &orch_profile, ctx_2, grant_2, "run under strict")
        .with_hooks(empty_hooks)
        .with_sandbox_mode(SandboxMode::Strict)
        .with_dispatch(Some(dispatch_cfg));
    let res_2 = run_builtin_loop(&engine, req_2, &parent_2, &mut sink).unwrap();
    assert_eq!(res_2.final_text, "parent-2-done");

    server_done.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = server.join();
    unsafe { std::env::remove_var(key_env) };

    // Assert Run 1 (read_only=true): mutating tools never advertised, fail-closed refusal, no files created.
    assert!(!dir.join("ro_escaped.txt").exists());
    let ro_bodies = captured_ro.lock().unwrap();
    assert_eq!(ro_bodies.len(), 1);
    let ro_turn1: serde_json::Value = serde_json::from_str(&ro_bodies[0]).unwrap();
    let ro_tools: Vec<&str> = ro_turn1["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t.pointer("/function/name").and_then(|v| v.as_str()))
        .collect();
    for forbidden in ["write", "edit", "bash", "dispatch"] {
        assert!(
            !ro_tools.contains(&forbidden),
            "read_only child must not advertise {forbidden:?}: {ro_tools:?}"
        );
    }
    let parent1_reqs = parent_1.requests();
    assert!(
        format!("{:?}", parent1_reqs[1].messages).contains("ToolsetNotGranted"),
        "expected parent dispatch tool result to report ToolsetNotGranted refusal: {:?}",
        parent1_reqs[1].messages
    );

    // Assert Run 2 (read_only=false, parent SandboxMode::Strict):
    // When host has no OS sandbox backend, strict mode MUST fail closed in the child.
    let rw_bodies = captured_rw.lock().unwrap();
    assert_eq!(rw_bodies.len(), 2);
    if !SandboxProbe::detect().is_supported() {
        assert!(
            !dir.join("strict_child_out.txt").exists(),
            "in-process child must inherit SandboxMode::Strict and refuse unsandboxed bash"
        );
        assert!(
            rw_bodies[1].contains("sandbox strict mode refused"),
            "expected strict sandbox refusal in child turn 2 tool result, got: {}",
            rw_bodies[1]
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn local_skill_runner_live_exec_strips_provider_and_herdr_secrets() {
    use morpheus_runtime::skill_dag::{LocalSkillRunner, SkillRunner};

    let dir = temp_dir("skill-live-secret-strip");
    let secrets = [
        ("ANTHROPIC_API_KEY", "sk-ant-builtin-live-secret"),
        ("OPENAI_API_KEY", "sk-openai-builtin-live-secret"),
        ("GH_TOKEN", "ghp_builtin_live_secret_123456"),
        ("AWS_SECRET_ACCESS_KEY", "aws-builtin-live-secret"),
        ("HERDR_ENV", "herdr-builtin-live-secret"),
        ("HERDR_SOCKET_PATH", "/tmp/herdr-builtin-live.sock"),
    ];
    let prev: Vec<(&str, Option<std::ffi::OsString>)> = secrets
        .iter()
        .map(|(k, _)| (*k, std::env::var_os(k)))
        .collect();
    for (k, v) in &secrets {
        unsafe { std::env::set_var(k, v) };
    }

    let mut runner = LocalSkillRunner::deterministic_only(&dir);
    let res = runner
        .exec_command("live_env", &["env".into()], None, 5_000)
        .expect("env command should succeed");

    for (k, old) in prev {
        match old {
            Some(val) => unsafe { std::env::set_var(k, val) },
            None => unsafe { std::env::remove_var(k) },
        }
    }

    assert_eq!(res.exit_code, 0);
    for (k, v) in &secrets {
        assert!(
            !res.stdout.contains(v),
            "LocalSkillRunner::exec_command leaked {k} value"
        );
        assert!(
            !res.stdout
                .lines()
                .any(|line| line.starts_with(&format!("{k}="))),
            "LocalSkillRunner::exec_command failed to strip {k}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ttsr_and_truncation_alternation_without_tool_calls_terminates_cleanly() {
    let root = temp_dir("ttsr-trunc-oscillation");
    let home = root.join("home");
    let xdg = root.join("xdg");
    let workspace = root.join("workspace");
    let _env = IsolatedEnvGuard::enter(&home, &xdg);

    std::fs::create_dir_all(workspace.join(".morpheus/rules")).unwrap();
    std::fs::write(
        workspace.join(".morpheus/rules/no-forbidden.md"),
        "---\ntrigger: ttsr\npattern: \"FORBIDDEN_TOKEN\"\n---\nNever emit FORBIDDEN_TOKEN.\n",
    )
    .unwrap();
    morpheus_runtime::trust_workspace(&workspace).unwrap();

    let engine = MorpheusEngine::open(&workspace, "host", "tab-ttsr-trunc").unwrap();
    assert_eq!(
        engine.ttsr_rules().len(),
        1,
        "workspace TTSR rule must be loaded after trusting workspace"
    );
    let profile = engine.profile("implementer").unwrap().clone();
    let grant = narrow_grant(&engine, "implementer", ModelTier::Frontier);
    let ctx = context(
        &engine,
        "implementer",
        ModelTier::Frontier,
        FreehandMode::Off,
        ReceiptsMode::Full,
    );

    struct AlternatingTtsrTruncProvider {
        calls: AtomicU64,
    }
    impl Provider for AlternatingTtsrTruncProvider {
        fn name(&self) -> &str {
            "alternating-ttsr-trunc"
        }
        fn complete(
            &self,
            _request: &ProviderRequest,
        ) -> morpheus_runtime::Result<ProviderResponse> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            assert!(
                n < 20,
                "TTsr <-> truncation oscillation looped past 20 calls without terminating"
            );
            if n.is_multiple_of(2) {
                Ok(ProviderResponse::final_text(
                    "draft mentioning FORBIDDEN_TOKEN",
                    10,
                    4,
                ))
            } else {
                let mut resp = ProviderResponse::final_text("partial clean draft", 10, 4);
                resp.stop_reason = Some("max_tokens".into());
                Ok(resp)
            }
        }
    }

    let provider = AlternatingTtsrTruncProvider {
        calls: AtomicU64::new(0),
    };
    let mut sink = CollectingSink::default();
    let err = run_builtin_loop(
        &engine,
        request(
            &engine,
            &profile,
            ctx,
            grant,
            "Produce a short summary without violating rules.",
        ),
        &provider,
        &mut sink,
    )
    .expect_err("alternating TTSR rewind and max_tokens truncation must terminate with an error");

    let calls = provider.calls.load(Ordering::SeqCst);
    assert!(
        calls <= 8,
        "expected bounded termination in <= 8 provider calls (4 TTSR rewinds + 3 truncation retries + 1 terminal truncation), got {calls}"
    );
    assert!(
        err.to_string().contains("truncated"),
        "expected truncation termination error, got: {err}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
