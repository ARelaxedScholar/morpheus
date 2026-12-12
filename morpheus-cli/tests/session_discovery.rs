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

    // Typing a child title reaches the child and remains responsive.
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
