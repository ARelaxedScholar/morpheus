#![cfg(target_os = "linux")]

//! Cancellation acceptance: a running tool is stopped, its child process is
//! reaped, the turn reports cancellation, and Morpheus itself stays alive.

mod support;

use std::time::Duration;
use support::provider::{Chunk, FakeProvider};
use support::TestWorkspace;

const MARKER: &str = "MORPHEUS-CANCEL-MARKER-7731";
const START: Duration = Duration::from_secs(40);

fn descendant_details(root: u32) -> Vec<String> {
    let mut children: std::collections::HashMap<u32, Vec<u32>> = Default::default();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Ok(pid) = name.parse::<u32>() else {
                continue;
            };
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            if let Some((_, rest)) = stat.rsplit_once(')') {
                let mut fields = rest.split_whitespace();
                let state = fields.next().unwrap_or("?");
                if let Some(parent) = fields.next().and_then(|p| p.parse::<u32>().ok()) {
                    children.entry(parent).or_default().push(pid);
                    let _ = state;
                }
            }
        }
    }
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(current) = stack.pop() {
        if let Some(kids) = children.get(&current) {
            for kid in kids {
                let cmdline = std::fs::read(format!("/proc/{kid}/cmdline"))
                    .map(|bytes| String::from_utf8_lossy(&bytes).replace('\0', " "))
                    .unwrap_or_default();
                let stat = std::fs::read_to_string(format!("/proc/{kid}/stat")).unwrap_or_default();
                out.push(format!("{kid} {cmdline} [{stat}]"));
                stack.push(*kid);
            }
        }
    }
    out
}

fn marker_processes() -> Vec<u32> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let text = String::from_utf8_lossy(&cmdline);
        if text.contains(MARKER) {
            found.push(pid);
        }
    }
    found
}

#[test]
fn ctrl_c_stops_the_running_tool_and_leaves_no_orphans() {
    let ws = TestWorkspace::new("cancel-cleanup");
    ws.init();
    ws.write_user_team("morpheus", None);

    let provider = FakeProvider::start(|body, _index| {
        let tools = body
            .get("tools")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        let has_dispatch = tools
            .iter()
            .any(|tool| tool.pointer("/function/name") == Some(&serde_json::json!("dispatch")));
        let messages = body
            .get("messages")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        let dispatched = messages
            .iter()
            .any(|message| message.get("role") == Some(&serde_json::json!("tool")));
        if has_dispatch && !dispatched {
            vec![
                Chunk::ToolCall {
                    id: "call_dispatch".into(),
                    name: "dispatch".into(),
                    arguments: serde_json::json!({
                        "role": "implementer",
                        "task": "run the long tool"
                    }),
                },
                Chunk::Finish("tool_calls"),
                Chunk::Done,
            ]
        } else if has_dispatch {
            vec![Chunk::text("done"), Chunk::Finish("stop"), Chunk::Done]
        } else {
            vec![
                Chunk::text("WORKER-CANCEL-READY\n"),
                Chunk::Delay(Duration::from_millis(200)),
                Chunk::ToolCall {
                    id: "call_long".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({
                        // One resident process whose argv carries the marker,
                        // so the test can prove it is gone after cancellation.
                        "command": format!(
                            "python3 -c 'import time; time.sleep(30)' {MARKER}"
                        )
                    }),
                },
                Chunk::Finish("tool_calls"),
                Chunk::Done,
            ]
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

    tui.write_text("delegate a long tool").expect("type");
    tui.enter().expect("enter");

    // Open the monitor and wait for the tool to be visibly running.
    let mut opened = false;
    for _ in 0..80 {
        tui.alt('a').expect("Alt+A");
        if tui
            .wait_for("◆ sub-agents", Duration::from_millis(350))
            .is_some()
        {
            opened = true;
            break;
        }
    }
    assert!(opened, "monitor never opened\n{}", tui.dump());
    tui.wait_for_text("WORKER-CANCEL-READY", START);
    tui.wait_for_text(MARKER, Duration::from_secs(10));
    let spawned_at = std::time::Instant::now();
    while marker_processes().is_empty() && spawned_at.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !marker_processes().is_empty(),
        "the long-running tool never started\n{}",
        tui.dump()
    );

    // Ctrl+C while the monitor is open cancels the active turn.
    tui.ctrl('c').expect("ctrl+c");

    // The child is reaped promptly and the TUI survives.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !marker_processes().is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        marker_processes().is_empty(),
        "cancelled tool left orphans: {:?}\n{}",
        marker_processes(),
        tui.dump()
    );
    assert!(tui.is_alive(), "the TUI died on cancel\n{}", tui.dump());
    // Unrelated model/auth discovery may own background probes of its own;
    // what must be gone is the cancelled turn's work.
    let leftovers: Vec<String> = descendant_details(tui.pid())
        .into_iter()
        .filter(|line| line.contains(MARKER) || line.contains("time.sleep(30)"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "cancelled turn left descendants: {leftovers:?}\n{}",
        tui.dump()
    );
    // The monitor must resolve the tab instead of spinning forever.
    assert!(
        tui.screen_contains("0 running"),
        "the monitor still reports a running worker\n{}",
        tui.dump()
    );
    assert!(
        tui.screen_contains("cancelled"),
        "the agent tab never showed the cancellation\n{}",
        tui.dump()
    );

    // Close the monitor and read the transcript: a cancellation is reported,
    // not silently swallowed.
    tui.escape().expect("close monitor");
    assert!(
        support::wait_until(Duration::from_secs(5), || {
            (!tui.screen_contains("◆ sub-agents")).then_some(())
        })
        .is_some(),
        "the monitor did not close\n{}",
        tui.dump()
    );
    let cancelled = tui.wait_for("cancelled", Duration::from_secs(10));
    assert!(
        cancelled.is_some(),
        "the terminal never reported the cancellation\n{}",
        tui.dump()
    );

    tui.write_text("/quit").expect("type quit");
    tui.enter().expect("enter");
    let code = tui
        .wait_for_exit(Duration::from_secs(15))
        .unwrap_or_else(|| panic!("TUI did not exit\n{}", tui.dump()));
    assert_eq!(code, 0, "clean exit\n{}", tui.dump());
}
