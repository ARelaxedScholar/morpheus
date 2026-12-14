//! Harness-level fixtures for conversation discovery, search, and handoff.
//!
//! These tests build a realistic isolated state store (logs + transcripts +
//! foreign harness stores) and drive the same public APIs the TUI uses. They
//! deliberately avoid unit-level shortcuts: every assertion is about what a
//! user would see in `/resume` or what the receiving agent receives on the
//! wire after a resume/restart.

use morpheus_runtime::{
    discover_resumable_sessions_streaming_with_home, resume_foreign_session,
    search_resumable_sessions_with_home, search_session_content, SessionSearchQuery, SessionSource,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let unique = format!(
        "morpheus-session-resume-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn transcript_row(role: &str, text: &str) -> String {
    serde_json::to_string(&serde_json::json!({ "role": role, "text": text })).expect("row")
}

fn write_transcript(state: &Path, host: &str, tab: &str, rows: &[String]) -> PathBuf {
    let dir = state.join("transcripts");
    std::fs::create_dir_all(&dir).expect("transcripts");
    let path = dir.join(format!("{host}-{tab}.jsonl"));
    std::fs::write(&path, rows.join("\n") + "\n").expect("transcript");
    path
}

fn write_ledger(state: &Path, host: &str, tab: &str) {
    let dir = state.join("logs");
    std::fs::create_dir_all(&dir).expect("logs");
    std::fs::write(
        dir.join(format!("{host}-{tab}.jsonl")),
        "{\"seq\":1,\"kind\":\"RequestShaped\",\"request_id\":\"req_fixture\",\"harness\":\"morpheus\"}\n",
    )
    .expect("ledger");
}

fn set_mtime(path: &Path, unix_ms: u64) {
    let file = std::fs::File::options()
        .write(true)
        .open(path)
        .expect("reopen fixture");
    file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(unix_ms))
        .expect("set mtime");
}

#[test]
fn transcript_only_tab_is_discoverable_and_short_conversation_round_trips_verbatim() {
    let root = temp_dir("transcript-only");
    let state = root.join("state");
    let home = root.join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let host = "host";

    let assistant_four = "TURN-FOUR-ASSISTANT: He said \"ship it\"\nand then left the harbour.";
    let rows = vec![
        transcript_row("user", "TURN-ONE-USER: remember the cobalt lantern"),
        transcript_row("assistant", "TURN-TWO-ASSISTANT: the lantern is packed"),
        transcript_row("user", "TURN-THREE-USER: sail at dawn"),
        transcript_row("assistant", assistant_four),
    ];
    // No ledger at all: the transcript alone must make the tab resumable.
    let transcript = write_transcript(&state, host, "main", &rows);
    set_mtime(&transcript, 1_700_000_000_250);

    let mut found = Vec::new();
    discover_resumable_sessions_streaming_with_home(&state, host, Some(&home), |session| {
        found.push(session);
        true
    });
    let main = found
        .iter()
        .find(|session| session.id == "main")
        .expect("transcript-only tab is discovered");
    assert!(!main.is_child);
    assert_eq!(main.source, SessionSource::MorpheusTab);
    assert_eq!(main.turns, 4, "all user+assistant transcript rows count");
    assert_eq!(
        main.updated_unix_ms, 1_700_000_000_250,
        "recency follows the transcript, not a missing ledger"
    );
    assert!(main.title.contains("cobalt lantern"));

    let engine = morpheus_runtime::MorpheusEngine::open(&state, host, "main").unwrap();
    let packet = resume_foreign_session(&engine, main, "claude").expect("sealed packet");
    packet.verify().expect("packet verifies");
    assert_eq!(
        packet.recent_messages.len(),
        4,
        "a four-message conversation travels whole: {:?}",
        packet.recent_messages
    );
    let roles: Vec<&str> = packet
        .recent_messages
        .iter()
        .map(|message| message.role.as_str())
        .collect();
    assert_eq!(roles, ["user", "assistant", "user", "assistant"]);
    assert_eq!(
        packet.recent_messages[3].text, assistant_four,
        "assistant text is carried verbatim, including quotes and newlines"
    );
    assert!(packet
        .verbatim_user_intent_and_rules
        .contains("TURN-ONE-USER: remember the cobalt lantern"));
    assert!(packet
        .verbatim_user_intent_and_rules
        .contains("TURN-THREE-USER: sail at dawn"));

    let block = packet.render_prompt_block(Some(&transcript.display().to_string()));
    for expected in [
        "TURN-ONE-USER: remember the cobalt lantern",
        "TURN-TWO-ASSISTANT: the lantern is packed",
        "TURN-THREE-USER: sail at dawn",
        assistant_four,
    ] {
        assert!(
            block.contains(expected),
            "handoff block lost {expected:?}:\n{block}"
        );
    }
    assert!(block.contains("The last 4 messages are reproduced verbatim"));
    assert!(
        !block.contains("read_handle"),
        "external target claude must not receive read_handle:\n{block}"
    );
    let receipt_handle = packet
        .packet_receipt
        .as_deref()
        .expect("resume_foreign_session seals a packet receipt");
    let receipt_blob = packet
        .receipt_blob_path(receipt_handle)
        .expect("handles_dir resolves receipt blob path");
    assert!(
        receipt_blob.is_file(),
        "receipt blob must exist on disk: {}",
        receipt_blob.display()
    );
    assert!(block.contains(&receipt_blob.display().to_string()));
    assert!(block.contains(&format!("morpheus handles get {receipt_handle}")));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn children_stay_out_of_the_default_search_and_recent_activity_sorts_first() {
    let root = temp_dir("children-search");
    let state = root.join("state");
    let home = root.join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let host = "host";

    write_ledger(&state, host, "old-primary");
    let old = write_transcript(
        &state,
        host,
        "old-primary",
        &[
            transcript_row("user", "OLD-PRIMARY: work on the scheduler"),
            transcript_row("assistant", "OLD-ASSISTANT: acknowledged"),
        ],
    );
    set_mtime(&old, 1_700_000_000_000);

    // Newer delegated children would crowd the first page if lineage were
    // ignored. They carry the role preamble and the tab suffix.
    for index in 0..40 {
        let tab = format!("old-primary-implementer-{index:02}");
        let child = write_transcript(
            &state,
            host,
            &tab,
            &[
                transcript_row("user", "[MORPHEUS IMPLEMENTER] delegated CHILD-ONLY task"),
                transcript_row("assistant", "child work"),
            ],
        );
        set_mtime(&child, 1_700_000_000_500 + index as u64);
    }

    write_ledger(&state, host, "recent-primary");
    let recent = write_transcript(
        &state,
        host,
        "recent-primary",
        &[
            transcript_row("user", "RECENT-USER: opening the quasar telescope"),
            transcript_row(
                "assistant",
                "RECENT-ASSISTANT: the rollout uses the cobalt lantern tonight",
            ),
            transcript_row("user", "RECENT-USER-TWO: confirm before shipping"),
        ],
    );
    set_mtime(&recent, 1_700_000_009_000);

    let never = AtomicBool::new(false);
    let all_query = SessionSearchQuery {
        text: None,
        include_children: false,
        harness: None,
    };
    let report =
        search_resumable_sessions_with_home(&state, host, Some(&home), &all_query, 100, &never);
    assert!(report.complete(), "{report:?}");
    let ids: Vec<&str> = report
        .sessions
        .iter()
        .map(|session| session.id.as_str())
        .collect();
    assert_eq!(ids, ["recent-primary", "old-primary"], "{ids:?}");
    assert!(
        report.sessions.iter().all(|session| !session.is_child),
        "default search never surfaces delegated children"
    );

    let with_children = SessionSearchQuery {
        text: Some("CHILD-ONLY".into()),
        include_children: true,
        harness: None,
    };
    let children =
        search_resumable_sessions_with_home(&state, host, Some(&home), &with_children, 100, &never);
    assert!(
        !children.sessions.is_empty() && children.sessions.iter().all(|session| session.is_child),
        "an explicit include_children search still reaches delegated rows"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn search_finds_recent_conversations_by_any_user_or_assistant_terms() {
    let root = temp_dir("search-terms");
    let state = root.join("state");
    let home = root.join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let host = "host";

    write_ledger(&state, host, "recent");
    let transcript = write_transcript(
        &state,
        host,
        "recent",
        &[
            transcript_row("user", "UNIQUE-OPENING: plan the harbour trip"),
            transcript_row(
                "assistant",
                "UNIQUE-MIDDLE: the manifest mentions the cobalt lantern",
            ),
            transcript_row("user", "UNIQUE-LATEST: add the brass compass"),
            transcript_row(
                "assistant",
                "UNIQUE-ANSWER: He said \"ship it\"\nand then closed the ledger.",
            ),
        ],
    );
    set_mtime(&transcript, 1_700_000_009_000);

    // A newer, noisy child store that must never satisfy a primary search.
    for index in 0..20 {
        let child = write_transcript(
            &state,
            host,
            &format!("noise-implementer-{index:02}"),
            &[transcript_row(
                "user",
                "[MORPHEUS IMPLEMENTER] cobalt lantern noise",
            )],
        );
        set_mtime(&child, 1_700_000_009_500 + index as u64);
    }

    let never = AtomicBool::new(false);
    for query in [
        "cobalt",               // single word, assistant message only
        "cobalt lantern",       // multi-word tokens in one assistant turn
        "UNIQUE-OPENING brass", // tokens spread across user turns
        "\"ship it\"",          // JSON-escaped quotes in an assistant turn
        "manifest ledger",      // tokens spread across assistant turns
    ] {
        let filter = SessionSearchQuery {
            text: Some(query.into()),
            include_children: false,
            harness: None,
        };
        let report =
            search_resumable_sessions_with_home(&state, host, Some(&home), &filter, 10, &never);
        assert!(
            report.complete(),
            "search for {query:?} was partial: {report:?}"
        );
        assert_eq!(
            report.sessions.len(),
            1,
            "search for {query:?} should find exactly the primary conversation, got {:?}",
            report
                .sessions
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(report.sessions[0].id, "recent", "query {query:?}");
    }

    // The low-level content search is dialect-blind and decodes JSON escapes.
    assert!(search_session_content(&transcript, "\"ship it\"", &never).matched);
    assert!(search_session_content(&transcript, "opening ledger", &never).matched);

    let _ = std::fs::remove_dir_all(&root);
}

fn find_session<'a>(
    sessions: &'a [morpheus_runtime::ResumableSession],
    id: &str,
) -> &'a morpheus_runtime::ResumableSession {
    sessions
        .iter()
        .find(|session| session.id == id)
        .unwrap_or_else(|| {
            panic!(
                "missing session {id}; found {:?}",
                sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>()
            )
        })
}

#[test]
fn user_owned_role_prefixed_tabs_stay_primary_next_to_delegated_children() {
    let root = temp_dir("role-prefixed-tabs");
    let state = root.join("state");
    let home = root.join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let host = "host";

    // User-owned tabs may begin with a role word; only a role *suffix* after a
    // parent marks delegation.
    let tabs = [
        ("main", "MAIN-PRIMARY: parent conversation"),
        ("reviewer-notes", "NOTES-PRIMARY: reviewer checklist"),
        ("verifier-ui-design", "UI-PRIMARY: verify the design tokens"),
        ("main-reviewer", "REVIEWER-CHILD: delegated review"),
        (
            "main-implementer-1",
            "IMPLEMENTER-CHILD: delegated implementation",
        ),
    ];
    for (index, (tab, text)) in tabs.iter().enumerate() {
        let path = write_transcript(
            &state,
            host,
            tab,
            &[
                transcript_row("user", text),
                transcript_row("assistant", "acknowledged"),
            ],
        );
        set_mtime(&path, 1_700_000_000_000 + index as u64 * 1_000);
    }

    let mut found = Vec::new();
    discover_resumable_sessions_streaming_with_home(&state, host, Some(&home), |session| {
        found.push(session);
        true
    });

    for id in ["main", "reviewer-notes", "verifier-ui-design"] {
        let session = find_session(&found, id);
        assert!(
            !session.is_child,
            "{id} must stay a primary session: {session:?}"
        );
    }
    for id in ["main-reviewer", "main-implementer-1"] {
        let session = find_session(&found, id);
        assert!(
            session.is_child,
            "{id} must be a delegated child: {session:?}"
        );
    }

    let never = AtomicBool::new(false);
    let listing = search_resumable_sessions_with_home(
        &state,
        host,
        Some(&home),
        &SessionSearchQuery {
            text: None,
            include_children: false,
            harness: None,
        },
        100,
        &never,
    );
    assert!(listing.complete(), "{listing:?}");
    let ids: Vec<&str> = listing
        .sessions
        .iter()
        .map(|session| session.id.as_str())
        .collect();
    for id in ["main", "reviewer-notes", "verifier-ui-design"] {
        assert!(ids.contains(&id), "default listing lost {id}: {ids:?}");
    }
    for id in ["main-reviewer", "main-implementer-1"] {
        assert!(
            !ids.contains(&id),
            "default listing leaked delegated child {id}: {ids:?}"
        );
    }

    for (query, expected) in [
        ("NOTES-PRIMARY", "reviewer-notes"),
        ("UI-PRIMARY", "verifier-ui-design"),
    ] {
        let report = search_resumable_sessions_with_home(
            &state,
            host,
            Some(&home),
            &SessionSearchQuery {
                text: Some(query.into()),
                include_children: false,
                harness: None,
            },
            10,
            &never,
        );
        assert!(report.complete(), "{query}: {report:?}");
        assert_eq!(
            report
                .sessions
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            [expected],
            "search for {query:?} must reach the primary user tab"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn quoting_a_delegated_preamble_never_hides_a_primary_conversation() {
    let root = temp_dir("quoted-preamble");
    let state = root.join("state");
    let home = root.join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let host = "host";

    // Turn one quotes the phrase inside an ordinary question.
    let first = write_transcript(
        &state,
        host,
        "question-first",
        &[
            transcript_row("user", "what does 'you are a subagent' mean?"),
            transcript_row(
                "assistant",
                "QUOTE-FIRST-ANSWER: it describes a delegated worker",
            ),
        ],
    );
    set_mtime(&first, 1_700_000_000_100);

    // A later turn quotes it after an ordinary opening.
    let later = write_transcript(
        &state,
        host,
        "question-later",
        &[
            transcript_row("user", "open the harbour ledger"),
            transcript_row("assistant", "QUOTE-LATER-ANSWER: the ledger is open"),
            transcript_row("user", "what does 'you are a subagent' mean?"),
            transcript_row("assistant", "it describes a delegated worker"),
        ],
    );
    set_mtime(&later, 1_700_000_000_200);

    // Genuine delegated preambles at the start of turn one stay children.
    for (index, (tab, preamble)) in [
        (
            "delegated-tag",
            "[MORPHEUS IMPLEMENTER] CHILD-ONLY-PREAMBLE delegated task",
        ),
        (
            "delegated-prose",
            "You are a subagent. CHILD-ONLY-PREAMBLE read the plan.",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let path = write_transcript(
            &state,
            host,
            tab,
            &[
                transcript_row("user", preamble),
                transcript_row("assistant", "child work"),
            ],
        );
        set_mtime(&path, 1_700_000_000_300 + index as u64);
    }

    let mut found = Vec::new();
    discover_resumable_sessions_streaming_with_home(&state, host, Some(&home), |session| {
        found.push(session);
        true
    });

    for id in ["question-first", "question-later"] {
        let session = find_session(&found, id);
        assert!(
            !session.is_child,
            "{id} only quotes the phrase and must stay primary: {session:?}"
        );
    }
    for id in ["delegated-tag", "delegated-prose"] {
        let session = find_session(&found, id);
        assert!(
            session.is_child,
            "{id} carries a real preamble: {session:?}"
        );
    }

    let never = AtomicBool::new(false);
    for (query, expected) in [
        ("QUOTE-FIRST", "question-first"),
        ("QUOTE-LATER", "question-later"),
        ("you are a subagent", "question-first"),
    ] {
        let report = search_resumable_sessions_with_home(
            &state,
            host,
            Some(&home),
            &SessionSearchQuery {
                text: Some(query.into()),
                include_children: false,
                harness: None,
            },
            10,
            &never,
        );
        assert!(report.complete(), "{query}: {report:?}");
        assert!(
            report.sessions.iter().any(|session| session.id == expected),
            "default search for {query:?} must find {expected}: {:?}",
            report
                .sessions
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>()
        );
        assert!(
            report.sessions.iter().all(|session| !session.is_child),
            "default search returned a child: {report:?}"
        );
    }

    let children = search_resumable_sessions_with_home(
        &state,
        host,
        Some(&home),
        &SessionSearchQuery {
            text: Some("CHILD-ONLY-PREAMBLE".into()),
            include_children: true,
            harness: None,
        },
        10,
        &never,
    );
    assert!(children.complete(), "{children:?}");
    assert!(
        children
            .sessions
            .iter()
            .any(|session| session.id == "delegated-tag"),
        "an explicit include_children search still reaches the delegated row: {children:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn explicit_lineage_and_structured_filters_work_without_naming_heuristics() {
    let root = temp_dir("explicit-lineage-filters");
    let state = root.join("state");
    let home = root.join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let host = "host";

    // A child tab whose name has NO `-reviewer`/`-implementer` suffix, classified
    // solely by its durable SessionLineage header.
    morpheus_runtime::record_session_lineage(
        &state,
        host,
        "opaque-worker-42",
        &morpheus_runtime::SessionLineage {
            parent_conversation_id: Some("main".into()),
            agent_id: Some("agent-42".into()),
            task_id: Some("s2".into()),
            run_id: Some("plan-1".into()),
            role: Some("reviewer".into()),
        },
    )
    .unwrap();
    morpheus_runtime::append_morpheus_transcript_turn(
        &state,
        host,
        "opaque-worker-42",
        morpheus_runtime::PreviewRole::User,
        None,
        "audit the authentication flow",
    )
    .unwrap();
    let child_path = morpheus_runtime::morpheus_transcript_path(&state, host, "opaque-worker-42");
    set_mtime(&child_path, 1_796_083_200_000); // 2026-12-01T00:00:00Z

    let primary_path = write_transcript(
        &state,
        host,
        "main",
        &[transcript_row("user", "primary authentication discussion")],
    );
    set_mtime(&primary_path, 1_793_491_200_000); // 2026-11-01T00:00:00Z

    let never = AtomicBool::new(false);
    // Default search hides the explicit-lineage child even though its name has no suffix.
    let default_report = search_resumable_sessions_with_home(
        &state,
        host,
        Some(&home),
        &SessionSearchQuery {
            text: Some("authentication".into()),
            include_children: false,
            harness: None,
        },
        10,
        &never,
    );
    assert_eq!(
        default_report
            .sessions
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        ["main"]
    );

    // Structured filters: `agents:true role:reviewer after:2026-11-15 authentication`
    let filtered = search_resumable_sessions_with_home(
        &state,
        host,
        Some(&home),
        &SessionSearchQuery {
            text: Some("agents:true role:reviewer after:2026-11-15 authentication".into()),
            include_children: false,
            harness: None,
        },
        10,
        &never,
    );
    assert_eq!(filtered.sessions.len(), 1, "{filtered:?}");
    assert_eq!(filtered.sessions[0].id, "opaque-worker-42");
    assert!(filtered.sessions[0].is_child);
    assert_eq!(
        filtered.sessions[0]
            .lineage
            .as_ref()
            .and_then(|l| l.parent_conversation_id.as_deref()),
        Some("main")
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn external_harness_handoff_omits_read_handle_and_provides_real_paths() {
    let root = temp_dir("external-handoff-contract");
    let state = root.join("state");
    let home = root.join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let host = "host";

    let rows = vec![
        transcript_row("user", "Fix the auth switch bug without losing history."),
        transcript_row("assistant", "Investigating the session lifecycle."),
    ];
    let transcript = write_transcript(&state, host, "main", &rows);
    set_mtime(&transcript, 1_700_000_000_500);

    let engine = morpheus_runtime::MorpheusEngine::open(&state, host, "main").unwrap();
    let artifact_receipt = engine.put_receipt(b"persisted artifact payload").unwrap();

    let mut found = Vec::new();
    discover_resumable_sessions_streaming_with_home(&state, host, Some(&home), |session| {
        found.push(session);
        true
    });
    let main = find_session(&found, "main");

    for external in [
        "opencode",
        "agy",
        "claude",
        "codex",
        "pi",
        "reasonix",
        "custom-external",
    ] {
        let packet = resume_foreign_session(&engine, main, external).expect("sealed packet");
        packet.verify().expect("packet verifies");
        assert!(packet
            .memory_and_artifact_handles
            .contains(&artifact_receipt.handle));
        let receipt_handle = packet
            .packet_receipt
            .as_deref()
            .expect("packet receipt present");
        let receipt_blob = packet
            .receipt_blob_path(receipt_handle)
            .expect("receipt blob path present");
        let artifact_blob = packet
            .receipt_blob_path(&artifact_receipt.handle)
            .expect("artifact blob path present");
        assert!(receipt_blob.is_file());
        assert!(artifact_blob.is_file());

        let block = packet.render_prompt_block(Some(&transcript.display().to_string()));
        assert!(
            !block.contains("read_handle"),
            "{external} handoff leaked read_handle:\n{block}"
        );
        assert!(block.contains(&receipt_blob.display().to_string()));
        assert!(block.contains(&artifact_blob.display().to_string()));
        assert!(block.contains(&format!("morpheus handles get {receipt_handle}")));
        assert!(block.contains(&format!(
            "morpheus handles get {}",
            artifact_receipt.handle
        )));
    }

    for builtin in ["morpheus", "builtin"] {
        let packet = resume_foreign_session(&engine, main, builtin).expect("sealed packet");
        packet.verify().expect("packet verifies");
        let block = packet.render_prompt_block(Some(&transcript.display().to_string()));
        assert!(
            block.contains("retrieve with read_handle"),
            "{builtin} handoff should advertise read_handle:\n{block}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}
