//! Phase Eight adversarial fault-injection matrix (`MASTER_PLAN.md` §11).
//!
//! Every test drives the compiled `morpheus` binary across real OS, HTTP/TCP,
//! and subprocess boundaries under hostile inputs: malformed SSE, abrupt
//! provider disconnects, invalid UTF-8 bytes from an external harness,
//! excessive worker output, concurrent ledger writers, and mid-plan worker
//! crashes.

mod support;

use std::thread;
use support::harness::{fixture_script, write_executable};
use support::provider::{Chunk, FakeProvider};
use support::TestWorkspace;

#[test]
fn malformed_sse_stream_and_abrupt_disconnect_fail_cleanly_without_panic() {
    let ws = TestWorkspace::new("fault-malformed-sse");
    ws.init();

    let provider = FakeProvider::start(|_body, _index| {
        vec![
            Chunk::Raw("data: {not-valid-json\n\n".to_string()),
            Chunk::Raw(r#"data: {"choices":[{"delta":{"content":"partial"}"#.to_string() + "\n\n"),
            Chunk::Abort,
        ]
    });

    let mut command = ws.command();
    command.env("OLLAMA_HOST", provider.base_url()).args([
        "--json",
        "run",
        "--role",
        "implementer",
        "--harness",
        "morpheus",
        "--provider",
        "ollama",
        "--base-url",
        &provider.base_url(),
        "handle malformed sse",
    ]);
    let output = command.output().expect("spawn morpheus");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked at"),
        "morpheus panicked on malformed SSE:\n{stderr}"
    );
    // Ledger must stay valid even after a broken stream.
    let verify = ws.run_ok(&["--json", "ledger", "verify"]);
    assert!(verify.status.success());
}

#[test]
fn partial_utf8_and_binary_garbage_from_external_harness_never_panics() {
    let ws = TestWorkspace::new("fault-partial-utf8");
    ws.init();

    // Emit raw invalid UTF-8 byte sequences interleaved with partial JSON and
    // exit non-zero.
    let script = r#"#!/bin/sh
printf '\377\376\360\237{"type":"assistant"\377\n'
exit 2
"#;
    write_executable(&ws.bin, "claude", script);

    let mut command = ws.command();
    ws.with_bin_on_path(&mut command);
    command.args([
        "--json",
        "run",
        "--role",
        "implementer",
        "--harness",
        "claude",
        "--relax-unenforced-axes",
        "survive invalid utf8",
    ]);
    let output = command.output().expect("spawn morpheus");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked at"),
        "morpheus panicked on invalid UTF-8:\n{stderr}"
    );
    assert!(
        !output.status.success(),
        "non-zero binary-garbage harness must not report success\nstdout:\n{stdout}"
    );
    ws.run_ok(&["--json", "ledger", "verify"]);
}

#[test]
fn excessive_worker_output_is_bounded_and_does_not_hang_or_panic() {
    let ws = TestWorkspace::new("fault-excessive-output");
    ws.init();

    // Blast ~2 MiB of stdout lines from a failing worker.
    let script = r#"#!/bin/sh
python3 -c 'import sys; line = "X" * 100 + "\n"; sys.stdout.write(line * 20000); sys.stdout.flush()'
exit 1
"#;
    write_executable(&ws.bin, "reasonix", script);

    let mut command = ws.command();
    ws.with_bin_on_path(&mut command);
    command.args([
        "--json",
        "run",
        "--role",
        "implementer",
        "--harness",
        "reasonix",
        "--relax-unenforced-axes",
        "flood stdout",
    ]);
    let output = command.output().expect("spawn morpheus");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked at"),
        "morpheus panicked under output flood:\n{stderr}"
    );
    assert!(
        !output.status.success(),
        "failing flood worker must exit non-zero"
    );
    ws.run_ok(&["--json", "ledger", "verify"]);
}

#[test]
fn concurrent_ledger_writes_from_parallel_processes_never_corrupt_the_chain() {
    let ws = TestWorkspace::new("fault-concurrent-ledger");
    ws.init();

    let dir = ws.dir.clone();
    let home = ws.home.clone();
    let handles: Vec<_> = (0..6)
        .map(|i| {
            let dir = dir.clone();
            let home = home.clone();
            thread::spawn(move || {
                let mut cmd = std::process::Command::new(support::morpheus_binary());
                cmd.arg("--dir")
                    .arg(&dir)
                    .env("HOME", &home)
                    .env("XDG_CONFIG_HOME", home.join(".config"))
                    .env("XDG_DATA_HOME", home.join(".local/share"))
                    .env("XDG_CACHE_HOME", home.join(".cache"))
                    .env("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY", "1")
                    .env("NO_COLOR", "1")
                    .env("TERM", "dumb")
                    .args([
                        "--json",
                        "run",
                        "--role",
                        "implementer",
                        "--harness",
                        "morpheus",
                        "--dry-run",
                        &format!("concurrent turn {i}"),
                    ]);
                cmd.output().expect("spawn concurrent morpheus")
            })
        })
        .collect();

    for handle in handles {
        let output = handle.join().expect("join thread");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("panicked at"),
            "concurrent writer panicked:\n{stderr}"
        );
    }

    // Whether all writes succeeded or some contended cleanly, the ledger chain
    // must remain parseable and hash-valid with zero torn JSONL lines.
    let verify = ws.run_json(&["ledger", "verify"]);
    assert_ne!(
        verify["status"], "error",
        "ledger corrupted under concurrent writers: {verify}"
    );
}

#[test]
fn worker_crash_mid_plan_reports_failure_and_never_claims_pass() {
    let ws = TestWorkspace::new("fault-worker-crash");
    ws.init();
    ws.write_user_team("reasonix", Some("reasonix"));

    write_executable(
        &ws.bin,
        "claude",
        &fixture_script("claude/plan_valid.jsonl", 0),
    );
    // Simulate a worker killed mid-execution (exit 137, SIGKILL).
    let crashing_reasonix = r#"#!/bin/sh
printf 'partial work before crash\n'
exit 137
"#;
    write_executable(&ws.bin, "reasonix", crashing_reasonix);

    let mut command = ws.command();
    ws.with_bin_on_path(&mut command);
    command.args([
        "--json",
        "run",
        "--role",
        "orchestrator",
        "--harness",
        "claude",
        "run plan with crashing worker",
    ]);
    let output = command.output().expect("spawn morpheus");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked at"),
        "morpheus panicked on worker crash:\n{stderr}"
    );
    assert!(
        !stdout.contains(r#""plan_status": "pass""#),
        "crashed worker plan must never report pass\nstdout:\n{stdout}"
    );
    ws.run_ok(&["--json", "ledger", "verify"]);
}
