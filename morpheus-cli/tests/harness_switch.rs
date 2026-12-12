//! Harness and model switching through the production CLI.
//!
//! Two different external adapters answer in sequence in the same tab. The
//! conversation identity (tab), the hash-chained ledger and the recorded
//! harness/model route must all survive the switch.

mod support;

use support::harness::{result_envelope, write_executable};
use support::TestWorkspace;

fn fake_harness(ws: &TestWorkspace, name: &str, answer: &str) {
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{args}'\nprintf '%s' '{envelope}'\n",
        args = ws.bin.join(format!("{name}.args")).display(),
        envelope = result_envelope(answer).replace('\'', "'\\''")
    );
    write_executable(&ws.bin, name, &script);
}

#[test]
fn switching_harness_and_model_keeps_conversation_identity_and_the_chain() {
    let ws = TestWorkspace::new("harness-switch");
    ws.init();
    fake_harness(&ws, "claude", "CLAUDE-ANSWER-ONE");
    fake_harness(&ws, "pi", "PI-ANSWER-TWO");

    let run = |harness: &str, model: &str, prompt: &str| {
        let mut command = ws.command();
        ws.with_bin_on_path(&mut command);
        command
            .arg("--json")
            .args([
                "run",
                "--role",
                "free",
                "--harness",
                harness,
                "--model",
                model,
                prompt,
            ])
            .output()
            .expect("spawn morpheus")
    };

    let first = run("claude", "model-alpha", "first turn");
    assert!(
        first.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );
    let first_json = support::json_stdout(&first);
    assert_eq!(first_json["harness"], "claude", "{first_json:#}");
    assert_eq!(first_json["model"], "model-alpha");
    assert!(first_json["output"]
        .as_str()
        .unwrap_or_default()
        .contains("CLAUDE-ANSWER-ONE"));

    let second = run("pi", "model-beta", "second turn");
    assert!(
        second.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    let second_json = support::json_stdout(&second);
    assert_eq!(second_json["harness"], "pi", "{second_json:#}");
    assert_eq!(second_json["model"], "model-beta");
    assert!(second_json["output"]
        .as_str()
        .unwrap_or_default()
        .contains("PI-ANSWER-TWO"));

    // The switch happened in the same conversation (tab) and the ledger chain
    // still verifies end to end.
    let first_seq = first_json["ledger"]["seq"].as_u64().unwrap_or(0);
    let second_seq = second_json["ledger"]["seq"].as_u64().unwrap_or(0);
    assert!(
        first_seq < second_seq,
        "both turns must share one append-only chain ({first_seq} then {second_seq})"
    );
    let verify = ws.run(&["--json", "ledger", "verify"]);
    assert!(
        verify.status.success(),
        "ledger verify failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let rows = ws.run_json(&["ledger", "tail", "-n", "50"]);
    let harnesses: Vec<String> = rows["rows"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|row| {
            row.get("harness")
                .and_then(|value| value.as_str())
                .map(str::to_string)
        })
        .collect();
    assert!(
        harnesses.iter().any(|name| name == "claude"),
        "{harnesses:?}"
    );
    assert!(harnesses.iter().any(|name| name == "pi"), "{harnesses:?}");
}
