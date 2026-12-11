//! One-shot memory delivery belongs to a turn that actually started.
//!
//! These tests register fake `cli` harnesses. Custom harness names live in a
//! process-wide registry, so this file owns its own binary and serialises the
//! register-then-run window: the registry is only a convenience for tests, and
//! a concurrent first load would clear it.

use morpheus_core::{
    BudgetMeterMode, EdgMode, FreehandMode, Grant, ModelTier, PolicyAxes, ReceiptsMode,
    RefusalReason,
};
use morpheus_runtime::{CallContext, MorpheusEngine};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

static COUNTER: AtomicU64 = AtomicU64::new(0);
static REGISTRY: Mutex<()> = Mutex::new(());

fn temp_dir(label: &str) -> PathBuf {
    let unique = format!(
        "morpheus-native-delivery-{label}-{}-{}",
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

/// A context for a native CLI run: frontier tier, freehand off (a `native_cli`
/// adapter can enforce that), a bound receipt handle and fuel inside the grant.
fn native_ctx(request_id: &str, epoch: u64) -> CallContext {
    let mut ctx = CallContext::new(
        request_id,
        "native-test",
        "deepseek",
        "deepseek-v4.1-pro",
        ModelTier::Frontier,
        PolicyAxes {
            freehand: FreehandMode::Off,
            toolsets: 0,
            prompt_sections: 0,
            receipts: ReceiptsMode::Full,
            edg: EdgMode::Off,
            budget_meter: BudgetMeterMode::Off,
        },
    );
    ctx.policy_epoch = epoch;
    ctx.remaining_fuel = 5;
    ctx.input_prefix_tokens = 1000;
    ctx.receipt_handle_bound = true;
    ctx
}

/// Register a throwaway `cli` harness. Custom harness names are process-wide,
/// so every test uses its own and holds [`REGISTRY`] across the whole run.
fn register_fake_cli(name: &str, program: &str, prefix_args: &[&str]) {
    let manifest: morpheus_runtime::HarnessManifest = serde_json::from_value(json!({
        "name": name,
        "program": program,
        "prefix_args": prefix_args,
    }))
    .unwrap();
    morpheus_runtime::register_custom_harness_manifest(manifest).unwrap();
}

/// Serialise registration and use. A failed assertion must not poison the
/// lock: each test has to report its own reason, not a cascade.
fn serial() -> std::sync::MutexGuard<'static, ()> {
    REGISTRY.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn read_note(engine: &MorpheusEngine, slug: &str) -> (bool, u64) {
    let card = engine.memory().read_card(slug).unwrap();
    (card.pending_echo, card.use_count)
}

/// A gate refusal happens before any child exists, so the memory block that
/// was rendered for the prompt must not spend its one-shot delivery.
#[test]
fn a_refused_native_turn_keeps_the_echo_and_the_use_count() {
    let _guard = serial();
    let dir = temp_dir("refuse");
    let mut engine = MorpheusEngine::open(&dir, "host-a", "tab-1").unwrap();
    engine.set_policy_epoch(9);
    let note = engine
        .learn_note("the release is cut on Thursdays")
        .unwrap();

    let mut ctx = native_ctx("req_refuse_memory", 9);
    ctx.policy.freehand = FreehandMode::On;

    let err = engine
        .run_native_cli(&ctx, full_grant(9), "claude", "review this", &[], &dir)
        .unwrap_err();
    assert_eq!(
        err.refusal_reason(),
        Some(RefusalReason::UnsupportedAdapterAxis)
    );

    let (pending, uses) = read_note(&engine, &note.slug);
    assert!(pending, "a refused turn must not consume the one-shot echo");
    assert_eq!(uses, 0, "a refused turn must not count as a use");

    let _ = std::fs::remove_dir_all(&dir);
}

/// The streaming path must agree: a failed spawn spends nothing, and a started
/// child delivers once.
#[test]
fn a_streaming_native_turn_delivers_only_after_the_child_starts() {
    let _guard = serial();
    let dir = temp_dir("streaming");
    let mut engine = MorpheusEngine::open(&dir, "host-a", "tab-1").unwrap();
    engine.set_policy_epoch(9);
    register_fake_cli(
        "morpheus-test-stream-missing",
        "/nonexistent/morpheus-test-stream-missing",
        &[],
    );
    let script = dir.join("stream-cli.sh");
    std::fs::write(&script, "#!/bin/sh\necho one\necho two\n").unwrap();
    register_fake_cli(
        "morpheus-test-stream-cli",
        "/bin/sh",
        &[script.to_str().unwrap()],
    );

    let note = engine
        .learn_note("the release is cut on Thursdays")
        .unwrap();
    let ctx = native_ctx("req_stream_memory", 9);

    let err = engine
        .run_native_cli_streaming(
            &ctx,
            full_grant(9),
            "morpheus-test-stream-missing",
            "review this",
            &[],
            &dir,
            None,
            |_| {},
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("spawn"),
        "expected a spawn failure, got {err}"
    );
    let (pending, uses) = read_note(&engine, &note.slug);
    assert!(pending, "a failed spawn must not consume the one-shot echo");
    assert_eq!(uses, 0);

    let mut lines: Vec<String> = Vec::new();
    engine
        .run_native_cli_streaming(
            &ctx,
            full_grant(9),
            "morpheus-test-stream-cli",
            "unrelated question",
            &[],
            &dir,
            None,
            |line| lines.push(line.to_string()),
        )
        .unwrap();
    assert_eq!(lines, vec!["one".to_string(), "two".to_string()]);
    let (pending, uses) = read_note(&engine, &note.slug);
    assert!(!pending, "a started stream clears the echo");
    assert_eq!(uses, 1, "streaming delivery counts exactly once");

    let _ = std::fs::remove_dir_all(&dir);
}
/// A failed spawn is not a started turn, and a missing adapter is not one
/// either: the note still waits for its first real turn.
#[test]
fn a_native_spawn_failure_keeps_the_echo_and_the_use_count() {
    let _guard = serial();
    let dir = temp_dir("spawn");
    let mut engine = MorpheusEngine::open(&dir, "host-a", "tab-1").unwrap();
    engine.set_policy_epoch(9);
    register_fake_cli(
        "morpheus-test-missing-cli",
        "/nonexistent/morpheus-test-missing-cli",
        &[],
    );
    let note = engine
        .learn_note("the release is cut on Thursdays")
        .unwrap();

    let ctx = native_ctx("req_spawn_memory", 9);
    let err = engine
        .run_native_cli(
            &ctx,
            full_grant(9),
            "morpheus-test-missing-cli",
            "review this",
            &[],
            &dir,
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("spawn"),
        "expected a spawn failure, got {err}"
    );

    let (pending, uses) = read_note(&engine, &note.slug);
    assert!(pending, "a failed spawn must not consume the one-shot echo");
    assert_eq!(uses, 0, "a failed spawn must not count as a use");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Delivery is committed exactly once, and only because the child really
/// started. A second turn does not count as another first delivery.
#[test]
fn a_started_native_turn_delivers_the_echo_once() {
    let _guard = serial();
    let dir = temp_dir("deliver-once");
    let mut engine = MorpheusEngine::open(&dir, "host-a", "tab-1").unwrap();
    engine.set_policy_epoch(9);

    let script = dir.join("echo-cli.sh");
    std::fs::write(&script, "#!/bin/sh\necho ok\n").unwrap();
    register_fake_cli(
        "morpheus-test-echo-cli",
        "/bin/sh",
        &[script.to_str().unwrap()],
    );
    let note = engine
        .learn_note("the release is cut on Thursdays")
        .unwrap();

    let ctx = native_ctx("req_native_ok", 9);
    let result = engine
        .run_native_cli(
            &ctx,
            full_grant(9),
            "morpheus-test-echo-cli",
            "unrelated question",
            &[],
            &dir,
        )
        .unwrap();
    assert_eq!(result.stdout.trim(), "ok");

    let (pending, uses) = read_note(&engine, &note.slug);
    assert!(!pending, "a started turn clears the echo");
    assert_eq!(uses, 1, "first delivery counts exactly once");

    let result = engine
        .run_native_cli(
            &ctx,
            full_grant(9),
            "morpheus-test-echo-cli",
            "unrelated question",
            &[],
            &dir,
        )
        .unwrap();
    assert_eq!(result.stdout.trim(), "ok");
    let (pending, uses) = read_note(&engine, &note.slug);
    assert!(!pending);
    assert_eq!(uses, 1, "a delivered note is not first-delivered twice");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A turn ends when the harness says the turn ended, not when its process
/// finally dies. `pi -p --mode json` prints `{"type":"agent_settled"}` and then
/// lingers with stdout open forever; an EOF-only reader left the caller stuck
/// in "streaming" minutes after the answer was complete.
#[test]
fn a_terminal_event_ends_the_turn_even_when_the_child_lingers() {
    let _guard = serial();
    let dir = temp_dir("terminal-event");
    let mut engine = MorpheusEngine::open(&dir, "host-a", "tab-1").unwrap();
    engine.set_policy_epoch(9);

    let script = dir.join("lingering-cli.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '{\"type\":\"agent_start\"}\\n'\nprintf '{\"type\":\"agent_settled\",\"aborted\":false}\\n'\nexec sleep 10\n",
    )
    .unwrap();
    register_fake_cli(
        "morpheus-test-lingering-cli",
        "/bin/sh",
        &[script.to_str().unwrap()],
    );

    let ctx = native_ctx("req_terminal_event", 9);
    let mut lines: Vec<String> = Vec::new();
    let started = std::time::Instant::now();
    let result = engine
        .run_native_cli_streaming(
            &ctx,
            full_grant(9),
            "morpheus-test-lingering-cli",
            "unrelated question",
            &[],
            &dir,
            None,
            |line| lines.push(line.to_string()),
        )
        .unwrap();
    let elapsed = started.elapsed();

    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "the turn must end on the terminal event, took {elapsed:?}"
    );
    assert_eq!(lines.len(), 2, "both events streamed: {lines:?}");
    assert!(
        result.stdout.contains("agent_settled"),
        "the terminal event is part of the transcript: {}",
        result.stdout
    );
    assert_eq!(
        result.status_code,
        Some(0),
        "a turn closed by its own terminal event is a success, not a crash"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
