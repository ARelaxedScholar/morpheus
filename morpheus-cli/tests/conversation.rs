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
    let found = second.wait_for(ANSWER, Duration::from_secs(10));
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
