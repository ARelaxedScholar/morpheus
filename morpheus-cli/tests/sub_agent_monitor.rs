//! Phase Two acceptance: the live sub-agent monitor, driven through the real
//! terminal.
//!
//! The worker is a genuinely long-lived child of the production dispatch
//! path: it streams assistant text, then runs a real three-second `bash` tool.
//! The test inspects the *rendered monitor* while that worker is still running,
//! steers it through the actual TUI key path (`Alt+A`, `i`, text, Enter), and
//! then proves the worker received and acted on the instruction before it
//! completed.

mod support;

use std::time::Duration;
use support::provider::{Chunk, FakeProvider};
use support::pty::PtySession;
use support::TestWorkspace;

const STEER: &str = "STEER-FROM-OPERATOR";
const START: Duration = Duration::from_secs(30);

fn open_agents_pane(tui: &mut PtySession) -> bool {
    for _ in 0..80 {
        tui.alt('a').expect("Alt+A");
        if tui
            .wait_for("◆ sub-agents", Duration::from_millis(350))
            .is_some()
        {
            return true;
        }
    }
    false
}

fn worker_request(body: &serde_json::Value) -> bool {
    let tools = body
        .get("tools")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();
    !tools
        .iter()
        .any(|tool| tool.pointer("/function/name") == Some(&serde_json::json!("dispatch")))
}

fn saw_steer(body: &serde_json::Value) -> bool {
    body.to_string().contains(STEER)
}

#[test]
fn live_worker_events_reach_the_monitor_before_exit_and_steering_is_acted_on() {
    let ws = TestWorkspace::new("monitor-live");
    ws.init();
    ws.write_user_team("morpheus", None);

    let provider = FakeProvider::start(|body, _index| {
        if worker_request(body) {
            if saw_steer(body) {
                // The worker's second model call. Reaching it at all proves the
                // steer crossed the mailbox boundary; answering with a marker
                // proves the model actually saw it.
                vec![
                    Chunk::text("STEER-OBSERVED\n"),
                    Chunk::Finish("stop"),
                    Chunk::Done,
                ]
            } else {
                vec![
                    Chunk::Delay(Duration::from_millis(200)),
                    Chunk::text("WORKER-STREAM-ALPHA\n"),
                    Chunk::Delay(Duration::from_millis(250)),
                    Chunk::text("WORKER-STREAM-BETA\n"),
                    Chunk::Delay(Duration::from_millis(150)),
                    Chunk::ToolCall {
                        id: "call_sleep".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({
                            "command": "sleep 3; echo TOOL-DONE"
                        }),
                    },
                    Chunk::Finish("tool_calls"),
                    Chunk::Done,
                ]
            }
        } else {
            let messages = body
                .get("messages")
                .and_then(|value| value.as_array())
                .cloned()
                .unwrap_or_default();
            let dispatched = messages
                .iter()
                .any(|message| message.get("role") == Some(&serde_json::json!("tool")));
            if !dispatched {
                vec![
                    Chunk::ToolCall {
                        id: "call_dispatch".into(),
                        name: "dispatch".into(),
                        arguments: serde_json::json!({
                            "role": "implementer",
                            "task": "stream two lines, then sleep in a tool"
                        }),
                    },
                    Chunk::Finish("tool_calls"),
                    Chunk::Done,
                ]
            } else {
                vec![
                    Chunk::text("ORCHESTRATOR-FINAL"),
                    Chunk::Finish("stop"),
                    Chunk::Done,
                ]
            }
        }
    });

    let mut tui = ws.spawn_pane_with_env(
        &[
            "--role",
            "orchestrator",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
            "--base-url",
            &provider.base_url(),
        ],
        42,
        140,
        &[("OLLAMA_HOST", provider.base_url())],
    );
    tui.wait_for_text("Ctrl+C quit", START);

    tui.write_text("delegate the streaming task").expect("type");
    tui.enter().expect("enter");

    assert!(
        open_agents_pane(&mut tui),
        "the monitor never opened\n{}",
        tui.dump()
    );

    // --- Live events must be visible while the worker is still running -------
    tui.wait_for_text("WORKER-STREAM-ALPHA", START);
    let alpha_at = std::time::Instant::now();
    tui.wait_for_text("WORKER-STREAM-BETA", START);
    assert!(
        !tui.screen_contains("STEER-OBSERVED"),
        "the worker completed before the test could observe its live output\n{}",
        tui.dump()
    );
    assert!(
        !tui.screen_contains("ORCHESTRATOR-FINAL"),
        "the orchestrator finished before the monitor observation\n{}",
        tui.dump()
    );
    // Two model calls so far (one orchestrator, one worker). A third would mean
    // the worker already reached its final answer. Requests with a null body
    // are the client's connection prewarm probes, not model turns.
    let model_calls = provider
        .requests()
        .iter()
        .filter(|request| !request.is_null())
        .count();
    assert!(
        model_calls <= 2,
        "worker already made a second call before steering: {model_calls} requests\n{}",
        tui.dump()
    );
    // The tool event itself is rendered (the worker is inside the 3 s sleep).
    let tool_seen = tui.wait_for("sleep3", Duration::from_secs(5));
    assert!(
        tool_seen.is_some(),
        "the running bash tool never appeared in the monitor\n{}",
        tui.dump()
    );
    assert!(
        alpha_at.elapsed() < Duration::from_secs(10),
        "observation window was implausibly long"
    );

    // --- Steer through the real TUI -----------------------------------------
    tui.write_text("i").expect("open steer editor");
    tui.wait_for_text("steer", Duration::from_secs(5));
    for ch in STEER.chars() {
        tui.write_text(&ch.to_string()).expect("type steer");
    }
    tui.wait_for_text(STEER, Duration::from_secs(5));
    tui.enter().expect("submit steer");
    // The queued steer is visible immediately; it is not claimed applied.
    assert!(
        tui.screen_contains(STEER),
        "the queued steer vanished from the monitor\n{}",
        tui.dump()
    );

    // The worker returns from the tool boundary, receives the steer, and its
    // next model call answers with the marker.
    tui.wait_for_text("STEER-OBSERVED", START);

    // Close the monitor (Esc closes the pane) and read the transcript: the
    // modal covers most of the screen, so a clipped prefix is not evidence.
    tui.escape().expect("esc");
    assert!(
        support::wait_until(Duration::from_secs(5), || {
            (!tui.screen_contains("◆ sub-agents")).then_some(())
        })
        .is_some(),
        "Esc did not close the monitor\n{}",
        tui.dump()
    );
    tui.wait_for_text("ORCHESTRATOR-FINAL", START);

    // --- Independent evidence ------------------------------------------------
    let requests = provider.requests();
    let worker_calls: Vec<&serde_json::Value> = requests
        .iter()
        .filter(|request| !request.is_null() && worker_request(request))
        .collect();
    assert!(
        worker_calls.len() >= 2,
        "expected a second worker model call after the steer, saw {} calls\n{}",
        worker_calls.len(),
        tui.dump()
    );
    assert!(
        worker_calls
            .iter()
            .skip(1)
            .any(|request| saw_steer(request)),
        "the steered instruction never reached the worker's model context"
    );
    assert!(
        worker_calls
            .iter()
            .take_while(|request| !saw_steer(request))
            .count()
            >= 1,
        "the first worker call ran without the steer"
    );

    tui.write_text("/quit").expect("type quit");
    tui.enter().expect("enter");
    let code = tui
        .wait_for_exit(Duration::from_secs(20))
        .unwrap_or_else(|| panic!("TUI did not exit\n{}", tui.dump()));
    assert_eq!(code, 0, "clean exit\n{}", tui.dump());
}
