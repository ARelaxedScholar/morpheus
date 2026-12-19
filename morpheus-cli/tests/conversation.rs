//! Conversation persistence and content search through the real terminal:
//! a turn survives process exit, is discoverable by its user text, remains
//! findable by text that only exists in the assistant answer, and resumes into
//! the same conversation.

mod support;

use std::time::Duration;
use support::provider::{Chunk, FakeProvider};
use support::pty::PtySession;
use support::TestWorkspace;

const USER_TEXT: &str = "remember the albatross protocol";
const ANSWER: &str = "PERSISTED-ANSWER-ALPHA-4412";
const START: Duration = Duration::from_secs(30);

fn provider() -> FakeProvider {
    FakeProvider::start(|_body, _index| {
        vec![Chunk::text(ANSWER), Chunk::Finish("stop"), Chunk::Done]
    })
}

fn launch(ws: &TestWorkspace, provider: &FakeProvider) -> PtySession {
    let tui = ws.spawn_pane_with_env(
        &[
            "--role",
            "free",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
            "--base-url",
            &provider.base_url(),
        ],
        42,
        140,
        &[
            ("OLLAMA_HOST", provider.base_url()),
            ("HOSTNAME", "testhost".into()),
        ],
    );
    tui.wait_for_text("Ctrl+C quit", START);
    tui
}

fn quit(tui: &mut PtySession) {
    tui.write_text("/quit").expect("type quit");
    tui.enter().expect("enter");
    let code = tui
        .wait_for_exit(Duration::from_secs(20))
        .unwrap_or_else(|| panic!("TUI did not exit\n{}", tui.dump()));
    assert_eq!(code, 0, "clean exit\n{}", tui.dump());
}

#[test]
fn a_conversation_survives_exit_and_is_found_by_its_content() {
    let ws = TestWorkspace::new("conversation");
    ws.init();
    let provider = provider();

    // --- First run: produce a conversation ----------------------------------
    let mut first = launch(&ws, &provider);
    first.write_text(USER_TEXT).expect("type");
    first.enter().expect("enter");
    first.wait_for_text(ANSWER, START);
    quit(&mut first);

    // --- Second run: discover it by user text ------------------------------
    let mut second = launch(&ws, &provider);
    second.write_text("/resume").expect("type /resume");
    second.enter().expect("enter");
    second.wait_for_text("◆ resume", Duration::from_secs(20));
    second.wait_for_text("albatross", Duration::from_secs(20));

    // --- Content search reaches text that is not in the title --------------
    for ch in "persisted-answer".chars() {
        second.write_text(&ch.to_string()).expect("type query");
    }
    let found = second.wait_for(ANSWER, START);
    assert!(
        found.is_some(),
        "content search did not find a conversation by its assistant text\n{}",
        second.dump()
    );
    // The row's title is still the user text: the match came from content.
    assert!(second.screen_contains("albatross"), "{}", second.dump());

    // --- Resume the conversation -------------------------------------------
    second.enter().expect("resume");
    second.wait_for_text(USER_TEXT, START);
    // The prior assistant answer is replayed too, not just the user prompt.
    second.wait_for_text(ANSWER, START);

    quit(&mut second);

    // The conversation is durable on disk, not just in the live TUI.
    let state = ws.home.join(".local/share/morpheus/profiles/default");
    let transcripts = state.join("transcripts");
    let mut found_user = false;
    let mut found_answer = false;
    if let Ok(entries) = std::fs::read_dir(&transcripts) {
        for entry in entries.flatten() {
            let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
            found_user |= text.contains(USER_TEXT);
            found_answer |= text.contains(ANSWER);
        }
    }
    assert!(found_user, "user text was not persisted");
    assert!(found_answer, "assistant text was not persisted");
}

#[test]
fn terminal_drag_copies_logical_code_lines_through_clipboard_helper() {
    let ws = TestWorkspace::new("select");
    ws.init();
    let clip = ws.bin.join("clip");
    for name in ["xclip", "wl-copy", "pbcopy", "xsel"] {
        ws.install_binary(name, &format!("#!/bin/sh\ncat > '{}'\n", clip.display()));
    }
    const CODE: &str = "START_COPY\n    let result = very_long_function_name_with_arguments(42, 123, 456, 789);\n\nEND_COPY";
    let provider = FakeProvider::start(|_, _| {
        vec![
            Chunk::text(format!("```rust\n{CODE}\n```")),
            Chunk::Finish("stop"),
            Chunk::Done,
        ]
    });
    let mut tui = ws.spawn_pane_with_env(
        &[
            "--role",
            "free",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
            "--base-url",
            &provider.base_url(),
        ],
        36,
        68,
        &[
            ("OLLAMA_HOST", provider.base_url()),
            ("PATH", ws.path_env()),
            ("DISPLAY", ":test".into()),
        ],
    );
    tui.wait_for_text("MORPHEUS", Duration::from_secs(5));
    tui.write_text("show code").unwrap();
    tui.enter().unwrap();
    tui.wait_for_text("END_COPY", START);
    tui.wait_for_text("seq", Duration::from_secs(5));
    let screen = tui.screen_text();
    let row = |s: &str| screen.lines().position(|line| line.contains(s)).unwrap() + 1;
    let a = row("START_COPY");
    let b = row("END_COPY");
    tui.write_bytes(format!("\x1b[<0;3;{a}M\x1b[<32;64;{b}M\x1b[<0;64;{b}m").as_bytes())
        .unwrap();
    tui.wait_for_text("copied", Duration::from_secs(5));
    let copied = std::fs::read_to_string(clip).unwrap();
    let prior = provider.request_count();
    assert_eq!(copied, CODE);
    // Feed the captured bytes back through bracketed paste, then check the
    // actual provider payload. Embedded newlines must not submit early.
    tui.write_bytes(format!("\x1b[200~{copied}\x1b[201~").as_bytes())
        .unwrap();
    tui.enter().unwrap();
    assert!(provider.wait_for_requests(prior + 1, Duration::from_secs(5)));
    let requests = provider.requests();
    assert!(
        requests[prior]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|msg| msg["role"] == "user"
                && msg["content"].as_str().is_some_and(|s| s.contains(CODE))),
        "{:?}",
        requests[prior]["messages"]
    );
    quit(&mut tui);
}

#[test]
fn wheel_during_reverse_drag_copies_rows_that_left_the_screen() {
    let ws = TestWorkspace::new("select-scroll");
    ws.init();
    let clip = ws.bin.join("clip");
    for name in ["xclip", "wl-copy", "pbcopy", "xsel"] {
        ws.install_binary(name, &format!("#!/bin/sh\ncat > '{}'\n", clip.display()));
    }
    let provider = FakeProvider::start(|_, _| {
        vec![
            Chunk::text(
                (0..90)
                    .map(|i| format!("ROW-{i:02}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            Chunk::Finish("stop"),
            Chunk::Done,
        ]
    });
    let mut tui = ws.spawn_pane_with_env(
        &[
            "--role",
            "free",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
            "--base-url",
            &provider.base_url(),
        ],
        26,
        100,
        &[
            ("OLLAMA_HOST", provider.base_url()),
            ("PATH", ws.path_env()),
            ("DISPLAY", ":test".into()),
        ],
    );
    let wait = Duration::from_secs(5);
    tui.wait_for_text("MORPHEUS", wait);
    tui.write_text("many rows").unwrap();
    tui.enter().unwrap();
    tui.wait_for_text("ROW-89", wait);
    tui.wait_for_text("seq", wait);
    let row = |screen: &str, s: &str| screen.lines().position(|line| line.contains(s)).unwrap() + 1;
    let b = row(&tui.screen_text(), "ROW-89");
    tui.write_bytes(format!("\x1b[<0;16;{b}M").as_bytes())
        .unwrap();
    tui.write_bytes("\x1b[<64;16;10M".repeat(9).as_bytes())
        .unwrap();
    // Nine wheel events shift the viewport by 27 rows.
    let a = b - 5;
    tui.write_bytes(format!("\x1b[<32;3;{a}M\x1b[<0;3;{a}m").as_bytes())
        .unwrap();
    tui.wait_for_text("copied", wait);
    assert_eq!(
        std::fs::read_to_string(clip).unwrap(),
        (57..90)
            .map(|i| format!("ROW-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    quit(&mut tui);
}

#[test]
fn live_builtin_session_carries_turn_one_into_turn_two_without_restart() {
    let ws = TestWorkspace::new("live-multiturn-builtin");
    ws.init();

    const TURN_ONE_USER: &str = "remember the obsidian compass code 7741";
    const TURN_ONE_ASSISTANT: &str = "OBSIDIAN-ACK-7741";
    const TURN_TWO_USER: &str = "what was the obsidian compass code?";
    const TURN_TWO_ASSISTANT: &str = "COMPASS-CONFIRMED-7741";

    let provider = FakeProvider::start(|body, _index| {
        let messages = body
            .get("messages")
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default();
        let last_user_text = messages
            .iter()
            .rev()
            .find(|m| m.get("role").and_then(serde_json::Value::as_str) == Some("user"))
            .and_then(|m| m.get("content"))
            .map(|c| c.to_string())
            .unwrap_or_default();
        let answer = if last_user_text.contains(TURN_TWO_USER) {
            TURN_TWO_ASSISTANT
        } else {
            TURN_ONE_ASSISTANT
        };
        vec![Chunk::text(answer), Chunk::Finish("stop"), Chunk::Done]
    });

    let mut tui = launch(&ws, &provider);

    // Turn 1
    tui.write_text(TURN_ONE_USER).expect("type turn 1");
    tui.enter().expect("submit turn 1");
    tui.wait_for_text(TURN_ONE_ASSISTANT, START);

    // Turn 2 in the SAME live session (no quit, no /resume)
    tui.write_text(TURN_TWO_USER).expect("type turn 2");
    tui.enter().expect("submit turn 2");
    tui.wait_for_text(TURN_TWO_ASSISTANT, START);

    quit(&mut tui);

    let requests = provider.requests();
    assert!(
        requests.len() >= 2,
        "expected at least 2 provider requests, got {}",
        requests.len()
    );
    let turn_two_req = requests
        .iter()
        .find(|req| {
            req.get("messages")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|msgs| {
                    msgs.iter().any(|m| {
                        m.get("role").and_then(serde_json::Value::as_str) == Some("user")
                            && m.get("content")
                                .map(|c| c.to_string())
                                .is_some_and(|s| s.contains(TURN_TWO_USER))
                    })
                })
        })
        .expect("Turn 2 request must reach provider");

    let messages = turn_two_req["messages"]
        .as_array()
        .expect("Turn 2 messages array");
    let turn1_user_idx = messages
        .iter()
        .position(|m| {
            m.get("role").and_then(serde_json::Value::as_str) == Some("user")
                && m.get("content")
                    .map(|c| c.to_string())
                    .is_some_and(|s| s.contains(TURN_ONE_USER))
        })
        .unwrap_or_else(|| {
            panic!("Turn 2 request missing Turn 1 user message: {turn_two_req:#}")
        });
    let turn1_assistant_idx = messages
        .iter()
        .position(|m| {
            m.get("role").and_then(serde_json::Value::as_str) == Some("assistant")
                && m.get("content")
                    .map(|c| c.to_string())
                    .is_some_and(|s| s.contains(TURN_ONE_ASSISTANT))
        })
        .unwrap_or_else(|| {
            panic!("Turn 2 request missing Turn 1 assistant reply: {turn_two_req:#}")
        });
    let turn2_user_idx = messages
        .iter()
        .position(|m| {
            m.get("role").and_then(serde_json::Value::as_str) == Some("user")
                && m.get("content")
                    .map(|c| c.to_string())
                    .is_some_and(|s| s.contains(TURN_TWO_USER))
        })
        .unwrap_or_else(|| {
            panic!("Turn 2 request missing Turn 2 user message: {turn_two_req:#}")
        });

    assert!(
        turn1_user_idx < turn1_assistant_idx && turn1_assistant_idx < turn2_user_idx,
        "Turn 1 (user -> assistant) must precede Turn 2 user message in live built-in history: {turn_two_req:#}"
    );
}
