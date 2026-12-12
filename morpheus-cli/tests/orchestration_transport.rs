//! Orchestration transport acceptance.
//!
//! Every case runs the compiled binary against a fake `claude` CLI that emits
//! real `stream-json` records, and a fake `reasonix` that executes the plan's
//! implementer/reviewer steps. The production adapter, stream normalizer, plan
//! parser, validator, executor and reviewer barricade all run unchanged.
//!
//! Cases: valid, duplicated final response, partial stream followed by the
//! authoritative final answer, truncated-only, malformed-then-repaired, and a
//! delayed stream. None of these are model calls; they are deterministic
//! transport fixtures.

mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use support::harness::{fixture_script, write_executable};
use support::TestWorkspace;

fn fake_reasonix(dir: &Path) -> PathBuf {
    let impl_calls = dir.join("impl.calls");
    let rev_calls = dir.join("rev.calls");
    let script = format!(
        r#"#!/bin/sh
case "$*" in
  *"[MORPHEUS REVIEWER]"*)
    n=$(cat '{rev}' 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > '{rev}'
    printf '%s' '{{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"num_turns":1,"result":"{{\"verdict\":\"PASS\",\"findings\":[]}}"}}'
    ;;
  *"[MORPHEUS IMPLEMENTER]"*)
    n=$(cat '{imp}' 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > '{imp}'
    printf '%s' '{{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"num_turns":1,"result":"implemented the fixture"}}'
    ;;
  *"MORPHEUS PLAN RESULT"*)
    printf '%s' '{{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"num_turns":1,"result":"Synthesis: PASS. Fixture plan complete."}}'
    ;;
  *)
    printf '%s' '{{"type":"result","subtype":"error","is_error":true,"result":"unexpected role"}}'
    ;;
esac
"#,
        rev = rev_calls.display(),
        imp = impl_calls.display()
    );
    write_executable(dir, "reasonix", &script)
}

fn fixture_case(
    label: &str,
    fixture: &str,
    delay_ms: u64,
) -> (TestWorkspace, PathBuf, PathBuf, PathBuf) {
    let ws = TestWorkspace::new(label);
    ws.init();
    ws.write_user_team("reasonix", Some("reasonix"));
    let reasonix = fake_reasonix(&ws.bin);
    write_executable(&ws.bin, "claude", &fixture_script(fixture, delay_ms));
    let impl_calls = ws.bin.join("impl.calls");
    let rev_calls = ws.bin.join("rev.calls");
    (ws, reasonix, impl_calls, rev_calls)
}

fn run_orchestrator(ws: &TestWorkspace) -> std::process::Output {
    let mut command = ws.command();
    ws.with_bin_on_path(&mut command);
    command
        .arg("--json")
        .args([
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "claude",
            "delegate the fixture work",
        ])
        .output()
        .expect("spawn morpheus")
}

fn calls(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
        .unwrap_or(0)
}

#[test]
fn a_valid_plan_executes_exactly_once_through_the_claude_stream_json_adapter() {
    let (ws, _reasonix, impl_calls, rev_calls) =
        fixture_case("transport-valid", "claude/plan_valid.jsonl", 0);
    let output = run_orchestrator(&ws);
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = support::json_stdout(&output);
    assert_eq!(value["mode"], "plan_protocol");
    assert_eq!(value["status"], "pass", "{value:#}");
    assert_eq!(value["plan"]["steps"].as_array().unwrap().len(), 2);
    assert_eq!(value["plan"]["verdict"], "PASS");
    assert_eq!(calls(&impl_calls), 1, "implementer must run exactly once");
    assert_eq!(calls(&rev_calls), 1, "reviewer must run exactly once");
}

#[test]
fn a_duplicated_final_response_is_executed_once() {
    let (ws, _reasonix, impl_calls, rev_calls) =
        fixture_case("transport-dup", "claude/plan_duplicated.jsonl", 0);
    let output = run_orchestrator(&ws);
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = support::json_stdout(&output);
    assert_eq!(value["status"], "pass", "{value:#}");
    assert_eq!(calls(&impl_calls), 1, "duplicate final must not re-execute");
    assert_eq!(calls(&rev_calls), 1);
}

#[test]
fn a_partial_stream_followed_by_the_complete_final_answer_executes() {
    let (ws, _reasonix, impl_calls, rev_calls) =
        fixture_case("transport-partial", "claude/plan_partial_stream.jsonl", 0);
    let output = run_orchestrator(&ws);
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = support::json_stdout(&output);
    assert_eq!(
        value["status"], "pass",
        "a truncated streamed prefix must not hide the authoritative final plan: {value:#}"
    );
    assert_eq!(value["plan"]["steps"].as_array().unwrap().len(), 2);
    assert_eq!(calls(&impl_calls), 1);
    assert_eq!(calls(&rev_calls), 1);
}

#[test]
fn a_truncated_only_reply_is_never_executed() {
    let (ws, _reasonix, impl_calls, rev_calls) =
        fixture_case("transport-truncated", "claude/plan_truncated.jsonl", 0);
    let output = run_orchestrator(&ws);
    let value = support::json_stdout(&output);
    // A plan was never complete: the run must not dispatch it, and must end in
    // an explicit state rather than silently pretending the work happened.
    assert_ne!(
        value["status"], "pass",
        "a truncated plan cannot be reported as passed: {value:#}"
    );
    assert_eq!(calls(&impl_calls), 0, "truncated plan must not dispatch");
    assert_eq!(calls(&rev_calls), 0);
    assert!(
        value["mode"] == "plan_protocol" || value["mode"] == "native",
        "unexpected mode: {value:#}"
    );
}

#[test]
fn a_malformed_plan_is_repaired_through_a_real_second_transport_turn() {
    let ws = TestWorkspace::new("transport-malformed");
    ws.init();
    ws.write_user_team("reasonix", Some("reasonix"));
    fake_reasonix(&ws.bin);
    let valid = fixture_script("claude/plan_repair_valid.jsonl", 0);
    let malformed = fixture_script("claude/plan_malformed.jsonl", 0);
    let script = format!(
        "#!/bin/sh\nif printf '%s' \"$*\" | grep -q 'could not be executed'; then\n{valid}\nelse\n{malformed}\nfi\n",
        valid = valid.trim_start_matches("#!/bin/sh\n"),
        malformed = malformed.trim_start_matches("#!/bin/sh\n")
    );
    let claude = write_executable(&ws.bin, "claude", &script);
    let args = ws.bin.join("claude.args");
    // Record prompt turns so the repair can be proven, not inferred.
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n{}",
        args.display(),
        script.trim_start_matches("#!/bin/sh\n")
    );
    write_executable(&ws.bin, "claude", &script);
    let _ = claude;

    let output = run_orchestrator(&ws);
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = support::json_stdout(&output);
    assert_eq!(value["status"], "pass", "{value:#}");
    let turns = calls(&args);
    assert!(turns >= 2, "expected a repair turn, saw {turns}");
    assert_eq!(
        value["plan"]["repairs"], 1,
        "one automatic repair: {value:#}"
    );
    assert_eq!(calls(&ws.bin.join("impl.calls")), 1);
}

#[test]
fn a_delayed_stream_is_consumed_completely_before_the_plan_runs() {
    let (ws, _reasonix, impl_calls, rev_calls) =
        fixture_case("transport-delayed", "claude/plan_valid.jsonl", 200);
    let started = Instant::now();
    let output = run_orchestrator(&ws);
    let elapsed = started.elapsed();
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = support::json_stdout(&output);
    assert_eq!(value["status"], "pass", "{value:#}");
    assert!(
        elapsed >= Duration::from_millis(350),
        "the delayed stream finished suspiciously fast ({elapsed:?}); \
         the adapter may be skipping records"
    );
    assert_eq!(calls(&impl_calls), 1);
    assert_eq!(calls(&rev_calls), 1);
}
