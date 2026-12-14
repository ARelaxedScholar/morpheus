//! Reviewer artifact validation through the real plan path.
//!
//! A reviewer that answers with prose must never be accepted as a passing
//! verdict, and the implementer's completed work must be preserved. The
//! barricade is the production one; the test deliberately does not disable it.

mod support;

use std::path::{Path, PathBuf};
use support::harness::{fixture_script, result_envelope, write_executable};
use support::TestWorkspace;

fn fake_reasonix(ws: &TestWorkspace, verdict_mode: &str) -> std::path::PathBuf {
    let impl_calls = ws.bin.join("impl.calls");
    let script = format!(
        r#"#!/bin/sh
case "$*" in
  *"[MORPHEUS REVIEWER]"*)
    printf '%s' '{{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"num_turns":1,"result":"{verdict}"}}'
    ;;
  *"[MORPHEUS IMPLEMENTER]"*)
    echo x >> '{imp}'
    printf '%s' '{{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"num_turns":1,"result":"implemented and tested"}}'
    ;;
  *)
    printf '%s' '{{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"num_turns":1,"result":"Synthesis."}}'
    ;;
esac
"#,
        verdict = if verdict_mode == "prose" {
            "Looks good to me."
        } else {
            "{\\\"verdict\\\":\\\"PASS\\\",\\\"findings\\\":[]}"
        },
        imp = impl_calls.display()
    );
    write_executable(&ws.bin, "reasonix", &script);
    impl_calls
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

/// A fake reasonix reviewer that returns `replies` in order (the last reply
/// repeats). The implementer and the synthesis turn are fixed successes.
fn fake_reasonix_sequence(ws: &TestWorkspace, replies: &[&str]) -> PathBuf {
    assert!(!replies.is_empty(), "at least one reviewer reply");
    let impl_calls = ws.bin.join("impl.calls");
    let counter = ws.bin.join("reviewer.calls");
    let mut arms = String::new();
    for (index, reply) in replies.iter().enumerate() {
        arms.push_str(&format!(
            "      {}) cat <<'JSON'\n{}\nJSON\n         ;;\n",
            index + 1,
            result_envelope(reply)
        ));
    }
    let last = result_envelope(replies.last().expect("last reply"));
    let script = format!(
        r#"#!/bin/sh
case "$*" in
  *"[MORPHEUS REVIEWER]"*)
    n=$(cat '{counter}' 2>/dev/null || echo 0)
    n=$((n+1))
    echo "$n" > '{counter}'
    case "$n" in
{arms}      *) cat <<'JSON'
{last}
JSON
         ;;
    esac
    ;;
  *"[MORPHEUS IMPLEMENTER]"*)
    echo x >> '{impl_calls}'
    cat <<'JSON'
{impl}
JSON
    ;;
  *)
    cat <<'JSON'
{synthesis}
JSON
    ;;
esac
"#,
        counter = counter.display(),
        impl_calls = impl_calls.display(),
        arms = arms,
        last = last,
        impl = result_envelope("implemented and tested"),
        synthesis = result_envelope("Synthesis."),
    );
    write_executable(&ws.bin, "reasonix", &script);
    impl_calls
}

fn install_planner(ws: &TestWorkspace) {
    let plan = fixture_script("claude/plan_valid.jsonl", 0);
    let synthesis = fixture_script("claude/synthesis_ok.jsonl", 0);
    let script = format!(
        "#!/bin/sh\ncase \"$*\" in\n  *\"MORPHEUS PLAN RESULT\"*)\n{synthesis}\n    ;;\n  *)\n{plan}\n    ;;\nesac\n",
        synthesis = synthesis.trim_start_matches("#!/bin/sh\n"),
        plan = plan.trim_start_matches("#!/bin/sh\n")
    );
    write_executable(&ws.bin, "claude", &script);
}

#[test]
fn a_prose_reviewer_is_refused_and_the_implementer_work_is_kept() {
    let ws = TestWorkspace::new("reviewer-prose");
    ws.init();
    ws.write_user_team("reasonix", Some("reasonix"));
    install_planner(&ws);
    let impl_calls = fake_reasonix(&ws, "prose");

    let output = run_orchestrator(&ws);
    let value = support::json_stdout(&output);
    assert!(
        !output.status.success(),
        "a prose verdict must not produce a successful run: {value:#}"
    );
    assert_ne!(value["status"], "pass", "{value:#}");
    assert_eq!(value["ok"], false, "{value:#}");
    assert_eq!(value["plan"]["verdict"], serde_json::Value::Null);
    assert_eq!(
        count_lines(&impl_calls),
        1,
        "the implementer's completed work must be preserved"
    );
    let reviewer_step = value["plan"]["steps"]
        .as_array()
        .and_then(|steps| steps.iter().find(|step| step["role"] == "reviewer"))
        .expect("reviewer step");
    assert_eq!(reviewer_step["status"], "refused", "{value:#}");
    let detail = value["plan"]["steps"]
        .as_array()
        .and_then(|steps| steps.iter().find(|step| step["role"] == "reviewer"))
        .and_then(|step| step["output"].as_str())
        .unwrap_or_default();
    assert!(
        detail.contains("malformed_barricade_artifact")
            || detail.contains("artifact does not satisfy schema"),
        "the refusal must name the artifact problem: {detail}"
    );
}

#[test]
fn a_valid_structured_verdict_passes_with_the_same_plan() {
    // Control: the same plan and the same fake reviewer with a structured
    // verdict passes. This proves the refusal above is about the artifact, not
    // about the fixture being unable to succeed.
    let ws = TestWorkspace::new("reviewer-pass");
    ws.init();
    ws.write_user_team("reasonix", Some("reasonix"));
    install_planner(&ws);
    let impl_calls = fake_reasonix(&ws, "pass");

    let output = run_orchestrator(&ws);
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = support::json_stdout(&output);
    assert_eq!(value["status"], "pass", "{value:#}");
    assert_eq!(value["plan"]["verdict"], "PASS");
    assert_eq!(count_lines(&impl_calls), 1);
}

#[test]
fn a_prose_wrapped_verdict_passes_without_a_repair() {
    // One unambiguous JSON verdict surrounded by prose is transport
    // decoration; the barricade extracts it and returns canonical JSON.
    let ws = TestWorkspace::new("reviewer-prose-wrapped");
    ws.init();
    ws.write_user_team("reasonix", Some("reasonix"));
    install_planner(&ws);
    let impl_calls = fake_reasonix_sequence(
        &ws,
        &["Here is my verdict:\n```json\n{\"verdict\":\"PASS\",\"findings\":[]}\n```\nThanks!"],
    );

    let output = run_orchestrator(&ws);
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = support::json_stdout(&output);
    assert_eq!(value["status"], "pass", "{value:#}");
    assert_eq!(value["plan"]["verdict"], "PASS");
    assert_eq!(value["plan"]["verdict_repairs"], 0, "{value:#}");
    assert_eq!(count_lines(&impl_calls), 1);
}

#[test]
fn a_refused_prose_verdict_is_repaired_without_rerunning_the_implementer() {
    // The child reviewer is refused by the production barricade on its first
    // answer. The plan must route that refusal into execute_plan's bounded
    // verdict-repair loop, not fail the whole operation, and the retry passes.
    let ws = TestWorkspace::new("reviewer-prose-repair");
    ws.init();
    ws.write_user_team("reasonix", Some("reasonix"));
    install_planner(&ws);
    let impl_calls = fake_reasonix_sequence(
        &ws,
        &[
            "Looks good to me.",
            "{\"verdict\":\"PASS\",\"findings\":[]}",
        ],
    );

    let output = run_orchestrator(&ws);
    assert!(
        output.status.success(),
        "a refused prose verdict must be repaired rather than failing the plan\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = support::json_stdout(&output);
    assert_eq!(value["status"], "pass", "{value:#}");
    assert_eq!(value["plan"]["verdict"], "PASS", "{value:#}");
    assert_eq!(value["plan"]["verdict_repairs"], 1, "{value:#}");
    let reviewer_steps: Vec<&serde_json::Value> = value["plan"]["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .filter(|step| step["role"] == "reviewer")
        .collect();
    assert_eq!(reviewer_steps.len(), 2, "initial refusal plus one repair");
    assert_eq!(reviewer_steps[0]["status"], "refused", "{value:#}");
    assert_eq!(reviewer_steps[1]["status"], "ok", "{value:#}");
    assert_eq!(
        count_lines(&impl_calls),
        1,
        "a verdict-format repair must never re-run the implementer"
    );
}

#[test]
fn persistent_prose_fails_after_the_verdict_repair_budget() {
    let ws = TestWorkspace::new("reviewer-prose-exhausted");
    ws.init();
    ws.write_user_team("reasonix", Some("reasonix"));
    install_planner(&ws);
    let impl_calls = fake_reasonix_sequence(&ws, &["Looks good to me."]);

    let output = run_orchestrator(&ws);
    let value = support::json_stdout(&output);
    assert!(!output.status.success(), "{value:#}");
    assert_eq!(value["status"], "failed", "{value:#}");
    assert_eq!(value["plan"]["verdict"], serde_json::Value::Null);
    assert_eq!(value["plan"]["verdict_repairs"], 2, "{value:#}");
    assert_eq!(
        value["plan"]["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .filter(|step| step["role"] == "reviewer")
            .count(),
        3,
        "initial refusal plus two repairs: {value:#}"
    );
    assert_eq!(count_lines(&impl_calls), 1);
}

fn count_lines(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
        .unwrap_or(0)
}

/// A fake `opencode` reviewer that narrates before a tool call, then emits its
/// final JSON verdict in two streamed `text` parts. Only the terminal turn is
/// the artifact; the pre-tool narration must not poison the barricade.
fn fake_opencode_reviewer(ws: &TestWorkspace) {
    let script = r#"#!/bin/sh
cat <<'JSONL'
{"type":"step_start","part":{"type":"step-start"}}
{"type":"text","part":{"type":"text","text":"Let me verify the diff first."}}
{"type":"tool_use","part":{"type":"tool","tool":"shell","state":{"status":"completed","input":{"command":"git diff"},"output":"diff --git a/x b/x"}}}
{"type":"step_finish","part":{"type":"step-finish","reason":"tool-calls"}}
{"type":"step_start","part":{"type":"step-start"}}
{"type":"text","part":{"type":"text","text":"{\"verdict\":\"PASS\","}}
{"type":"text","part":{"type":"text","text":"\"findings\":[]}"}}
{"type":"step_finish","part":{"type":"step-finish","reason":"stop"}}
JSONL
"#;
    write_executable(&ws.bin, "opencode", script);
}

#[test]
fn a_multi_step_opencode_reviewer_keeps_only_its_final_json_verdict() {
    let ws = TestWorkspace::new("reviewer-opencode-multistep");
    ws.init();
    ws.write_user_team("reasonix", Some("opencode"));
    install_planner(&ws);
    let impl_calls = fake_reasonix(&ws, "pass");
    fake_opencode_reviewer(&ws);

    let output = run_orchestrator(&ws);
    assert!(
        output.status.success(),
        "pre-tool narration poisoned the reviewer artifact\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = support::json_stdout(&output);
    assert_eq!(value["status"], "pass", "{value:#}");
    assert_eq!(value["plan"]["verdict"], "PASS", "{value:#}");
    assert_eq!(count_lines(&impl_calls), 1);
}
