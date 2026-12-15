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

// --- Session retrieval under scale and bounded-search faults -----------------
//
// Two published beta.3 defects:
//   1. a pre-filter cap of 200 collected sessions hid an older primary
//      conversation behind newer sidechains from both search and inspect;
//   2. raw-content search stopped at 256 KiB, so a marker past that window
//      (and the latest message in a bounded excerpt) disappeared.
//
// These fixtures drive the compiled binary and assert the durable properties:
// limits are applied after semantic filtering, exact ids resolve regardless of
// recency, the whole body is searched, the excerpt keeps the newest content,
// and an incomplete search says so instead of claiming completeness.

use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

fn set_mtime_secs(path: &Path, seconds: u64) {
    let file = std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap_or_else(|error| panic!("open {}: {error}", path.display()));
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
        .expect("set fixture mtime");
}

fn claude_row(role: &str, content: &str, sidechain: bool) -> String {
    json!({
        "type": role,
        "isSidechain": sidechain,
        "message": {"role": role, "content": content},
    })
    .to_string()
}

fn write_claude_primary(project: &Path, id: &str, rows: &[String]) -> PathBuf {
    std::fs::create_dir_all(project).expect("project dir");
    let path = project.join(format!("{id}.jsonl"));
    std::fs::write(&path, rows.join("\n") + "\n").expect("write primary session");
    path
}

fn write_claude_sidechain(project: &Path, id: &str, text: &str) -> PathBuf {
    let subagents = project.join("subagents");
    std::fs::create_dir_all(&subagents).expect("subagents dir");
    let path = subagents.join(format!("{id}.jsonl"));
    std::fs::write(&path, claude_row("user", text, true) + "\n").expect("write sidechain");
    path
}

#[test]
fn ten_thousand_newer_sidechains_never_hide_the_oldest_primary_session() {
    let ws = TestWorkspace::new("fault-session-scale");
    ws.init();
    let project = ws.home.join(".claude").join("projects").join("bulk");

    const SIDECHAINS: usize = 10_000;
    const PRIMARY_TITLE: &str = "OLDEST-PRIMARY-UNIQUE-TEXT-0042";

    let primary = write_claude_primary(
        &project,
        "primary-oldest",
        &[
            claude_row("user", PRIMARY_TITLE, false),
            claude_row("assistant", "older primary work", false),
        ],
    );
    // Every sidechain is newer than the primary, so a recency-first collection
    // cap of any small size would push the primary out of the window.
    set_mtime_secs(&primary, 1_000_000);

    let seed_started = Instant::now();
    for index in 0..SIDECHAINS {
        write_claude_sidechain(
            &project,
            &format!("side-{index:05}"),
            &format!("SIDECHAIN-ONLY-{index:05} delegated work"),
        );
    }
    let seed_time = seed_started.elapsed();
    assert!(
        std::fs::metadata(&primary).expect("primary metadata").len() > 0,
        "primary fixture exists"
    );

    // Defect 1a: exact id resolution must not depend on recency.
    let inspect_started = Instant::now();
    let inspect = ws.run(&["--json", "sessions", "inspect", "primary-oldest"]);
    let inspect_time = inspect_started.elapsed();
    assert!(
        inspect.status.success(),
        "the oldest primary must resolve by exact id behind {SIDECHAINS} newer \
         sidechains\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&inspect.stdout),
        String::from_utf8_lossy(&inspect.stderr)
    );
    let inspected = support::json_stdout(&inspect);
    assert_eq!(inspected["session"]["id"], "primary-oldest");

    // Defect 1b: a title/excerpt query must find it after child filtering.
    let search_started = Instant::now();
    let search = ws.run(&["--json", "sessions", "search", "OLDEST-PRIMARY-UNIQUE-TEXT"]);
    let search_time = search_started.elapsed();
    assert!(
        search.status.success(),
        "session search failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&search.stdout),
        String::from_utf8_lossy(&search.stderr)
    );
    let found = support::json_stdout(&search);
    let sessions = found["sessions"].as_array().expect("sessions array");
    assert!(
        sessions.iter().any(|row| row["id"] == "primary-oldest"),
        "the oldest primary must survive child filtering and the result cap; \
         search returned {found}"
    );
    assert_eq!(
        found["complete"], true,
        "search that reaches every candidate is complete: {found}"
    );
    assert!(
        found["scanned"].as_u64().unwrap_or(0) >= SIDECHAINS as u64,
        "discovery must have walked every candidate, got {found}"
    );

    // Bound the regression signal without claiming machine-independent speed.
    assert!(
        inspect_time < Duration::from_secs(60),
        "inspect over {SIDECHAINS} sessions took {inspect_time:?}"
    );
    assert!(
        search_time < Duration::from_secs(60),
        "search over {SIDECHAINS} sessions took {search_time:?}"
    );
    eprintln!(
        "seeded {} sessions in {seed_time:?}; inspect {inspect_time:?}; \
         search {search_time:?}",
        SIDECHAINS + 1
    );
}

#[test]
fn content_search_spans_the_whole_large_session_and_excerpt_keeps_the_latest_message() {
    let ws = TestWorkspace::new("fault-session-large-content");
    ws.init();
    let project = ws.home.join(".claude").join("projects").join("large");

    const OPENING: &str = "OPENING-MARKER-AAA-7101";
    const MIDDLE: &str = "MIDDLE-MARKER-BBB-7102";
    const FINAL: &str = "FINAL-ASSISTANT-MARKER-CCC-7103";
    const LATEST: &str = "LATEST-USER-MARKER-ZZZ-7104";

    let filler = "x".repeat(1_020);
    let mut rows = vec![claude_row("user", OPENING, false)];
    for index in 0..260 {
        rows.push(claude_row(
            "assistant",
            &format!("filler-open-{index:04}-{filler}"),
            false,
        ));
    }
    rows.push(claude_row("assistant", MIDDLE, false));
    for index in 0..260 {
        rows.push(claude_row(
            "assistant",
            &format!("filler-mid-{index:04}-{filler}"),
            false,
        ));
    }
    rows.push(claude_row("assistant", FINAL, false));
    for index in 0..200 {
        rows.push(claude_row(
            "assistant",
            &format!("filler-tail-{index:04}-{filler}"),
            false,
        ));
    }
    // The newest user message is larger than the old 16 KiB tail window. Its
    // marker sits at the very end, so an excerpt that keeps only the head of a
    // reverse scan (or drops a split line) loses exactly what the user needs.
    let mut latest = String::from("latest request context: ");
    latest.push_str(&"y".repeat(40 * 1024));
    latest.push(' ');
    latest.push_str(LATEST);
    rows.push(claude_row("user", &latest, false));

    let path = write_claude_primary(&project, "large-conversation", &rows);
    let size = std::fs::metadata(&path)
        .expect("large fixture metadata")
        .len();
    assert!(
        size > 800 * 1024,
        "fixture must exceed the old 256 KiB search cap (got {size} bytes)"
    );
    assert!(
        size < 1024 * 1024,
        "fixture stays near 840 KiB (got {size})"
    );

    for needle in [OPENING, MIDDLE, FINAL, LATEST] {
        let output = ws.run(&["--json", "sessions", "search", needle]);
        assert!(
            output.status.success(),
            "search {needle} failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let value = support::json_stdout(&output);
        let sessions = value["sessions"].as_array().expect("sessions array");
        assert_eq!(
            sessions.len(),
            1,
            "search {needle} over a {size}-byte session must find it: {value}"
        );
        assert_eq!(sessions[0]["id"], "large-conversation");
        if needle == LATEST {
            let excerpt = sessions[0]["excerpt"].as_str().unwrap_or("");
            assert!(
                excerpt.contains(LATEST),
                "bounded excerpt must retain the newest user message marker; \
                 excerpt was {excerpt:?}"
            );
        }
        assert_eq!(
            value["complete"], true,
            "a full scan that found a match is complete: {value}"
        );
    }
}

#[test]
fn result_limits_apply_after_filtering_and_incomplete_searches_say_so() {
    let ws = TestWorkspace::new("fault-session-limit");
    ws.init();
    let project = ws.home.join(".claude").join("projects").join("limits");

    const PRIMARIES: usize = 3;
    const CHILDREN: usize = 400;
    for index in 0..PRIMARIES {
        let path = write_claude_primary(
            &project,
            &format!("primary-{index}"),
            &[claude_row("user", "COMMON-TOPIC-PRIMARY signal", false)],
        );
        set_mtime_secs(&path, 2_000_000 + index as u64);
    }
    // Newer children fill any pre-filter window; a limit applied before the
    // child filter would return nothing at all.
    for index in 0..CHILDREN {
        write_claude_sidechain(
            &project,
            &format!("child-{index:03}"),
            "COMMON-TOPIC-CHILD delegated signal",
        );
    }

    let all = ws.run(&["--json", "sessions", "search", "COMMON-TOPIC-PRIMARY"]);
    assert!(all.status.success());
    let all = support::json_stdout(&all);
    let sessions = all["sessions"].as_array().expect("sessions array");
    assert_eq!(
        sessions.len(),
        PRIMARIES,
        "every primary is returned after children are filtered: {all}"
    );
    assert!(
        sessions.iter().all(|row| row["is_child"] == false),
        "children never leak into the primary listing: {all}"
    );
    assert_eq!(all["complete"], true);
    assert!(
        all["scanned"].as_u64().unwrap_or(0) >= (PRIMARIES + CHILDREN) as u64,
        "the walk reached every candidate: {all}"
    );

    let limited = ws.run(&[
        "--json",
        "sessions",
        "search",
        "--limit",
        "2",
        "COMMON-TOPIC-PRIMARY",
    ]);
    assert!(limited.status.success());
    let limited = support::json_stdout(&limited);
    assert_eq!(
        limited["sessions"]
            .as_array()
            .expect("sessions array")
            .len(),
        2,
        "the limit is applied to filtered matches: {limited}"
    );
    assert_eq!(
        limited["complete"], false,
        "stopping at a limit must be reported as incomplete: {limited}"
    );
    assert_eq!(
        limited["stop_reason"], "limit",
        "the incomplete reason is explicit: {limited}"
    );
}

#[test]
fn adversarial_harness_stream_fuzz_never_panics_or_executes_accidental_plan() {
    let ws = TestWorkspace::new("fault-cli-parser-fuzz");
    ws.init();

    // Fake claude emitting truncated JSON, invalid UTF-8 boundaries, deeply
    // nested brackets, malformed sub-agent events, and prose-wrapped plan
    // lookalikes that must never trigger accidental plan execution or panic.
    let script = r#"#!/bin/sh
python3 - <<'PY'
import sys

lines = [
    b'{"type":"system","subtype":"init","session_id":"--flag-inject"}\n',
    b'{"type":"assistant","message":{"content":[{"type":"tool_use","id":"","name":"Task","input":{"prompt":"x"}}]}\n',
    b'\xff\xfe{"type":"stream_event","event":{"delta":{"text":"' + b'[' * 200 + b'\n',
    b'{"type":"assistant","parent_tool_use_id":"unknown","message":{"content":[{"type":"text","text":"' + ('🚀日本語' * 20).encode('utf-8')[:73] + b'"}]}}\n',
    b'{"type":"result","subtype":"success","is_error":false,"result":"Here is a prose example only:\\n```json\\n{\\"goal\\":\\"do not run\\",\\"steps\\":[{\\"id\\":\\"s1\\",\\"role\\":\\"implementer\\",\\"task\\":\\"never\\"}]}\\n```\\nEnd of explanation."}\n',
]
for raw in lines:
    sys.stdout.buffer.write(raw)
sys.stdout.buffer.flush()
PY
exit 0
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
        "fuzz cli parser stream",
    ]);
    let output = command.output().expect("spawn morpheus");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked at"),
        "morpheus panicked on adversarial harness stream:\n{stderr}"
    );
    assert!(
        output.status.success(),
        "valid exit-0 stream with noisy lines should complete cleanly\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        stderr
    );
    let value = support::json_stdout(&output);
    assert!(
        value["plan"].is_null(),
        "adversarial prose-wrapped output must never trigger plan execution: {value}"
    );
    ws.run_ok(&["--json", "ledger", "verify"]);
}
