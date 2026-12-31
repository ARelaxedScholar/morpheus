//! Plan acceptance through the real terminal: a planner reply becomes a
//! reviewable card, acceptance dispatches real child processes, the reviewer
//! validates the artifact, and the synthesis lands in the transcript.

mod support;

use std::path::Path;
use std::time::Duration;
use support::harness::{fixture_script, write_executable};
use support::provider::{Chunk, FakeProvider};
use support::TestWorkspace;

const START: Duration = Duration::from_secs(45);

fn install_fake_harnesses(ws: &TestWorkspace) -> std::path::PathBuf {
    let impl_calls = ws.bin.join("impl.calls");
    let rev_calls = ws.bin.join("rev.calls");
    let impl_ppid = ws.bin.join("impl.ppid");
    let script = format!(
        r#"#!/bin/sh
case "$*" in
  *"[MORPHEUS REVIEWER]"*)
    n=$(cat '{rev}' 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > '{rev}'
    printf '%s' '{{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"num_turns":1,"result":"{{\"verdict\":\"PASS\",\"findings\":[]}}"}}'
    ;;
  *"[MORPHEUS IMPLEMENTER]"*)
    n=$(cat '{imp}' 2>/dev/null || echo 0); n=$((n+1)); echo "$n" > '{imp}'
    echo "$PPID" > '{ppid}'
    printf '%s' '{{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"num_turns":1,"result":"implemented the fixture"}}'
    ;;
  *)
    printf '%s' '{{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"num_turns":1,"result":"unexpected role"}}'
    ;;
esac
"#,
        rev = rev_calls.display(),
        imp = impl_calls.display(),
        ppid = impl_ppid.display()
    );
    write_executable(&ws.bin, "reasonix", &script);

    let plan = fixture_script("claude/plan_valid.jsonl", 0);
    let synthesis = fixture_script("claude/synthesis_ok.jsonl", 0);
    let claude = format!(
        "#!/bin/sh\ncase \"$*\" in\n  *\"verdict=PASS\"*)\n{synthesis}\n    ;;\n  *)\n{plan}\n    ;;\nesac\n",
        synthesis = synthesis.trim_start_matches("#!/bin/sh\n"),
        plan = plan.trim_start_matches("#!/bin/sh\n")
    );
    write_executable(&ws.bin, "claude", &claude);
    impl_calls
}

#[test]
fn a_proposed_plan_is_reviewed_accepted_and_run_as_real_child_processes() {
    let ws = TestWorkspace::new("tui-plan");
    ws.init();
    ws.write_user_team("reasonix", Some("reasonix"));
    let impl_calls = install_fake_harnesses(&ws);
    let rev_calls = ws.bin.join("rev.calls");
    let impl_ppid = ws.bin.join("impl.ppid");

    // The planner is external; the provider only has to exist so the TUI can
    // prewarm without reaching the internet.
    let provider = FakeProvider::start(|_body, _index| {
        vec![Chunk::text("unused"), Chunk::Finish("stop"), Chunk::Done]
    });

    let mut tui = ws.spawn_pane_with_env(
        &[
            "--role",
            "orchestrator",
            "--harness",
            "claude",
            "--provider",
            "ollama",
            "--base-url",
            &provider.base_url(),
        ],
        44,
        140,
        &[
            ("PATH", ws.path_env()),
            ("OLLAMA_HOST", provider.base_url()),
            ("HOSTNAME", "testhost".to_string()),
        ],
    );
    tui.wait_for_text("orchestrate a task", START);

    let typed_at = std::time::Instant::now();
    tui.write_text("delegate the fixture work").expect("type");
    tui.enter().expect("enter");

    // The plan card is visible and nothing has been dispatched yet.
    tui.wait_for_text("plan ready", Duration::from_secs(30));
    assert_eq!(
        count_calls(&impl_calls),
        0,
        "a proposed plan must not dispatch before acceptance\n{}",
        tui.dump()
    );
    tui.wait_for_text("accept", Duration::from_secs(10));
    assert!(
        typed_at.elapsed() < Duration::from_secs(20),
        "plan generation took too long"
    );

    tui.write_text("a").expect("accept plan");
    tui.wait_for_text("Synthesis: PASS", START);
    assert_eq!(count_calls(&impl_calls), 1, "{}", tui.dump());
    assert_eq!(count_calls(&rev_calls), 1, "{}", tui.dump());

    // The implementer ran in its own `morpheus run` process, not the TUI
    // process itself: its parent is a different process id.
    let parent = std::fs::read_to_string(&impl_ppid)
        .expect("implementer recorded its parent")
        .trim()
        .parse::<u32>()
        .expect("ppid is a number");
    assert_ne!(
        parent,
        tui.pid(),
        "the step did not cross a process boundary"
    );

    // The child's own tab is durable: one ledger file ending in -implementer.
    let state = ws.home.join(".local/share/morpheus/profiles/default/logs");
    let child_logs: Vec<String> = std::fs::read_dir(&state)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| name.ends_with("-implementer.jsonl"))
                .collect()
        })
        .unwrap_or_default();
    assert!(
        !child_logs.is_empty(),
        "the delegated child left no separate ledger tab\n{}",
        tui.dump()
    );
    let child_rows = std::fs::read_to_string(state.join(&child_logs[0])).unwrap_or_default();
    assert!(
        child_rows.contains("RequestShaped"),
        "child tab has no shaped request"
    );
    assert!(
        child_rows.contains("reasonix"),
        "child tab did not record the delegated harness"
    );

    tui.wait_for_text("Ctrl+C quit", START);
    tui.write_text("/resume").unwrap();
    tui.enter().unwrap();
    tui.wait_for_text("2 sub hidden", START);
    assert!(!tui.screen_text().contains("[sub]"), "{}", tui.dump());
    tui.write_text("agents:true role:reviewer").unwrap();
    tui.wait_for_text("reviewer · step s2", START);
    assert!(tui.screen_text().contains("[sub]"), "{}", tui.dump());
    assert!(!tui.screen_text().contains("implementer · step s1"));
    tui.enter().unwrap();
    tui.wait_for_text("switched to tab", START);

    tui.write_text("/quit").expect("type quit");
    tui.enter().expect("enter");
    let code = tui
        .wait_for_exit(Duration::from_secs(20))
        .unwrap_or_else(|| panic!("TUI did not exit\n{}", tui.dump()));
    assert_eq!(code, 0, "clean exit\n{}", tui.dump());
}

fn count_calls(path: &Path) -> usize {
    std::fs::read_to_string(path)
        .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
        .unwrap_or(0)
}

#[test]
fn authorize_once_runs_two_incremental_actions_and_retains_monitor_tabs() {
    let ws = TestWorkspace::new("incremental-tui");
    ws.init();
    ws.write_user_team("reasonix", Some("reasonix"));
    let calls = install_fake_harnesses(&ws);
    write_executable(
        &ws.bin,
        "claude",
        r#"#!/bin/sh
case "$*" in
 *"verdict=PASS"*) reply='INCREMENTAL-COMPLETE' ;;
 *"implemented the fixture"*) reply='{\"action\":\"delegate\",\"role\":\"reviewer\",\"task\":\"audit fixture\"}' ;;
 *) reply='{\"action\":\"delegate\",\"role\":\"implementer\",\"task\":\"fix fixture\"}' ;;
esac
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":12,"num_turns":1,"result":"%s"}\n' "$reply"
"#,
    );
    let provider = FakeProvider::start(|_body, _index| {
        vec![Chunk::text("unused"), Chunk::Finish("stop"), Chunk::Done]
    });

    let mut tui = ws.spawn_pane_with_env(
        &[
            "--role",
            "orchestrator",
            "--harness",
            "claude",
            "--provider",
            "ollama",
            "--base-url",
            &provider.base_url(),
        ],
        44,
        140,
        &[
            ("PATH", ws.path_env()),
            ("OLLAMA_HOST", provider.base_url()),
            ("HOSTNAME", "testhost".to_string()),
        ],
    );
    tui.wait_for_text("orchestrate a task", START);

    tui.write_text("fix and verify fixture").unwrap();
    tui.enter().unwrap();
    let wait = Duration::from_secs(8);
    tui.wait_for_text("allow turn delegations", wait);
    assert!(!calls.exists());
    tui.write_text("u").unwrap();
    tui.wait_for_text("INCREMENTAL-COMPLETE", wait);
    assert_eq!(std::fs::read_to_string(calls).unwrap().trim(), "1");
    assert_eq!(
        std::fs::read_to_string(ws.bin.join("rev.calls"))
            .unwrap()
            .trim(),
        "1"
    );
    tui.alt('a').unwrap();
    tui.wait_for_text("2 total", wait);
}

#[test]
fn yolo_flag_auto_approves_plan_and_runs_without_waiting_for_operator() {
    let ws = TestWorkspace::new("tui-plan-yolo");
    ws.init();
    ws.write_user_team("reasonix", Some("reasonix"));
    let impl_calls = install_fake_harnesses(&ws);
    let rev_calls = ws.bin.join("rev.calls");

    let provider = FakeProvider::start(|_body, _index| {
        vec![Chunk::text("unused"), Chunk::Finish("stop"), Chunk::Done]
    });

    let mut tui = ws.spawn_pane_with_env(
        &[
            "--yolo",
            "--role",
            "orchestrator",
            "--harness",
            "claude",
            "--provider",
            "ollama",
            "--base-url",
            &provider.base_url(),
        ],
        44,
        140,
        &[
            ("PATH", ws.path_env()),
            ("OLLAMA_HOST", provider.base_url()),
            ("HOSTNAME", "testhost".to_string()),
        ],
    );
    tui.wait_for_text("YOLO", START);
    tui.wait_for_text("orchestrate a task", START);

    tui.write_text("delegate the fixture work").expect("type");
    tui.enter().expect("enter");

    // In YOLO mode, the plan auto-approves without pressing `a` and finishes synthesis.
    tui.wait_for_text("Synthesis: PASS", START);
    assert_eq!(count_calls(&impl_calls), 1, "{}", tui.dump());
    assert_eq!(count_calls(&rev_calls), 1, "{}", tui.dump());

    tui.write_text("/quit").expect("type quit");
    tui.enter().expect("enter");
    let code = tui
        .wait_for_exit(Duration::from_secs(20))
        .unwrap_or_else(|| panic!("TUI did not exit\n{}", tui.dump()));
    assert_eq!(code, 0, "clean exit\n{}", tui.dump());
}
