//! Reviewer artifact validation through the real plan path.
//!
//! A reviewer that answers with prose must never be accepted as a passing
//! verdict, and the implementer's completed work must be preserved. The
//! barricade is the production one; the test deliberately does not disable it.

mod support;

use std::path::Path;
use support::harness::{fixture_script, write_executable};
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
