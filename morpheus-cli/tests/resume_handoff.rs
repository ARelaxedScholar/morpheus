//! Resume/restart handoff acceptance through the real TUI.
//!
//! A short conversation is produced, the harness is closed, and the next
//! prompt is sent after a restart or a `/resume`. The simulated provider sees
//! the exact prompt the receiving agent got, so the assertion is on the wire
//! payload — not on what the screen happened to replay.

mod support;

use std::time::Duration;
use support::provider::{Chunk, FakeProvider};
use support::pty::PtySession;
use support::TestWorkspace;

const START: Duration = Duration::from_secs(30);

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
    tui.wait_for_text("ask anything", START);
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

fn prompt_text(request: &serde_json::Value) -> String {
    let mut out = String::new();
    if let Some(messages) = request
        .get("messages")
        .and_then(serde_json::Value::as_array)
    {
        for message in messages {
            match message.get("content") {
                Some(serde_json::Value::String(text)) => {
                    out.push_str(text);
                    out.push('\n');
                }
                Some(serde_json::Value::Array(parts)) => {
                    for part in parts {
                        if let Some(text) = part.get("text").and_then(serde_json::Value::as_str) {
                            out.push_str(text);
                            out.push('\n');
                        }
                    }
                }
                _ => {}
            }
        }
    }
    out
}

#[test]
fn restart_delivers_the_full_four_message_handoff_on_the_next_prompt() {
    let ws = TestWorkspace::new("resume-restart");
    ws.init();

    const USER_ONE: &str = "USER-ONE remember the cobalt lantern";
    const USER_TWO: &str = "USER-TWO sail at dawn";
    let provider = FakeProvider::start(|body, _index| {
        // Answer by prompt content, not request index: startup discovery or
        // prewarm requests must never shift the turn numbering.
        let body = body.to_string();
        // The follow-up body also contains the handoff's older turns, so test
        // the newest marker first.
        let answer = if body.contains("USER-THREE") {
            "ASSISTANT-THREE-ACK"
        } else if body.contains("USER-TWO") {
            "ASSISTANT-TWO-ACK"
        } else {
            "ASSISTANT-ONE-ACK"
        };
        vec![Chunk::text(answer), Chunk::Finish("stop"), Chunk::Done]
    });

    // --- First run: exactly four transcript rows (user/assistant twice) ----
    let mut first = launch(&ws, &provider);
    first.write_text(USER_ONE).expect("type");
    first.enter().expect("enter");
    first.wait_for_text("ASSISTANT-ONE-ACK", START);
    first.write_text(USER_TWO).expect("type");
    first.enter().expect("enter");
    first.wait_for_text("ASSISTANT-TWO-ACK", START);
    quit(&mut first);
    assert!(
        provider.request_count() >= 2,
        "two completed turns reached the provider"
    );

    // --- Restart: the conversation is replayed and must be carried over ----
    let mut second = launch(&ws, &provider);
    second.wait_for_text(USER_ONE, START);
    second.wait_for_text(USER_TWO, START);
    second.write_text("USER-THREE continue").expect("type");
    second.enter().expect("enter");
    second.wait_for_text("ASSISTANT-THREE-ACK", START);

    let requests = provider.requests();
    let follow_up = requests
        .iter()
        .find(|request| prompt_text(request).contains("USER-THREE continue"))
        .expect("the follow-up request reached the provider");
    let wire = prompt_text(follow_up);
    assert!(
        wire.contains("MORPHEUS HANDOFF"),
        "the first prompt after restart was not a sealed handoff:\n{wire}"
    );
    assert!(
        wire.contains("The last 4 messages are reproduced verbatim"),
        "the handoff did not carry all four prior turns:\n{wire}"
    );
    for expected in [
        USER_ONE,
        "ASSISTANT-ONE-ACK",
        USER_TWO,
        "ASSISTANT-TWO-ACK",
        "USER-THREE continue",
    ] {
        assert!(
            wire.contains(expected),
            "follow-up prompt lost {expected:?}:\n{wire}"
        );
    }

    quit(&mut second);
}

#[test]
fn quitting_mid_turn_checkpoints_the_partial_answer_exactly_once() {
    let ws = TestWorkspace::new("resume-midquit");
    ws.init();
    let provider = FakeProvider::start(|_body, _index| {
        vec![
            Chunk::text("PARTIAL-ANSWER"),
            // Keep the turn visibly in flight while the user quits.
            Chunk::Delay(Duration::from_secs(5)),
            Chunk::Finish("stop"),
            Chunk::Done,
        ]
    });

    let mut tui = launch(&ws, &provider);
    tui.write_text("USER-PARTIAL please answer").expect("type");
    tui.enter().expect("enter");
    tui.wait_for_text("PARTIAL-ANSWER", START);
    // Both the `/quit` handler and the shutdown path used to checkpoint the
    // same in-flight turn, appending two identical `interrupted` rows.
    quit(&mut tui);

    let transcripts = ws
        .home
        .join(".local/share/morpheus/profiles/default/transcripts");
    let path = std::fs::read_dir(&transcripts)
        .expect("transcripts")
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .expect("transcript file");
    let rows = std::fs::read_to_string(&path).expect("read transcript");
    let interrupted = rows
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|row| row["role"] == "assistant" && row["text"] == "PARTIAL-ANSWER")
        .filter(|row| {
            row["footer"]
                .as_str()
                .is_some_and(|footer| footer.starts_with("interrupted"))
        })
        .count();
    assert_eq!(
        interrupted, 1,
        "quitting mid-turn must checkpoint exactly one interrupted row:\n{rows}"
    );
}

#[test]
fn resume_of_a_morpheus_tab_delivers_all_four_turns_from_its_transcript() {
    let ws = TestWorkspace::new("resume-morpheus");
    ws.init();
    let provider = FakeProvider::start(|_body, _index| {
        vec![
            Chunk::text("MORPHEUS-RESUME-ACK"),
            Chunk::Finish("stop"),
            Chunk::Done,
        ]
    });

    const TAB_USER_ONE: &str = "TAB-USER-ONE open the harbour ledger";
    const TAB_ASSISTANT_ONE: &str = "TAB-ASSISTANT-ONE the manifest is ready";
    const TAB_USER_TWO: &str = "TAB-USER-TWO confirm the cobalt lantern";
    const TAB_ASSISTANT_TWO: &str = "TAB-ASSISTANT-TWO he said \"ship it\"";

    let state = ws.home.join(".local/share/morpheus/profiles/default");
    let transcript = state.join("transcripts/testhost-harbour.jsonl");
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let rows = [
        serde_json::json!({"role": "user", "text": TAB_USER_ONE}),
        serde_json::json!({"role": "assistant", "text": TAB_ASSISTANT_ONE}),
        serde_json::json!({"role": "user", "text": TAB_USER_TWO}),
        serde_json::json!({"role": "assistant", "text": TAB_ASSISTANT_TWO}),
    ];
    let text = rows
        .iter()
        .map(|row| serde_json::to_string(row).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&transcript, text).expect("morpheus transcript");

    let mut tui = launch(&ws, &provider);
    tui.write_text("/resume").expect("type /resume");
    tui.enter().expect("enter");
    tui.wait_for_text("◆ resume", Duration::from_secs(20));
    tui.wait_for_text("morpheus/harbour", START);
    tui.enter().expect("resume morpheus tab");
    tui.wait_for_text(TAB_ASSISTANT_TWO, START);
    tui.write_text("TAB-FOLLOW-UP continue").expect("type");
    tui.enter().expect("enter");
    tui.wait_for_text("MORPHEUS-RESUME-ACK", START);

    let requests = provider.requests();
    let wire = prompt_text(requests.last().expect("follow-up request"));
    assert!(
        wire.contains("MORPHEUS HANDOFF") && wire.contains("harbour -> morpheus"),
        "morpheus tab resume did not seal a handoff:\n{wire}"
    );
    for expected in [
        TAB_USER_ONE,
        TAB_ASSISTANT_ONE,
        TAB_USER_TWO,
        TAB_ASSISTANT_TWO,
        "TAB-FOLLOW-UP continue",
    ] {
        assert!(
            wire.contains(expected),
            "morpheus tab handoff lost {expected:?}:\n{wire}"
        );
    }

    quit(&mut tui);
}

#[test]
fn resume_of_a_foreign_session_delivers_all_four_turns_across_harnesses() {
    let ws = TestWorkspace::new("resume-foreign");
    ws.init();
    let provider = FakeProvider::start(|_body, _index| {
        vec![
            Chunk::text("FOREIGN-FOLLOWUP-ACK"),
            Chunk::Finish("stop"),
            Chunk::Done,
        ]
    });

    const FOREIGN_USER_ONE: &str = "FOREIGN-USER-ONE open the harbour ledger";
    const FOREIGN_ASSISTANT_ONE: &str = "FOREIGN-ASSISTANT-ONE the manifest is ready";
    const FOREIGN_USER_TWO: &str = "FOREIGN-USER-TWO confirm the cobalt lantern";
    const FOREIGN_ASSISTANT_TWO: &str = "FOREIGN-ASSISTANT-TWO he said \"ship it\"";

    let claude = ws.home.join(".claude/projects/project/claude-abc.jsonl");
    std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
    let rows = [
        serde_json::json!({
            "type": "user",
            "message": {"role": "user", "content": FOREIGN_USER_ONE}
        }),
        serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [
                {"type": "text", "text": FOREIGN_ASSISTANT_ONE}
            ]}
        }),
        serde_json::json!({
            "type": "user",
            "message": {"role": "user", "content": FOREIGN_USER_TWO}
        }),
        serde_json::json!({
            "type": "assistant",
            "message": {"role": "assistant", "content": [
                {"type": "text", "text": FOREIGN_ASSISTANT_TWO}
            ]}
        }),
    ];
    let text = rows
        .iter()
        .map(|row| serde_json::to_string(row).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&claude, text).expect("claude fixture");

    let mut tui = launch(&ws, &provider);
    tui.write_text("/resume").expect("type /resume");
    tui.enter().expect("enter");
    tui.wait_for_text("◆ resume", Duration::from_secs(20));
    tui.wait_for_text("FOREIGN-USER-ONE", START);

    // Select the foreign conversation and let the full transcript replay.
    tui.enter().expect("resume foreign session");
    tui.wait_for_text(FOREIGN_ASSISTANT_TWO, START);
    tui.write_text("FOREIGN-FOLLOW-UP continue").expect("type");
    tui.enter().expect("enter");
    tui.wait_for_text("FOREIGN-FOLLOWUP-ACK", START);

    let requests = provider.requests();
    let wire = prompt_text(requests.last().expect("follow-up request"));
    assert!(
        wire.contains("MORPHEUS HANDOFF") && wire.contains("claude-abc -> morpheus"),
        "cross-harness resume did not seal a claude handoff:\n{wire}"
    );
    for expected in [
        FOREIGN_USER_ONE,
        FOREIGN_ASSISTANT_ONE,
        FOREIGN_USER_TWO,
        FOREIGN_ASSISTANT_TWO,
        "FOREIGN-FOLLOW-UP continue",
    ] {
        assert!(
            wire.contains(expected),
            "cross-harness handoff lost {expected:?}:\n{wire}"
        );
    }

    quit(&mut tui);
}
