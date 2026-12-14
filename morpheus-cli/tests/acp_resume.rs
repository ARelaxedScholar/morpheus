//! Exercise the real picker, transcript store and ACP transport. Check both
//! the operator-visible result and the requests actually received by the peer.
mod support;

use serde_json::{json, Value};
use std::time::Duration;
use support::{pty::PtySession, TestWorkspace};

const WAIT: Duration = Duration::from_secs(10);
const NATIVE: &str = "native ACP reload succeeded";

fn launch(ws: &TestWorkspace, harness: &str, mode: &str) -> PtySession {
    ws.install_binary(harness, include_str!("fixtures/acp/resume.py"));
    let tui = ws.spawn_pane_with_env(
        &["--role", "free", "--harness", harness, "--tab", "fixture"],
        46,
        160,
        &[("PATH", ws.path_env()), ("ACP_FIXTURE_MODE", mode.into())],
    );
    tui.wait_for_text("ask anything", WAIT);
    tui
}

fn submit(tui: &mut PtySession, prompt: &str) {
    tui.write_text(prompt).unwrap();
    tui.enter().unwrap();
}

fn quit(tui: &mut PtySession) {
    submit(tui, "/quit");
    assert_eq!(tui.wait_for_exit(WAIT), Some(0), "{}", tui.dump());
}

fn calls(ws: &TestWorkspace, method: &str) -> Vec<Value> {
    std::fs::read_to_string(ws.home.join("acp.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|request| request["method"] == method)
        .map(|request| request["params"].clone())
        .collect()
}

fn select_foreign(ws: &TestWorkspace, tui: &mut PtySession, harness: &str) {
    let (file, rows) = match harness {
        "agy" => (
            ".gemini/antigravity-cli/brain/historic-42/.system_generated/logs/transcript.jsonl",
            [
                json!({"type":"USER_INPUT","content":"<USER_REQUEST>OLD-QUESTION</USER_REQUEST>"}),
                json!({"type":"PLANNER_RESPONSE","content":"OLD-ANSWER"}),
            ],
        ),
        "reasonix" => (
            ".reasonix/sessions/historic-42.events.jsonl",
            [
                json!({"role":"user","content":"OLD-QUESTION"}),
                json!({"role":"assistant","content":"OLD-ANSWER"}),
            ],
        ),
        _ => unreachable!(),
    };
    let path = ws.home.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, format!("{}\n{}\n", rows[0], rows[1])).unwrap();
    submit(tui, &format!("/resume harness:{harness}"));
    tui.wait_for_text("◆ resume", WAIT);
    tui.wait_for_text("OLD-QUESTION", WAIT);
    tui.enter().unwrap();
    tui.wait_for_text("OLD-ANSWER", WAIT);
}

fn follow_up(tui: &mut PtySession) {
    submit(tui, "continue ONE");
    tui.wait_for_text("FIXTURE-ACK-ONE", WAIT);
    submit(tui, "continue TWO");
    tui.wait_for_text("FIXTURE-ACK-TWO", WAIT);
    quit(tui);
}

fn check_load(ws: &TestWorkspace, id: &str) {
    assert_eq!(
        calls(ws, "session/load"),
        [json!({
            "sessionId": id, "cwd": ws.dir, "mcpServers": []
        })]
    );
}

fn check_native_prompts_with_handoff(prompts: &[Value], id: &str, expected_history: &[&str]) {
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[0]["sessionId"], id);
    let wire = prompts[0]["prompt"][0]["text"].as_str().unwrap();
    assert_eq!(wire.matches("[MORPHEUS HANDOFF ·").count(), 1, "{wire}");
    for text in expected_history {
        assert!(wire.contains(text), "missing {text:?} in {wire}");
    }
    assert!(wire.contains("continue ONE"), "{wire}");
    assert_eq!(prompts[1]["sessionId"], id);
    assert_eq!(prompts[1]["prompt"][0]["text"], "continue TWO");
}

#[test]
fn picker_loads_the_native_id_and_sends_only_new_prompts() {
    for harness in ["agy", "reasonix"] {
        let ws = TestWorkspace::new(harness);
        ws.init();
        let mut tui = launch(&ws, harness, "success");
        select_foreign(&ws, &mut tui, harness);
        tui.wait_for_text(NATIVE, WAIT);
        assert!(
            !tui.screen_contains("SERVER-HISTORY-ONLY"),
            "{}",
            tui.dump()
        );
        check_load(&ws, "historic-42");
        if harness == "agy" {
            assert!(calls(&ws, "session/new").is_empty());
        }
        follow_up(&mut tui);
        check_native_prompts_with_handoff(
            &calls(&ws, "session/prompt"),
            "historic-42",
            &["OLD-QUESTION", "OLD-ANSWER"],
        );
    }
}

#[test]
fn tab_picker_holds_an_early_prompt_until_load_is_confirmed() {
    let ws = TestWorkspace::new("acp-queue");
    ws.init();
    let path = ws
        .home
        .join(".local/share/morpheus/profiles/default/transcripts/testhost-saved.jsonl");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        r#"{"role":"user","text":"OLD-QUESTION"}
{"role":"assistant","label":"agy","acp_session_id":"opaque-7","text":"OLD-ANSWER"}
"#,
    )
    .unwrap();
    let mut tui = launch(&ws, "agy", "paused");
    submit(&mut tui, "/resume morpheus/saved");
    tui.wait_for_text("morpheus/saved", WAIT);
    tui.wait_for_text("OLD-QUESTION", WAIT);
    tui.enter().unwrap();
    tui.wait_for_text("OLD-ANSWER", WAIT);
    submit(&mut tui, "continue ONE");
    tui.wait_for_text("queued (1)", WAIT);
    support::wait_until(WAIT, || {
        std::fs::read_to_string(ws.home.join("acp.jsonl"))
            .ok()?
            .contains("session/load")
            .then_some(())
    })
    .expect("the server received session/load");
    assert!(calls(&ws, "session/prompt").is_empty());
    ws.write("release-load", "");
    tui.wait_for_text(NATIVE, WAIT);
    tui.wait_for_text("FIXTURE-ACK-ONE", WAIT);
    quit(&mut tui);
    check_load(&ws, "opaque-7");
    let prompts = calls(&ws, "session/prompt");
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0]["sessionId"], "opaque-7");
    let wire = prompts[0]["prompt"][0]["text"].as_str().unwrap();
    assert_eq!(wire.matches("[MORPHEUS HANDOFF ·").count(), 1, "{wire}");
    for text in ["OLD-QUESTION", "OLD-ANSWER", "continue ONE"] {
        assert!(wire.contains(text), "missing {text:?} in {wire}");
    }
}

#[test]
fn restart_loads_the_id_saved_by_a_completed_acp_turn() {
    let ws = TestWorkspace::new("acp-restart");
    ws.init();
    let mut first = launch(&ws, "agy", "success");
    submit(&mut first, "remember INITIAL");
    first.wait_for_text("FIXTURE-ACK-INITIAL", WAIT);
    first.wait_for_text("cold->warm", WAIT);
    quit(&mut first);

    let mut tui = launch(&ws, "agy", "success");
    tui.wait_for_text("FIXTURE-ACK-INITIAL", WAIT);
    tui.wait_for_text(NATIVE, WAIT);
    check_load(&ws, "fresh-1");
    follow_up(&mut tui);
    assert_eq!(calls(&ws, "session/new").len(), 1);
    check_native_prompts_with_handoff(
        &calls(&ws, "session/prompt")[1..],
        "fresh-1",
        &["remember INITIAL", "FIXTURE-ACK-INITIAL"],
    );
}

fn check_handoff(prompts: &[Value], id: &str) {
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[0]["sessionId"], id);
    let wire = prompts[0]["prompt"][0]["text"].as_str().unwrap();
    assert_eq!(wire.matches("[MORPHEUS HANDOFF ·").count(), 1, "{wire}");
    for text in ["OLD-QUESTION", "OLD-ANSWER", "continue ONE"] {
        assert!(wire.contains(text), "{wire}");
    }
    assert!(!wire.contains("UNRELATED"));
    assert_eq!(prompts[1]["sessionId"], id);
    assert_eq!(prompts[1]["prompt"][0]["text"], "continue TWO");
}

#[test]
fn unsupported_or_failed_load_hands_off_once_into_a_fresh_session() {
    for (mode, reason) in [
        ("unsupported", "does not advertise loadSession"),
        ("failure", "expired conversation"),
        ("disconnect", "session/load failed"),
    ] {
        let ws = TestWorkspace::new(mode);
        ws.init();
        let mut tui = launch(&ws, "agy", mode);
        submit(&mut tui, "unrelated UNRELATED");
        tui.wait_for_text("FIXTURE-ACK-UNRELATED", WAIT);
        tui.wait_for_text("cold->warm", WAIT);
        select_foreign(&ws, &mut tui, "agy");
        tui.wait_for_text("handoff fallback", WAIT);
        tui.wait_for_text(reason, WAIT);
        assert!(!tui.screen_contains(NATIVE));
        if mode == "unsupported" {
            assert!(calls(&ws, "session/load").is_empty());
        } else {
            check_load(&ws, "historic-42");
        }
        follow_up(&mut tui);
        let fresh = if mode == "disconnect" {
            "fresh-1"
        } else {
            "fresh-2"
        };
        check_handoff(&calls(&ws, "session/prompt")[1..], fresh);
    }
}

#[test]
fn a_legacy_tab_without_an_id_uses_handoff_without_trying_its_tab_name() {
    let ws = TestWorkspace::new("acp-legacy");
    ws.init();
    let path = ws
        .home
        .join(".local/share/morpheus/profiles/default/transcripts/testhost-fixture.jsonl");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        concat!(
            "{\"role\":\"user\",\"text\":\"OLD-QUESTION\"}\n",
            "{\"role\":\"assistant\",\"label\":\"agy\",\"text\":\"OLD-ANSWER\"}\n",
        ),
    )
    .unwrap();
    let mut tui = launch(&ws, "agy", "success");
    tui.wait_for_text("handoff fallback", WAIT);
    tui.wait_for_text("no native session id", WAIT);
    follow_up(&mut tui);
    assert!(calls(&ws, "session/load").is_empty());
    check_handoff(&calls(&ws, "session/prompt"), "fresh-1");
}
