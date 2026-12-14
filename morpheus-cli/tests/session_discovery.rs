//! Session-discovery scale acceptance, driven through the real TUI `/resume`
//! picker.
//!
//! The fixture writes thousands of primary conversations and hundreds of child
//! (delegated) sessions into an isolated profile store, then launches the
//! compiled pane. The default listing must stay a list of user conversations:
//! newest-first primaries only. An explicit query must reach a child, and
//! typing must remain responsive while the index exists.

mod support;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use support::pty::PtySession;
use support::TestWorkspace;

const START: Duration = Duration::from_secs(40);
const PRIMARIES: usize = 2_000;
const CHILDREN: usize = 300;

fn state_dir(ws: &TestWorkspace) -> PathBuf {
    ws.home.join(".local/share/morpheus/profiles/default")
}

fn write_session(state_dir: &Path, host: &str, tab: &str, title: &str, order: u64) {
    let logs = state_dir.join("logs");
    let transcripts = state_dir.join("transcripts");
    std::fs::create_dir_all(&logs).expect("logs");
    std::fs::create_dir_all(&transcripts).expect("transcripts");
    let log = logs.join(format!("{host}-{tab}.jsonl"));
    std::fs::write(
        &log,
        "{\"seq\":1,\"kind\":\"RequestShaped\",\"request_id\":\"req_fixture\",\"harness\":\"morpheus\"}\n",
    )
    .expect("ledger fixture");
    let row = serde_json::json!({"role": "user", "text": title});
    let transcript = transcripts.join(format!("{host}-{tab}.jsonl"));
    std::fs::write(
        &transcript,
        format!("{}\n", serde_json::to_string(&row).expect("row")),
    )
    .expect("transcript fixture");
    // Deterministic recency: the test controls exactly which session is newest
    // instead of depending on filesystem timestamp resolution.
    let mtime = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + order);
    for path in [&log, &transcript] {
        let file = std::fs::File::options()
            .write(true)
            .open(path)
            .expect("reopen fixture");
        file.set_modified(mtime).expect("set fixture mtime");
    }
}

fn open_resume(tui: &mut PtySession) {
    tui.write_text("/resume").expect("type /resume");
    tui.enter().expect("enter");
}

#[test]
fn resume_finds_mid_conversation_terms_and_badges_sub_sessions_when_revealed() {
    let ws = TestWorkspace::new("sessions-search");
    ws.init();
    let state = state_dir(&ws);
    let host = "testhost";

    // The target conversation is old, so it is off the first page by default
    // and can only appear because content search found a mid-conversation term.
    write_session(&state, host, "harbour-log", "opening the harbour ledger", 1);
    let target = state
        .join("transcripts")
        .join(format!("{host}-harbour-log.jsonl"));
    let rows = [
        serde_json::json!({"role": "user", "text": "opening the harbour ledger"}),
        serde_json::json!({
            "role": "assistant",
            "text": "the manifest mentions the cobalt lantern"
        }),
        serde_json::json!({"role": "user", "text": "confirm before shipping"}),
        serde_json::json!({
            "role": "assistant",
            "text": "He said \"ship it\"\nand then closed the ledger."
        }),
    ];
    let text = rows
        .iter()
        .map(|row| serde_json::to_string(row).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(&target, text).expect("target transcript");
    let target_time = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    std::fs::File::options()
        .write(true)
        .open(&target)
        .unwrap()
        .set_modified(target_time)
        .unwrap();

    // Many newer primary and delegated sessions would push the target away (or
    // crowd it out entirely) if recency alone decided the listing.
    for index in 0..30u64 {
        write_session(
            &state,
            host,
            &format!("noise-{index:02}"),
            &format!("NOISE-PRIMARY-{index:02} unrelated topic"),
            10 + index,
        );
        write_session(
            &state,
            host,
            &format!("noise-{index:02}-implementer"),
            &format!("CHILD-ONLY-{index:02} cobalt lantern delegated task"),
            100 + index,
        );
    }

    // A foreign harness session whose escaped assistant text carries a term
    // that is not in the opening prompt.
    let claude = ws
        .home
        .join(".claude")
        .join("projects")
        .join("project")
        .join("claude-abc.jsonl");
    std::fs::create_dir_all(claude.parent().unwrap()).unwrap();
    let claude_rows = [
        r#"{"type":"user","message":{"role":"user","content":"foreign opening prompt"}}"#
            .to_string(),
        format!(
            "{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":{}}}}}",
            serde_json::to_string("FOREIGN-COBALT-LANTERN and he wrote \"ship it\" in the margin")
                .unwrap()
        ),
    ];
    std::fs::write(&claude, claude_rows.join("\n") + "\n").expect("claude fixture");
    let foreign_time = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_500);
    std::fs::File::options()
        .write(true)
        .open(&claude)
        .unwrap()
        .set_modified(foreign_time)
        .unwrap();

    let mut tui = ws.spawn_pane_with_env(
        &[
            "--role",
            "free",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
        ],
        40,
        140,
        &[("HOSTNAME", host.to_string())],
    );
    tui.wait_for_text("Ctrl+C quit", START);
    open_resume(&mut tui);
    tui.wait_for_text("◆ resume", Duration::from_secs(20));

    // Default: primaries only, no sub-session badge, no delegated row.
    tui.wait_for_text("NOISE-PRIMARY-29", Duration::from_secs(20));
    assert!(
        !tui.screen_contains("CHILD-ONLY-"),
        "delegated sub-sessions crowded the default listing\n{}",
        tui.dump()
    );
    assert!(
        !tui.screen_contains("[sub]"),
        "sub-session badge leaked into the default listing\n{}",
        tui.dump()
    );

    // Multi-word term spoken mid-conversation (assistant turn) finds the old
    // primary even though its title never mentions it.
    tui.write_text("cobalt lantern").expect("type query");
    tui.wait_for_text("harbour-log", Duration::from_secs(20));
    assert!(
        !tui.screen_contains("CHILD-ONLY-"),
        "a hidden child matched and displaced the primary\n{}",
        tui.dump()
    );
    for _ in 0.."cobalt lantern".chars().count() {
        tui.write_bytes(b"\x7f").expect("backspace");
    }

    // JSON-escaped assistant text: the raw row contains `\"ship it\"`, while
    // the query is the decoded `"ship it"`.
    tui.write_text("\"ship it\"").expect("type escaped query");
    tui.wait_for_text("harbour-log", Duration::from_secs(20));
    for _ in 0.."\"ship it\"".chars().count() {
        tui.write_bytes(b"\x7f").expect("backspace");
    }

    // Foreign harness assistant text is searched too.
    tui.write_text("foreign-cobalt")
        .expect("type foreign query");
    tui.wait_for_text("claude/claude-abc", Duration::from_secs(20));
    for _ in 0.."foreign-cobalt".chars().count() {
        tui.write_bytes(b"\x7f").expect("backspace");
    }

    // Ctrl+T reveals sub-sessions, each visibly badged and sorted after the
    // primaries. Search for a delegated row while revealed.
    tui.write_bytes(b"\x14").expect("reveal sub-sessions");
    tui.wait_for_text("NOISE-PRIMARY-29", Duration::from_secs(10));
    assert!(
        !tui.screen_contains("CHILD-ONLY-"),
        "revealed sub-sessions displaced primary conversations\n{}",
        tui.dump()
    );
    tui.write_text("CHILD-ONLY-29").expect("type child query");
    tui.wait_for_text("CHILD-ONLY-29", Duration::from_secs(20));
    assert!(
        tui.screen_contains("[sub]"),
        "revealed sub-sessions must carry a distinct badge\n{}",
        tui.dump()
    );

    tui.escape().expect("close picker");
    tui.wait_for_text("Ctrl+C quit", Duration::from_secs(5));
    tui.write_text("/quit").expect("type quit");
    tui.enter().expect("enter");
    let code = tui
        .wait_for_exit(Duration::from_secs(20))
        .unwrap_or_else(|| panic!("TUI did not exit\n{}", tui.dump()));
    assert_eq!(code, 0, "clean exit\n{}", tui.dump());
}

#[test]
fn resume_keeps_role_prefixed_user_tabs_primary_and_hides_delegated_suffixes() {
    let ws = TestWorkspace::new("sessions-role-tabs");
    ws.init();
    let state = state_dir(&ws);
    let host = "testhost";

    // User-owned tabs begin with a role word; delegated tabs end with one.
    write_session(&state, host, "main", "MAIN-PRIMARY parent conversation", 1);
    write_session(
        &state,
        host,
        "reviewer-notes",
        "NOTES-PRIMARY reviewer checklist",
        2,
    );
    write_session(
        &state,
        host,
        "verifier-ui-design",
        "UI-PRIMARY verify the design tokens",
        3,
    );
    // Newer delegated children must never appear in the default listing.
    write_session(
        &state,
        host,
        "main-reviewer",
        "REVIEWER-CHILD delegated review",
        100,
    );
    write_session(
        &state,
        host,
        "main-implementer-1",
        "IMPLEMENTER-CHILD delegated implementation",
        101,
    );

    let mut tui = ws.spawn_pane_with_env(
        &[
            "--role",
            "free",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
        ],
        40,
        140,
        &[("HOSTNAME", host.to_string())],
    );
    tui.wait_for_text("Ctrl+C quit", START);
    open_resume(&mut tui);
    tui.wait_for_text("◆ resume", Duration::from_secs(20));

    tui.wait_for_text("NOTES-PRIMARY", Duration::from_secs(20));
    tui.wait_for_text("UI-PRIMARY", Duration::from_secs(20));
    assert!(
        !tui.screen_contains("REVIEWER-CHILD") && !tui.screen_contains("IMPLEMENTER-CHILD"),
        "delegated role-suffix tabs leaked into the default listing\n{}",
        tui.dump()
    );
    assert!(
        !tui.screen_contains("[sub]"),
        "no sub-session badge belongs in the default listing\n{}",
        tui.dump()
    );

    // The role-prefixed primary is still searchable by default.
    tui.write_text("reviewer checklist").expect("type query");
    tui.wait_for_text("NOTES-PRIMARY", Duration::from_secs(20));
    assert!(
        !tui.screen_contains("REVIEWER-CHILD"),
        "a hidden delegated child displaced the primary\n{}",
        tui.dump()
    );

    tui.escape().expect("close picker");
    tui.wait_for_text("Ctrl+C quit", Duration::from_secs(5));
    tui.write_text("/quit").expect("type quit");
    tui.enter().expect("enter");
    let code = tui
        .wait_for_exit(Duration::from_secs(20))
        .unwrap_or_else(|| panic!("TUI did not exit\n{}", tui.dump()));
    assert_eq!(code, 0, "clean exit\n{}", tui.dump());
}

#[test]
fn thousands_of_conversations_keep_children_out_of_the_default_listing() {
    let ws = TestWorkspace::new("sessions-scale");
    ws.init();
    let state = state_dir(&ws);
    let host = "testhost";

    let seed_started = Instant::now();
    for index in 0..PRIMARIES {
        write_session(
            &state,
            host,
            &format!("primary-{index:04}"),
            &format!("PRIMARY-TOPIC-{index:04} investigate the authentication bug"),
            index as u64,
        );
    }
    // Delegated children are written last (newest on disk). If the default
    // listing did not respect lineage, children would occupy the first screen.
    for index in 0..CHILDREN {
        write_session(
            &state,
            host,
            &format!("child-{index:03}-implementer"),
            &format!("CHILD-ONLY-{index:03} [MORPHEUS IMPLEMENTER] delegated task"),
            PRIMARIES as u64 + index as u64,
        );
    }
    let seed_time = seed_started.elapsed();

    let mut tui = ws.spawn_pane_with_env(
        &[
            "--role",
            "free",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
        ],
        40,
        140,
        &[("HOSTNAME", host.to_string())],
    );
    tui.wait_for_text("Ctrl+C quit", START);

    let opened_at = Instant::now();
    open_resume(&mut tui);
    tui.wait_for_text("◆ resume", Duration::from_secs(20));
    let open_time = opened_at.elapsed();

    // The newest primary is discoverable; the picker did not stall behind the
    // 2,300-file index.
    tui.wait_for_text("PRIMARY-TOPIC-1999", Duration::from_secs(20));
    assert!(
        open_time < Duration::from_secs(10),
        "the picker took {open_time:?} to open over {PRIMARIES}+{CHILDREN} sessions"
    );
    assert!(
        !tui.screen_contains("CHILD-ONLY-"),
        "a delegated child occupied the default primary listing\n{}",
        tui.dump()
    );

    // Sub-sessions are hidden by default even for an explicit query. The
    // footer advertises Ctrl+T; reveal them, then the delegated row is found.
    tui.write_bytes(b"\x14").expect("reveal sub-sessions");
    let typed_at = Instant::now();
    for ch in "child-only-042".chars() {
        tui.write_text(&ch.to_string()).expect("type query");
    }
    tui.wait_for_text("CHILD-ONLY-042", Duration::from_secs(10));
    let search_time = typed_at.elapsed();
    assert!(
        search_time < Duration::from_secs(5),
        "content search took {search_time:?}"
    );
    assert!(
        tui.screen_contains("[sub]"),
        "a revealed sub-session must be visibly badged\n{}",
        tui.dump()
    );

    // Hiding them again removes the child without clearing the query.
    tui.write_bytes(b"\x14").expect("hide sub-sessions");
    let hide_at = Instant::now();
    tui.wait_until(Duration::from_secs(10), |screen| {
        !screen.contains("CHILD-ONLY-042")
    })
    .unwrap_or_else(|| panic!("child stayed visible after hiding subs\n{}", tui.dump()));
    assert!(
        hide_at.elapsed() < Duration::from_secs(5),
        "hide toggle took {:?}",
        hide_at.elapsed()
    );

    // Clearing the query returns to the primary-only listing.
    for _ in 0.."child-only-042".chars().count() {
        tui.write_bytes(b"\x7f").expect("backspace");
    }
    let clear_at = Instant::now();
    tui.wait_for_text("PRIMARY-TOPIC-1999", Duration::from_secs(10));
    assert!(
        clear_at.elapsed() < Duration::from_secs(5),
        "clearing the query did not restore the primary listing promptly"
    );

    eprintln!(
        "seeded {} sessions in {seed_time:?}; picker opened in {open_time:?}; \
         child search in {search_time:?}",
        PRIMARIES + CHILDREN
    );

    tui.escape().expect("close picker");
    tui.wait_for_text("Ctrl+C quit", Duration::from_secs(5));
    tui.write_text("/quit").expect("type quit");
    tui.enter().expect("enter");
    let code = tui
        .wait_for_exit(Duration::from_secs(20))
        .unwrap_or_else(|| panic!("TUI did not exit\n{}", tui.dump()));
    assert_eq!(code, 0, "clean exit\n{}", tui.dump());
}

#[test]
fn session_search_reports_effective_child_filter_even_when_no_rows_match() {
    let ws = TestWorkspace::new("child-filter-json");
    ws.init();
    write_session(&state_dir(&ws), "testhost", "main-reviewer", "lantern", 1);
    let search = |query: &str| {
        let output = ws
            .command()
            .env("HOSTNAME", "testhost")
            .args(["--json", "sessions", "search", query])
            .output()
            .unwrap();
        assert!(output.status.success());
        support::json_stdout(&output)
    };
    let included = search("agents:true role:reviewer");
    assert_eq!(included["include_children"], true);
    assert_eq!(included["sessions"][0]["id"], "main-reviewer");
    assert_eq!(
        search("agents:true role:implementer")["include_children"],
        true
    );
    let hidden = search("agents:false role:reviewer");
    assert_eq!(hidden["include_children"], false);
    assert_eq!(hidden["total"], 0);
}

#[test]
fn enter_resumes_the_displayed_row_after_structured_filters() {
    resume_filtered_reviewer(false);
}

#[test]
fn click_resumes_the_displayed_row_after_structured_filters() {
    resume_filtered_reviewer(true);
}

fn resume_filtered_reviewer(by_mouse: bool) {
    let ws = TestWorkspace::new("resume-filter-selection");
    ws.init();
    let state = state_dir(&ws);
    write_session(&state, "testhost", "main", "primary conversation", 2);
    write_session(
        &state,
        "testhost",
        "main-reviewer",
        "review of the lantern",
        1,
    );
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
        140,
    );
    tui.wait_for_text("Ctrl+C quit", START);
    open_resume(&mut tui);
    tui.wait_for_text("primary conversation", START);
    tui.write_text("agents:true role:reviewer").unwrap();
    tui.wait_for_text("[sub] morpheus/main-reviewer", START);
    if by_mouse {
        let row = tui
            .screen_text()
            .lines()
            .position(|line| line.contains("[sub] morpheus/main-reviewer"))
            .unwrap()
            + 1;
        tui.write_text(&format!("\x1b[<0;50;{row}M\x1b[<0;50;{row}m"))
            .unwrap();
    } else {
        tui.enter().unwrap();
    }
    tui.wait_for_text("resumed morpheus/main-reviewer", Duration::from_secs(5));
    tui.ctrl('d').unwrap();
    assert_eq!(tui.wait_for_exit(START), Some(0));
}
