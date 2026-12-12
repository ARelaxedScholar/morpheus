//! End-to-end acceptance tests for `/bug` and `/git_issue`.
//!
//! Every TUI test drives the compiled `morpheus` binary under a real PTY and a
//! real TCP mock of the GitHub REST API. No production issue is ever created.

mod support;

use std::time::{Duration, Instant};
use support::github::{Behavior, FakeGitHub};
use support::provider::{Chunk, FakeProvider};
use support::pty::PtySession;
use support::TestWorkspace;

const START: Duration = Duration::from_secs(25);

struct Harness {
    ws: TestWorkspace,
    github: FakeGitHub,
    export: std::path::PathBuf,
}

impl Harness {
    fn new(label: &str, behavior: Behavior) -> Self {
        let ws = TestWorkspace::new(label);
        ws.init();
        let github = FakeGitHub::start(behavior, Vec::new());
        let export = ws.dir.join(".issues");
        Self { ws, github, export }
    }

    fn quit(&mut self, tui: &mut PtySession) {
        tui.write_text("/quit").expect("quit");
        tui.enter().expect("enter");
        let code = tui
            .wait_for_exit(Duration::from_secs(15))
            .unwrap_or_else(|| panic!("TUI did not exit\n{}", tui.dump()));
        assert_eq!(code, 0, "clean exit\n{}", tui.dump());
    }
}

fn open_report(tui: &mut PtySession, command: &str, description: &str) {
    tui.write_text(&format!("/{command} {description}"))
        .expect("type command");
    tui.enter().expect("submit command");
    tui.wait_for_text("report issue", START);
}

fn describe_requests(github: &FakeGitHub) -> String {
    github
        .requests()
        .iter()
        .map(|request| format!("{} {} {:?}", request.method, request.path, request.body))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn successful_creation_uses_the_exact_reviewed_payload() {
    let mut h = Harness::new("issue-create", Behavior::Normal);
    let mut tui = h.ws.spawn_pane_with_env(
        &[],
        46,
        150,
        &[
            ("GH_TOKEN", "test-token".to_string()),
            ("MORPHEUS_DISABLE_GH_CLI", "1".to_string()),
            ("MORPHEUS_GITHUB_API", h.github.base_url()),
            ("MORPHEUS_ISSUE_REPO", "acme/widgets".to_string()),
            ("MORPHEUS_ISSUE_VISIBILITY", "private".to_string()),
            ("MORPHEUS_ISSUE_EXPORT_DIR", h.export.display().to_string()),
        ],
    );
    tui.wait_for_text("Ctrl+C quit", START);
    open_report(&mut tui, "bug", "app crashes when I press enter");
    tui.wait_for_text("acme/widgets", START);
    tui.wait_for_text("PRIVATE", START);

    // Export the exact draft before approval, then compare it to the wire body.
    tui.write_text("w").expect("export");
    tui.wait_for_text("exported Markdown", START);
    let exported = std::fs::read_dir(&h.export)
        .expect("export dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "md"))
        .expect("exported markdown file");
    let text = std::fs::read_to_string(&exported).expect("read export");
    let (frontmatter, body) = text.split_once("\n---\n\n").expect("frontmatter separator");
    assert!(frontmatter.contains("repository: acme/widgets"));
    assert!(body.starts_with("<!-- morpheus-diagnostic/v1 fingerprint="));

    tui.ctrl('s').expect("submit");
    tui.wait_for_text("SUBMIT", START);
    tui.write_text("y").expect("confirm");
    tui.wait_for_text("issue created", START);
    assert!(h.github.wait_for_requests(1, START), "no GitHub request");

    let request = h.github.requests().pop().expect("request");
    assert_eq!(request.method, "POST");
    assert!(request.path.ends_with("/repos/acme/widgets/issues"));
    assert_eq!(request.authorization.as_deref(), Some("Bearer test-token"));
    let sent = request.body.expect("json body");
    assert_eq!(
        sent.get("body").and_then(|value| value.as_str()),
        Some(body),
        "the submitted body must be byte-identical to the exported/approved body\n{}",
        describe_requests(&h.github)
    );
    let title = sent.get("title").and_then(|value| value.as_str()).unwrap();
    assert!(
        title.starts_with("[bug] app crashes"),
        "title was {title:?}"
    );
    assert!(body.contains("\"schema\": \"morpheus-diagnostic/v1\""));
    assert!(body.contains("\"harness\""));

    h.quit(&mut tui);
}

#[test]
fn cancellation_sends_nothing() {
    let mut h = Harness::new("issue-cancel", Behavior::Normal);
    let mut tui = h.ws.spawn_pane_with_env(
        &[],
        46,
        150,
        &[
            ("GH_TOKEN", "test-token".to_string()),
            ("MORPHEUS_DISABLE_GH_CLI", "1".to_string()),
            ("MORPHEUS_GITHUB_API", h.github.base_url()),
            ("MORPHEUS_ISSUE_REPO", "acme/widgets".to_string()),
            ("MORPHEUS_ISSUE_VISIBILITY", "private".to_string()),
        ],
    );
    tui.wait_for_text("Ctrl+C quit", START);
    open_report(&mut tui, "bug", "cancel this report");
    tui.escape().expect("cancel");
    let closed = support::wait_until(Duration::from_secs(10), || {
        (!tui.screen_contains("report issue")).then_some(())
    });
    assert!(closed.is_some(), "review pane stayed open\n{}", tui.dump());
    assert_eq!(h.github.request_count(), 0, "cancellation made a request");
    h.quit(&mut tui);
}

#[test]
fn editing_before_submission_changes_the_payload_and_requires_reconfirmation() {
    let mut h = Harness::new("issue-edit", Behavior::Normal);
    let mut tui = h.ws.spawn_pane_with_env(
        &[],
        46,
        150,
        &[
            ("GH_TOKEN", "test-token".to_string()),
            ("MORPHEUS_DISABLE_GH_CLI", "1".to_string()),
            ("MORPHEUS_GITHUB_API", h.github.base_url()),
            ("MORPHEUS_ISSUE_REPO", "acme/widgets".to_string()),
            ("MORPHEUS_ISSUE_VISIBILITY", "private".to_string()),
        ],
    );
    tui.wait_for_text("Ctrl+C quit", START);
    open_report(&mut tui, "bug", "editable title");
    // The title field is focused by default.
    tui.write_text("e").expect("edit title");
    tui.wait_for_text("editing title", START);
    tui.write_text(" EDITED").expect("append");
    tui.enter().expect("save");
    tui.wait_for_text("title saved", START);

    tui.ctrl('s').expect("submit");
    tui.wait_for_text("SUBMIT", START);
    tui.write_text("y").expect("confirm");
    tui.wait_for_text("issue created", START);
    assert!(h.github.wait_for_requests(1, START));
    let sent = h.github.requests().pop().unwrap().body.unwrap();
    let title = sent.get("title").and_then(|value| value.as_str()).unwrap();
    assert!(
        title.contains("EDITED"),
        "edited title was not submitted: {title:?}"
    );
    h.quit(&mut tui);
}

#[test]
fn editing_after_confirmation_invalidates_the_previous_approval() {
    let mut h = Harness::new("issue-reconfirm", Behavior::Normal);
    let mut tui = h.ws.spawn_pane_with_env(
        &[],
        46,
        150,
        &[
            ("GH_TOKEN", "test-token".to_string()),
            ("MORPHEUS_DISABLE_GH_CLI", "1".to_string()),
            ("MORPHEUS_GITHUB_API", h.github.base_url()),
            ("MORPHEUS_ISSUE_REPO", "acme/widgets".to_string()),
            ("MORPHEUS_ISSUE_VISIBILITY", "private".to_string()),
        ],
    );
    tui.wait_for_text("Ctrl+C quit", START);
    open_report(&mut tui, "bug", "first approval");
    tui.ctrl('s').expect("submit");
    tui.wait_for_text("SUBMIT", START);
    // Editing from the confirmation prompt clears the approval.
    tui.write_text("e").expect("edit");
    tui.write_text(" LATE").expect("append");
    tui.enter().expect("save");
    tui.wait_for_text("previous confirmation invalidated", START);
    tui.ctrl('s').expect("submit again");
    tui.wait_for_text("SUBMIT", START);
    tui.write_text("y").expect("confirm");
    tui.wait_for_text("issue created", START);
    assert!(h.github.wait_for_requests(1, START));
    let sent = h.github.requests().pop().unwrap().body.unwrap();
    let title = sent.get("title").and_then(|value| value.as_str()).unwrap();
    assert!(
        title.contains("LATE"),
        "late edit was not submitted: {title:?}"
    );
    assert_eq!(h.github.issues().len(), 1);
    h.quit(&mut tui);
}

#[test]
fn secrets_and_personal_paths_are_redacted_locally() {
    let mut h = Harness::new("issue-redact", Behavior::Normal);
    let mut tui = h.ws.spawn_pane_with_env(
        &[],
        46,
        150,
        &[
            ("GH_TOKEN", "test-token".to_string()),
            ("MORPHEUS_DISABLE_GH_CLI", "1".to_string()),
            ("MORPHEUS_GITHUB_API", h.github.base_url()),
            ("MORPHEUS_ISSUE_REPO", "acme/widgets".to_string()),
            ("MORPHEUS_ISSUE_VISIBILITY", "private".to_string()),
        ],
    );
    tui.wait_for_text("Ctrl+C quit", START);
    open_report(
        &mut tui,
        "bug",
        "crash token=ghp_abcdefghijklmnopqrstuvwxyz from /home/alice/secret/project",
    );
    tui.ctrl('s').expect("submit");
    tui.wait_for_text("SUBMIT", START);
    tui.write_text("y").expect("confirm");
    tui.wait_for_text("issue created", START);
    assert!(h.github.wait_for_requests(1, START));
    let sent = h.github.requests().pop().unwrap().body.unwrap();
    let body = sent.get("body").and_then(|value| value.as_str()).unwrap();
    let title = sent.get("title").and_then(|value| value.as_str()).unwrap();
    for secret in ["ghp_abcdefghijklmnop", "/home/alice", "secret/project"] {
        assert!(!body.contains(secret), "body leaked {secret:?}");
        assert!(!title.contains(secret), "title leaked {secret:?}");
    }
    assert!(body.contains("[REDACTED]"), "token was not redacted");
    assert!(body.contains("<path>"), "path was not redacted");
    h.quit(&mut tui);
}

#[test]
fn public_repository_is_warned_about_before_confirmation() {
    let mut h = Harness::new("issue-public", Behavior::Normal);
    let mut tui = h.ws.spawn_pane_with_env(
        &[],
        46,
        150,
        &[
            ("GH_TOKEN", "test-token".to_string()),
            ("MORPHEUS_DISABLE_GH_CLI", "1".to_string()),
            ("MORPHEUS_GITHUB_API", h.github.base_url()),
            ("MORPHEUS_ISSUE_REPO", "acme/widgets".to_string()),
            ("MORPHEUS_ISSUE_VISIBILITY", "public".to_string()),
        ],
    );
    tui.wait_for_text("Ctrl+C quit", START);
    open_report(&mut tui, "bug", "public visibility check");
    tui.wait_for_text("PUBLIC", START);
    tui.wait_for_text("anyone can read this report", START);
    assert_eq!(h.github.request_count(), 0);
    tui.escape().expect("close");
    assert!(
        support::wait_until(Duration::from_secs(10), || {
            (!tui.screen_contains("report issue")).then_some(())
        })
        .is_some(),
        "review pane did not close\n{}",
        tui.dump()
    );
    h.quit(&mut tui);
}

#[test]
fn missing_authentication_fails_gracefully_and_export_still_works() {
    let mut h = Harness::new("issue-noauth", Behavior::Normal);
    let mut tui = h.ws.spawn_pane_with_env(
        &[],
        46,
        150,
        &[
            ("MORPHEUS_DISABLE_GH_CLI", "1".to_string()),
            ("MORPHEUS_GITHUB_API", h.github.base_url()),
            ("MORPHEUS_ISSUE_REPO", "acme/widgets".to_string()),
            ("MORPHEUS_ISSUE_VISIBILITY", "private".to_string()),
            ("MORPHEUS_ISSUE_EXPORT_DIR", h.export.display().to_string()),
        ],
    );
    tui.wait_for_text("Ctrl+C quit", START);
    open_report(&mut tui, "bug", "no token here");
    tui.wait_for_text("missing", START);
    tui.ctrl('s').expect("submit");
    tui.wait_for_text("cannot submit", START);
    assert_eq!(h.github.request_count(), 0, "missing auth must not submit");
    tui.write_text("w").expect("export");
    tui.wait_for_text("exported Markdown", START);
    let exported = std::fs::read_dir(&h.export)
        .expect("export dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|ext| ext == "md"))
        .expect("offline export");
    assert!(std::fs::read_to_string(exported)
        .unwrap()
        .contains("morpheus-diagnostic/v1"));
    tui.escape().expect("close");
    assert!(
        support::wait_until(Duration::from_secs(10), || {
            (!tui.screen_contains("report issue")).then_some(())
        })
        .is_some(),
        "review pane did not close\n{}",
        tui.dump()
    );
    h.quit(&mut tui);
}

#[test]
fn submission_reuses_gh_cli_authentication() {
    let mut h = Harness::new("issue-gh-auth", Behavior::Normal);
    h.ws.install_binary(
        "gh",
        "#!/bin/sh\nif [ \"$1\" = auth ] && [ \"$2\" = token ]; then\n  printf '%s\\n' gh-cli-token\n  exit 0\nfi\nexit 1\n",
    );
    let path = h.ws.path_env();
    let mut tui = h.ws.spawn_pane_with_env(
        &[],
        46,
        150,
        &[
            ("PATH", path),
            ("MORPHEUS_GITHUB_API", h.github.base_url()),
            ("MORPHEUS_ISSUE_REPO", "acme/widgets".to_string()),
            ("MORPHEUS_ISSUE_VISIBILITY", "private".to_string()),
        ],
    );
    tui.wait_for_text("Ctrl+C quit", START);
    open_report(&mut tui, "bug", "gh authentication");
    tui.wait_for_text("gh auth", START);
    tui.ctrl('s').expect("submit");
    tui.wait_for_text("SUBMIT", START);
    tui.write_text("y").expect("confirm");
    tui.wait_for_text("issue created", START);
    assert!(h.github.wait_for_requests(1, START));
    let request = h.github.requests().pop().expect("request");
    assert_eq!(
        request.authorization.as_deref(),
        Some("Bearer gh-cli-token"),
        "gh auth token was not reused"
    );
    h.quit(&mut tui);
}

#[test]
fn permission_failure_is_reported_without_losing_the_pane() {
    let mut h = Harness::new("issue-permission", Behavior::Forbidden);
    let mut tui = h.ws.spawn_pane_with_env(
        &[],
        46,
        150,
        &[
            ("GH_TOKEN", "test-token".to_string()),
            ("MORPHEUS_DISABLE_GH_CLI", "1".to_string()),
            ("MORPHEUS_GITHUB_API", h.github.base_url()),
            ("MORPHEUS_ISSUE_REPO", "acme/widgets".to_string()),
            ("MORPHEUS_ISSUE_VISIBILITY", "private".to_string()),
        ],
    );
    tui.wait_for_text("Ctrl+C quit", START);
    open_report(&mut tui, "bug", "permission failure");
    tui.ctrl('s').expect("submit");
    tui.wait_for_text("SUBMIT", START);
    tui.write_text("y").expect("confirm");
    tui.wait_for_text("not submitted", START);
    assert!(tui.screen_contains("403"), "permission error was not shown");
    assert!(
        tui.screen_contains("report issue"),
        "pane closed on failure"
    );
    tui.escape().expect("close");
    assert!(
        support::wait_until(Duration::from_secs(10), || {
            (!tui.screen_contains("report issue")).then_some(())
        })
        .is_some(),
        "review pane did not close\n{}",
        tui.dump()
    );
    h.quit(&mut tui);
}

#[test]
fn network_failure_keeps_the_review_pane_and_reports_the_error() {
    let mut h = Harness::new("issue-network", Behavior::CloseConnection);
    let mut tui = h.ws.spawn_pane_with_env(
        &[],
        46,
        150,
        &[
            ("GH_TOKEN", "test-token".to_string()),
            ("MORPHEUS_DISABLE_GH_CLI", "1".to_string()),
            ("MORPHEUS_GITHUB_API", h.github.base_url()),
            ("MORPHEUS_ISSUE_REPO", "acme/widgets".to_string()),
            ("MORPHEUS_ISSUE_VISIBILITY", "private".to_string()),
        ],
    );
    tui.wait_for_text("Ctrl+C quit", START);
    open_report(&mut tui, "bug", "network failure");
    tui.ctrl('s').expect("submit");
    tui.wait_for_text("SUBMIT", START);
    tui.write_text("y").expect("confirm");
    tui.wait_for_text("not submitted", START);
    assert!(
        tui.screen_contains("report issue"),
        "pane closed on failure"
    );
    assert_eq!(h.github.issues().len(), 0);
    tui.escape().expect("close");
    assert!(
        support::wait_until(Duration::from_secs(10), || {
            (!tui.screen_contains("report issue")).then_some(())
        })
        .is_some(),
        "review pane did not close\n{}",
        tui.dump()
    );
    h.quit(&mut tui);
}

#[test]
fn duplicate_reports_offer_linking_and_commenting() {
    let mut h = Harness::new("issue-duplicate", Behavior::Normal);
    let mut tui = h.ws.spawn_pane_with_env(
        &[],
        46,
        150,
        &[
            ("GH_TOKEN", "test-token".to_string()),
            ("MORPHEUS_DISABLE_GH_CLI", "1".to_string()),
            ("MORPHEUS_GITHUB_API", h.github.base_url()),
            ("MORPHEUS_ISSUE_REPO", "acme/widgets".to_string()),
            ("MORPHEUS_ISSUE_VISIBILITY", "private".to_string()),
        ],
    );
    tui.wait_for_text("Ctrl+C quit", START);

    // First report establishes the fingerprint on the mock repository.
    open_report(&mut tui, "bug", "same defect");
    tui.ctrl('s').expect("submit");
    tui.wait_for_text("SUBMIT", START);
    tui.write_text("y").expect("confirm");
    tui.wait_for_text("issue created", START);
    assert!(h.github.wait_for_requests(1, START));

    // Second report: duplicate scan is a read; linking changes only the body.
    open_report(&mut tui, "bug", "same defect again");
    tui.write_text("d").expect("duplicate check");
    tui.wait_for_text("existing report", START);
    tui.wait_for_text("#100", START);
    tui.write_text("l").expect("link");
    tui.wait_for_text("linked existing issue #100", START);
    tui.ctrl('s').expect("submit");
    tui.wait_for_text("SUBMIT", START);
    tui.write_text("y").expect("confirm");
    tui.wait_for_text("issue created", START);
    assert!(h.github.wait_for_requests(3, START));
    let requests = h.github.requests();
    let second = requests
        .iter()
        .filter(|request| request.method == "POST" && request.path.ends_with("/issues"))
        .nth(1)
        .expect("second issue request");
    let body = second
        .body
        .as_ref()
        .and_then(|body| body.get("body"))
        .and_then(|value| value.as_str())
        .unwrap();
    assert!(body.contains("Related: #100"), "link missing from body");

    // Third report: commenting transmits the exact body only after `y`.
    open_report(&mut tui, "git_issue", "same defect comment");
    tui.wait_for_text("[issue] same defect comment", START);
    tui.write_text("d").expect("duplicate check");
    tui.wait_for_text("existing report", START);
    tui.write_text("c").expect("comment");
    tui.wait_for_text("comment on #100", START);
    tui.write_text("y").expect("confirm comment");
    tui.wait_for_text("issue comment created", START);
    assert!(h.github.requests().iter().any(|request| {
        request.method == "POST" && request.path.ends_with("/issues/100/comments")
    }));

    h.quit(&mut tui);
}

#[test]
fn reporting_works_while_an_agent_is_running() {
    let ws = TestWorkspace::new("issue-active");
    ws.init();
    let added = ws.run(&[
        "models",
        "add",
        "ollama",
        "fixture-model",
        "--workspace",
        "--label",
        "Fixture",
    ]);
    assert!(
        added.status.success(),
        "models add failed: {}",
        String::from_utf8_lossy(&added.stderr)
    );
    let provider = FakeProvider::start(|_body, _index| {
        vec![
            Chunk::text("working…"),
            Chunk::Delay(Duration::from_secs(8)),
            Chunk::Finish("stop"),
            Chunk::Done,
        ]
    });
    let github = FakeGitHub::start(Behavior::Normal, Vec::new());
    let export = ws.dir.join(".issues");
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
        46,
        150,
        &[
            ("GH_TOKEN", "test-token".to_string()),
            ("MORPHEUS_DISABLE_GH_CLI", "1".to_string()),
            ("MORPHEUS_GITHUB_API", github.base_url()),
            ("MORPHEUS_ISSUE_REPO", "acme/widgets".to_string()),
            ("MORPHEUS_ISSUE_VISIBILITY", "private".to_string()),
            ("MORPHEUS_ISSUE_EXPORT_DIR", export.display().to_string()),
            ("OLLAMA_HOST", provider.base_url()),
        ],
    );
    tui.wait_for_text("Ctrl+C quit", START);
    tui.write_text("say hello").expect("prompt");
    tui.enter().expect("send");
    tui.wait_for_text("working…", START);

    open_report(&mut tui, "bug", "agent still running");
    tui.ctrl('s').expect("submit");
    tui.wait_for_text("SUBMIT", START);
    tui.write_text("y").expect("confirm");
    tui.wait_for_text("issue created", START);
    assert!(github.wait_for_requests(1, START));
    let sent = github.requests().pop().unwrap().body.unwrap();
    let body = sent.get("body").and_then(|value| value.as_str()).unwrap();
    assert!(
        body.contains("\"worker_state\": \"running\""),
        "the report did not capture the active worker\n{body}"
    );
    // The turn is still alive after the report was submitted.
    assert!(provider.request_count() >= 1);
    tui.write_text("/quit").expect("quit");
    tui.enter().expect("enter");
    let _ = tui.wait_for_exit(Duration::from_secs(15));
}

#[test]
fn large_diagnostic_histories_stay_bounded() {
    use morpheus_runtime::diagnostics::{
        self, DiagnosticContext, DiagnosticEventKind, IssueKind, MAX_DIAGNOSTIC_EVENTS,
        MAX_ISSUE_BODY_BYTES,
    };
    let buffer = diagnostics::buffer();
    buffer.clear();
    let started = Instant::now();
    for index in 0..50_000u64 {
        buffer.record(
            DiagnosticEventKind::ToolCall,
            Some("stress"),
            format!("event {index} /home/alice/project ghp_abcdefghijklmnop"),
        );
    }
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(5), "capture took {elapsed:?}");
    assert_eq!(buffer.len(), MAX_DIAGNOSTIC_EVENTS);
    let report = diagnostics::build_report(
        IssueKind::Bug,
        "large history",
        DiagnosticContext {
            harness: Some("morpheus".into()),
            ..Default::default()
        },
    );
    let draft = report.issue_draft("acme/widgets", "private");
    assert!(draft.body.len() <= MAX_ISSUE_BODY_BYTES);
    assert!(draft.body.contains("\"truncated\": true"));
    assert!(!draft.body.contains("/home/alice"));
    assert!(!draft.body.contains("ghp_abcdefghijklmnop"));
    buffer.clear();
}
