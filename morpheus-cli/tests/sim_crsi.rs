//! Compiled-binary CLI, live TCP HTTP provider, and real POSIX PTY acceptance
//! tests for Self-Improvement Memory (SIM) and Continual Recursive
//! Self-Improvement (CRSI, arXiv:2611.18856v2).

mod support;

use serde_json::json;
use std::time::Duration;
use support::provider::{Chunk, FakeProvider};
use support::TestWorkspace;

#[test]
fn cli_sim_lifecycle_merges_identical_root_causes_and_carries_across_swap_handoff() {
    let ws = TestWorkspace::new("sim-cli-lifecycle");
    ws.init();

    // 1. Before any SIM record exists, `morpheus swap --json` emits no SIM bloat.
    let swap_empty = ws.run_json(&[
        "swap",
        "--from",
        "claude",
        "--to",
        "agy",
        "--intent",
        "Implement waveguide router",
    ]);
    assert!(
        swap_empty["packet"].get("sim_summary").is_none(),
        "empty SIM must omit sim_summary from sealed HandoffPacket: {swap_empty}"
    );
    assert!(
        swap_empty["packet"].get("sim_receipt").is_none(),
        "empty SIM must omit sim_receipt from sealed HandoffPacket: {swap_empty}"
    );

    // 2. Record a source attempt with 1 realized and 1 unresolved prediction,
    //    then a target attempt with whitespace-varied identical root cause.
    let diff_path = ws.write("sample.diff", "+++ AGENTS.md\n+check optimality bound\n");
    let rec1 = ws.run_json(&[
        "sim",
        "record",
        "--problem",
        "  Premature   completion without execution check ",
        "--what",
        "Add execution gating interlock",
        "--rationale",
        "Block task_complete when zero commands executed",
        "--file",
        "AGENTS.md",
        "--predicted",
        "git-webserver",
        "--predicted",
        "waveguide-routing",
        "--fixed",
        "git-webserver",
        "--passed",
        "40",
        "--total",
        "50",
        "--domain",
        "coding",
        "--benchmark",
        "tb2.1",
        "--policy",
        "claude-opus-5.5",
        "--stage",
        "source",
        "--round",
        "6",
        "--diff-file",
        diff_path.to_str().unwrap(),
    ]);
    assert_eq!(rec1["problem_id"], "P1");
    assert_eq!(rec1["problem_count"], 1);
    assert_eq!(rec1["attempt_count"], 1);

    let rec2 = ws.run_json(&[
        "sim",
        "record",
        "--problem",
        "Premature completion without execution check",
        "--what",
        "Add suboptimality bound comparison notice",
        "--rationale",
        "Feasibility check passed while objective cost remained suboptimal",
        "--file",
        "AGENTS.md",
        "--predicted",
        "waveguide-routing",
        "--passed",
        "45",
        "--total",
        "50",
        "--domain",
        "coding",
        "--benchmark",
        "tb4",
        "--policy",
        "gemini-3.8-flash",
        "--stage",
        "target",
        "--round",
        "2",
    ]);
    assert_eq!(
        rec2["problem_id"], "P1",
        "identical normalized root cause must merge into P1"
    );
    assert_eq!(rec2["problem_count"], 1);
    assert_eq!(rec2["attempt_count"], 2);

    // 3. Verify `list --unresolved`, `show P1`, and `render` under Full vs Problem-Only.
    let unresolved = ws.run_json(&["sim", "list", "--unresolved"]);
    assert_eq!(unresolved["matched_count"], 1);

    let shown = ws.run_json(&["sim", "show", "P1"]);
    assert_eq!(shown["problem"]["opened_round"], 6);
    assert_eq!(shown["problem"]["attempts"].as_array().unwrap().len(), 2);
    assert!(shown["problem"]["attempts"][0]["diff_handle"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));

    let full_render = ws.run_json(&["sim", "render", "--condition", "full"]);
    assert_eq!(full_render["visible_problems"], 1);
    assert_eq!(full_render["visible_attempts"], 2);
    assert!(full_render["prompt_block"]
        .as_str()
        .unwrap()
        .contains("Appendix D.2"));
    assert!(full_render["prompt_block"]
        .as_str()
        .unwrap()
        .contains("claude-opus-5.5"));

    let prob_render = ws.run_json(&["sim", "render", "--condition", "problem-only"]);
    assert_eq!(prob_render["visible_problems"], 1);
    assert_eq!(prob_render["visible_attempts"], 0);
    assert!(!prob_render["prompt_block"]
        .as_str()
        .unwrap()
        .contains("claude-opus-5.5"));

    // 4. `morpheus swap` across harnesses now carries `sim_summary` + readable `sim_receipt`.
    let swap_sim = ws.run_json(&[
        "swap",
        "--from",
        "claude",
        "--to",
        "agy",
        "--intent",
        "Continue waveguide router optimization",
    ]);
    let summary = swap_sim["packet"]["sim_summary"]
        .as_str()
        .expect("sim_summary present");
    assert!(summary.contains("Premature completion without execution check"));
    assert!(summary.contains("reassess model-specific"));
    let receipt = swap_sim["packet"]["sim_receipt"]
        .as_str()
        .expect("sim_receipt present");
    let handle_out = ws.run_json(&["handles", "get", receipt]);
    assert!(handle_out["text"]
        .as_str()
        .unwrap_or_default()
        .contains("Add suboptimality bound comparison notice"));
}

#[test]
fn cli_crsi_evolve_over_live_http_provider_enforces_held_out_firewall_and_beats_no_sim() {
    // End-to-end compiled-binary test driving `morpheus evolve` over a real TCP
    // OpenAI-compatible HTTP server (`FakeProvider`), verifying:
    // 1. Zero held-out task IDs or held-out verifier outputs ever cross the HTTP wire.
    // 2. With inherited source SIM (`--condition full`), the HTTP Proposer sees
    //    the inherited diagnosis rationale and upgrades the harness to pass 100%
    //    of held-out target tasks, whereas `--condition harness-transfer` lacks
    //    the SIM block on the wire and finishes lower.
    let provider = FakeProvider::start(|req, _idx| {
        let messages = req
            .get("messages")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let all_wire: String = messages
            .iter()
            .filter_map(|m| m.get("content").and_then(|c| c.as_str()))
            .collect::<Vec<_>>()
            .join("\n");

        // Is this a Selector turn or a Proposer turn?
        let is_selector = all_wire.contains("Harness Selector");
        let reply = if is_selector {
            json!({ "selected_sample": 1 }).to_string()
        } else if all_wire.contains("<self_improvement_memory mode=\"full\">")
            && all_wire.contains("Source gate checks execution only")
        {
            // Full SIM gives the proposer the rationale behind `exec_check=true`,
            // so it preserves `exec_check=true` AND adds `optimality_check=true`!
            json!({
                "candidates": [{
                    "cited_problem_id": "P1",
                    "root_cause": "Premature completion without optimality check",
                    "what": "Keep execution gate and add optimality bound check",
                    "rationale": "Extend inherited execution gate rather than replacing it",
                    "predicted_tasks": ["ev-opt"],
                    "edits": [{
                        "path": "AGENTS.md",
                        "content": "exec_check=true\noptimality_check=true\n"
                    }]
                }]
            })
            .to_string()
        } else {
            // Without SIM rationale, proposer replaces `AGENTS.md` with only the
            // new target check, accidentally dropping the inherited `exec_check=true`!
            json!({
                "candidates": [{
                    "cited_problem_id": null,
                    "root_cause": "Missing optimality check",
                    "what": "Write optimality check rule",
                    "rationale": "Fix failing target task",
                    "predicted_tasks": ["ev-opt"],
                    "edits": [{
                        "path": "AGENTS.md",
                        "content": "optimality_check=true\n"
                    }]
                }]
            })
            .to_string()
        };
        vec![Chunk::text(reply), Chunk::Finish("stop"), Chunk::Done]
    });

    let run_arm = |label: &str, condition: &str| -> serde_json::Value {
        let ws = TestWorkspace::new(label);
        ws.init();
        // Both arms start from the exact same source-evolved `AGENTS.md` (`H_src*`).
        ws.write("AGENTS.md", "exec_check=true\n");

        let check_exec = ws.write(
            "verifiers/check_exec.sh",
            "#!/bin/sh\ngrep -q 'exec_check=true' AGENTS.md\n",
        );
        let check_opt = ws.write(
            "verifiers/check_opt.sh",
            "#!/bin/sh\nif [ \"$1\" = \"held\" ]; then echo 'SECRET_HELD_OUT_TRACE_8842' >&2; fi\ngrep -q 'optimality_check=true' AGENTS.md\n",
        );

        let suite_path = ws.write(
            "suite.json",
            &serde_json::to_string_pretty(&json!({
                "domain": "coding",
                "benchmark": "tb4-mini",
                "rollouts_per_task": 1,
                "tasks": [
                    {
                        "id": "ev-exec",
                        "split": "evolve",
                        "verify_argv": ["sh", check_exec.to_str().unwrap(), "evolve"]
                    },
                    {
                        "id": "ev-opt",
                        "split": "evolve",
                        "verify_argv": ["sh", check_opt.to_str().unwrap(), "evolve"]
                    },
                    {
                        "id": "ho-secret-exec",
                        "split": "held_out",
                        "verify_argv": ["sh", check_exec.to_str().unwrap(), "held"]
                    },
                    {
                        "id": "ho-secret-opt",
                        "split": "held_out",
                        "verify_argv": ["sh", check_opt.to_str().unwrap(), "held"]
                    }
                ]
            }))
            .unwrap(),
        );

        let sim_file = ws.write(
            "inherited_sim.json",
            &serde_json::to_string_pretty(&json!({
                "schema_version": 1,
                "problems": [{
                    "id": "P1",
                    "name": "Premature completion without optimality check",
                    "opened_round": 1,
                    "attempts": [{
                        "round": 1,
                        "sample": 1,
                        "accepted": true,
                        "what": "Add exec_check=true rule",
                        "rationale": "Source gate checks execution only; keep exec_check=true intact when extending",
                        "files": ["AGENTS.md"],
                        "predicted": ["src-1"],
                        "fixed": ["src-1"],
                        "missed": [],
                        "passed": 2,
                        "total": 2,
                        "domain": "coding",
                        "benchmark": "tb2.1",
                        "policy": "gemini-3.8-flash",
                        "stage": "source"
                    }]
                }]
            }))
            .unwrap(),
        );

        ws.run_json(&[
            "evolve",
            "--suite",
            suite_path.to_str().unwrap(),
            "--sim-file",
            sim_file.to_str().unwrap(),
            "--condition",
            condition,
            "--rounds",
            "1",
            "--candidates",
            "1",
            "--policy",
            "gemini-3.8-flash",
            "--provider",
            "ollama",
            "--model",
            "test-optimizer",
            "--base-url",
            &provider.base_url(),
        ])
    };

    let rep_no_sim = run_arm("crsi-http-nosim", "harness-transfer");
    let rep_full_sim = run_arm("crsi-http-fullsim", "full");

    // Matched starting held-out score (50.0%), Full SIM reaches 100.0% while
    // Harness Transfer drops inherited `exec_check=true` and stays at 50.0%!
    assert_eq!(rep_no_sim["before_held_out"]["score_pct"], 50.0);
    assert_eq!(rep_full_sim["before_held_out"]["score_pct"], 50.0);
    assert_eq!(rep_no_sim["after_held_out"]["score_pct"], 50.0);
    assert_eq!(rep_full_sim["after_held_out"]["score_pct"], 100.0);
    assert_eq!(rep_full_sim["sim_attempts_count"], 2);

    // Inspect EVERY HTTP request body received by FakeProvider: zero held-out
    // task names or held-out stderr traces may appear anywhere on the wire!
    let wire_dump = provider.all_message_text();
    assert!(
        !wire_dump.contains("ho-secret-exec")
            && !wire_dump.contains("ho-secret-opt")
            && !wire_dump.contains("SECRET_HELD_OUT_TRACE_8842"),
        "held-out task ID or trace leaked over HTTP wire:\n{wire_dump}"
    );
}

#[test]
fn tui_sim_slash_commands_record_inspect_and_carry_across_swap_in_real_pty() {
    let ws = TestWorkspace::new("tui-sim-pty");
    ws.init();

    let mut tui = ws.spawn_pane(
        &[
            "--role",
            "free",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
        ],
        40,
        130,
    );
    tui.wait_for_text("Ctrl+C quit", Duration::from_secs(20));

    tui.write_text(
        "/sim record Premature completion :: Add optimality check :: Feasibility check missed cost gap\r",
    )
    .expect("type /sim record");
    tui.wait_for_text("sim recorded", Duration::from_secs(10));
    tui.wait_for_text("[P1]", Duration::from_secs(5));

    tui.write_text("/sim show P1\r").expect("type /sim show P1");
    tui.wait_for_text(
        "Feasibility check missed cost gap",
        Duration::from_secs(10),
    );

    tui.write_text("/status\r").expect("type /status");
    tui.wait_for_text("1 problems", Duration::from_secs(10));

    tui.write_text("/sim evolve\r").expect("type /sim evolve");
    tui.wait_for_text("morpheus evolve --suite", Duration::from_secs(10));

    // Actually execute `/swap claude` in the PTY and verify SIM persists and
    // carries across the harness switch.
    tui.write_text("/swap claude\r").expect("type /swap claude");
    tui.wait_for_text("claude", Duration::from_secs(10));
    tui.write_text("/sim show P1\r")
        .expect("type /sim show P1 after swap");
    tui.wait_for_text("Add optimality check", Duration::from_secs(10));

    tui.ctrl('c').expect("ctrl+c");
    tui.ctrl('c').expect("ctrl+c again");
    let code = tui
        .wait_for_exit(Duration::from_secs(15))
        .unwrap_or_else(|| panic!("TUI did not exit\n{}", tui.dump()));
    assert_eq!(code, 0, "clean exit\n{}", tui.dump());

    // Confirm the swapped handoff packet on disk carries the TUI-recorded SIM.
    let swap_out = ws.run_json(&[
        "swap",
        "--from",
        "morpheus",
        "--to",
        "claude",
        "--intent",
        "Continue after PTY swap",
    ]);
    assert!(
        swap_out["packet"]["sim_summary"]
            .as_str()
            .is_some_and(|s| s.contains("Premature completion")),
        "expected PTY-recorded SIM in swap handoff packet: {swap_out}"
    );
    assert!(
        swap_out["packet"]["sim_receipt"]
            .as_str()
            .is_some_and(|h| h.starts_with("sha256:")),
        "expected sim_receipt handle in swap handoff packet: {swap_out}"
    );
}
