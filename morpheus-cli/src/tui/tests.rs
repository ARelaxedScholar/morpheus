use super::*;

static TEST_ENV_LOCK: Mutex<()> = Mutex::new(());

struct TestXdgConfigGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev_xdg: Option<std::ffi::OsString>,
    xdg_dir: PathBuf,
}

impl TestXdgConfigGuard {
    fn new(base: &Path) -> Self {
        let lock = TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let xdg_dir = base.join(".test-xdg-config");
        let _ = std::fs::create_dir_all(&xdg_dir);
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", &xdg_dir);
        Self {
            _lock: lock,
            prev_xdg,
            xdg_dir,
        }
    }
}

impl Drop for TestXdgConfigGuard {
    fn drop(&mut self) {
        if let Some(prev) = self.prev_xdg.take() {
            std::env::set_var("XDG_CONFIG_HOME", prev);
        } else {
            std::env::remove_var("XDG_CONFIG_HOME");
        }
        let _ = std::fs::remove_dir_all(&self.xdg_dir);
    }
}

#[test]
fn saved_model_provenance_survives_old_and_new_prefs() {
    let old: TuiPrefs = serde_json::from_str(r#"{"harness":"reasonix","model":"stale"}"#).unwrap();
    assert_eq!(
        old.model_auto, None,
        "older prefs have no provenance marker"
    );
    let auto: TuiPrefs =
        serde_json::from_str(r#"{"harness":"reasonix","model":"m","model_auto":true}"#).unwrap();
    assert_eq!(auto.model_auto, Some(true));
    let picked: TuiPrefs =
        serde_json::from_str(r#"{"harness":"reasonix","model":"m","model_auto":false}"#).unwrap();
    assert_eq!(picked.model_auto, Some(false));
}

#[test]
fn mouse_capture_defaults_on_and_ignores_stale_off_values() {
    let fresh: TuiPrefs = serde_json::from_str("{}").unwrap();
    assert!(
        fresh.mouse_capture_enabled(),
        "touchpad/wheel scrolling must be on by default; \
         a missing prefs key previously disabled mouse capture entirely"
    );

    // Older builds saved an explicit false before capture was on by
    // default. Without the explicit marker that value is stale and must not
    // kill wheel scrolling.
    let stale: TuiPrefs = serde_json::from_str(r#"{"mouse_capture": false}"#).unwrap();
    assert!(stale.mouse_capture_enabled());

    // A real /mouse off still works.
    let disabled: TuiPrefs =
        serde_json::from_str(r#"{"mouse_capture": false, "mouse_capture_explicit": true}"#)
            .unwrap();
    assert!(!disabled.mouse_capture_enabled());

    let enabled: TuiPrefs =
        serde_json::from_str(r#"{"mouse_capture": true, "mouse_capture_explicit": true}"#).unwrap();
    assert!(enabled.mouse_capture_enabled());
}

#[test]
fn reading_mode_survives_streaming_and_live_collapse() {
    // Incoming assistant/tool/system content must not steal the viewport.
    assert!(follows_new_entry(true, false));
    assert!(!follows_new_entry(false, false));
    // The user's own prompt still jumps to the bottom.
    assert!(follows_new_entry(false, true));

    // Scrolled up while content grows: absolute offset is preserved.
    assert_eq!(resolve_transcript_scroll(false, 40, 100, 80), (40, false));
    // At the old bottom while content grows: do not snap to follow mode.
    assert_eq!(resolve_transcript_scroll(false, 80, 100, 80), (80, false));
    // Reached the bottom of unchanged content: re-engage follow.
    assert_eq!(resolve_transcript_scroll(false, 100, 100, 100), (100, true));
    // A long live turn collapsed into a shorter final entry: clamp, but
    // stay in reading mode.
    assert_eq!(resolve_transcript_scroll(false, 100, 60, 100), (60, false));
    // Follow mode always pins to the bottom.
    assert_eq!(resolve_transcript_scroll(true, 0, 60, 100), (60, true));
}

#[test]
fn permission_posture_cycles_and_persists() {
    assert_eq!(
        next_permission(PermissionPosture::Reject),
        PermissionPosture::Ask
    );
    assert_eq!(
        next_permission(PermissionPosture::Ask),
        PermissionPosture::Allow
    );
    assert_eq!(
        next_permission(PermissionPosture::Allow),
        PermissionPosture::Reject
    );

    let prefs: TuiPrefs = serde_json::from_str(r#"{"permission":"allow"}"#).unwrap();
    assert_eq!(
        prefs
            .permission
            .as_deref()
            .and_then(PermissionPosture::parse),
        Some(PermissionPosture::Allow)
    );

    assert_eq!(
        acp_command_args("agy", PermissionPosture::Allow),
        vec!["acp", "--dangerously-skip-permissions"]
    );
    assert_eq!(
        acp_command_args("reasonix", PermissionPosture::Reject),
        vec!["acp", "-permission-mode", "read-only"]
    );
    assert_eq!(
        acp_command_args("reasonix", PermissionPosture::Ask),
        vec!["acp", "-permission-mode", "auto"]
    );
}

#[test]
fn allow_posture_surfaces_ask_questions_but_auto_approves_tools() {
    use morpheus_runtime::AcpPermissionOption;

    let approval = AcpPermissionRequest {
        title: "Run curl?".into(),
        tool_name: Some("bash".into()),
        tool_kind: Some("execute".into()),
        options: vec![AcpPermissionOption {
            option_id: "allow-once".into(),
            name: "Allow once".into(),
            kind: Some("allow_once".into()),
        }],
    };
    let question = AcpPermissionRequest {
        title: "Which site?".into(),
        tool_name: Some("ask".into()),
        tool_kind: Some("other".into()),
        options: vec![AcpPermissionOption {
            option_id: "live".into(),
            name: "Live site".into(),
            kind: Some("allow_once".into()),
        }],
    };

    // YOLO auto-approves tool calls...
    assert!(!permission_needs_operator(
        PermissionPosture::Allow,
        &approval
    ));
    assert_eq!(
        approval.first_allow_answer(),
        AcpPermissionAnswer::Selected("allow-once".into())
    );
    // ...but an `ask` question still belongs to the operator.
    assert!(permission_needs_operator(
        PermissionPosture::Allow,
        &question
    ));

    // Ask surfaces everything; Reject surfaces nothing.
    assert!(permission_needs_operator(PermissionPosture::Ask, &approval));
    assert!(!permission_needs_operator(
        PermissionPosture::Reject,
        &approval
    ));
}

#[test]
fn tree_rows_include_replayed_history_tools_and_branch_previews() {
    let bash = ToolPill {
        call_id: None,
        tool: "bash".into(),
        summary: "cargo test".into(),
        elided: None,
        is_error: false,
        running: false,
        started_at: None,
        duration_ms: Some(12),
    };
    let entries = vec![
        EntryKind::ReplayedUser {
            text: "first question".into(),
            in_handoff: false,
        },
        EntryKind::ReplayedAssistant {
            harness: "reasonix".into(),
            text: "first answer".into(),
            tools: vec![bash.clone()],
            footer: "replayed".into(),
            thought: None,
        },
        EntryKind::System {
            title: "note".into(),
            body: "not a turn".into(),
            tone: SystemTone::Accent,
        },
        EntryKind::User {
            text: "second question".into(),
            expanded: None,
        },
        EntryKind::Assistant {
            harness: "claude".into(),
            text: "second answer".into(),
            tools: vec![],
            footer: "ok".into(),
            thought: None,
        },
        EntryKind::Refusal {
            reason: "lower tier".into(),
            detail: "freehand".into(),
            ledger: None,
            hint: String::new(),
        },
    ];
    let branches = vec![SavedBranch {
        tab: "main-b1".into(),
        entries: vec![EntryKind::User {
            text: "abandoned path".into(),
            expanded: None,
        }],
        archived_turns: 0,
        builtin_history_start: 0,
        builtin_delivered_context: None,
        usage_ledger: SessionUsageLedger::new(),
        context_usage: None,
        last_handoff: None,
        triage: TabTriageMeta::default(),
    }];

    let rows = build_tree_rows_from(&entries, &branches);

    // Replayed user, replayed assistant, its tool, live user, live
    // assistant, refusal, saved branch. System notices are skipped.
    assert_eq!(rows.len(), 7);
    assert!(matches!(
        &rows[0],
        TreeRow::Turn {
            kind: TreeRowKind::User,
            replayed: true,
            ..
        }
    ));
    assert!(matches!(
        &rows[1],
        TreeRow::Turn {
            kind: TreeRowKind::Assistant,
            replayed: true,
            ..
        }
    ));
    match &rows[2] {
        TreeRow::Tool {
            entry_idx,
            tool,
            replayed,
            last,
            ..
        } => {
            assert_eq!(*entry_idx, 1);
            assert_eq!(tool, "bash");
            assert!(*replayed);
            assert!(*last);
        }
        other => panic!("expected tool row, got {other:?}"),
    }
    assert!(matches!(
        &rows[4],
        TreeRow::Turn {
            kind: TreeRowKind::Assistant,
            replayed: false,
            ..
        }
    ));
    assert!(matches!(
        &rows[5],
        TreeRow::Turn {
            kind: TreeRowKind::Refusal,
            ..
        }
    ));
    match &rows[6] {
        TreeRow::Branch {
            tab,
            turns,
            preview,
            ..
        } => {
            assert_eq!(tab, "main-b1");
            assert_eq!(*turns, 1);
            assert_eq!(preview, "abandoned path");
        }
        other => panic!("expected branch row, got {other:?}"),
    }
}

/// The tree is a jump-point index, not just a scrollback: it must open at
/// the newest turn (so `↑` walks backwards through history) and let a
/// remembered phrase — even one buried deep in a long message — pull its
/// turn up to the cursor.
#[test]
fn tree_modal_opens_at_the_bottom_and_fuzzy_finds_jump_points() {
    let long_turn = format!(
        "{}and later, the PENTACHORON_CHECKPOINT marker",
        "rambling context ".repeat(20)
    );
    let bash = ToolPill {
        call_id: None,
        tool: "bash".into(),
        summary: "cargo test --workspace".into(),
        elided: None,
        is_error: false,
        running: false,
        started_at: None,
        duration_ms: Some(9),
    };
    let entries = vec![
        EntryKind::ReplayedUser {
            text: "older question about parsing".into(),
            in_handoff: false,
        },
        EntryKind::ReplayedAssistant {
            harness: "reasonix".into(),
            text: "older answer".into(),
            tools: vec![],
            footer: "replayed".into(),
            thought: None,
        },
        EntryKind::User {
            text: long_turn,
            expanded: None,
        },
        EntryKind::Assistant {
            harness: "claude".into(),
            text: "ran the checks".into(),
            tools: vec![bash],
            footer: "ok".into(),
            thought: None,
        },
    ];
    let branches = vec![SavedBranch {
        tab: "main-b1".into(),
        entries: vec![EntryKind::User {
            text: "abandoned experiment".into(),
            expanded: None,
        }],
        archived_turns: 0,
        builtin_history_start: 0,
        builtin_delivered_context: None,
        usage_ledger: SessionUsageLedger::new(),
        context_usage: None,
        last_handoff: None,
        triage: TabTriageMeta::default(),
    }];
    let rows = build_tree_rows_from(&entries, &branches);

    // Opens on the last row: the modal sits at the bottom of the tree.
    let mut modal = TreeModal::open(&rows, "");
    assert_eq!(modal.selected, rows.len() - 1);
    assert_eq!(modal.query, "");
    assert_eq!(modal.visible(&rows), (0..rows.len()).collect::<Vec<_>>());

    // A phrase past the old 96-char preview still finds its turn, and the
    // typed query re-anchors the cursor on the best match.
    for c in "pentachoron_checkpoint".chars() {
        modal.push_char(&rows, c);
    }
    let visible = modal.visible(&rows);
    assert_eq!(
        visible.len(),
        1,
        "only the long user turn holds that phrase"
    );
    assert!(matches!(
        &rows[visible[0]],
        TreeRow::Turn {
            kind: TreeRowKind::User,
            ..
        }
    ));
    assert_eq!(modal.selected, 0);

    // Tool calls and branch tabs are jump points of their own.
    assert!(filter_tree_rows(&rows, "cargo test")
        .iter()
        .any(|&idx| { matches!(&rows[idx], TreeRow::Tool { tool, .. } if tool == "bash") }));
    assert!(filter_tree_rows(&rows, "main-b1")
        .iter()
        .any(|&idx| matches!(&rows[idx], TreeRow::Branch { .. })));

    // `/tree <phrase>` opens already filtered, with the best match under
    // the cursor.
    let prefilled = TreeModal::open(&rows, "abandoned experiment");
    assert_eq!(
        prefilled
            .visible(&rows)
            .iter()
            .filter(|&&idx| matches!(&rows[idx], TreeRow::Branch { .. }))
            .count(),
        1
    );
    assert_eq!(prefilled.selected, 0);

    // Backspacing back to empty restores the full tree, cursor at the end.
    while !modal.query.is_empty() {
        modal.backspace(&rows);
    }
    assert_eq!(modal.visible(&rows), (0..rows.len()).collect::<Vec<_>>());
    assert_eq!(modal.selected, rows.len() - 1);

    // Nothing matching yields an empty list rather than the whole tree.
    assert!(filter_tree_rows(&rows, "zzzz-no-such-turn").is_empty());
}

#[test]
fn tree_filter_ranks_contiguous_matches_and_keeps_tree_order_without_query() {
    let entries = vec![
        EntryKind::User {
            text: "run cargo now".into(),
            expanded: None,
        },
        EntryKind::User {
            text: "cargo".into(),
            expanded: None,
        },
        EntryKind::User {
            text: "unrelated".into(),
            expanded: None,
        },
    ];
    let rows = build_tree_rows_from(&entries, &[]);

    // "cargo" at the start of the row outranks the same word mid-sentence.
    assert_eq!(filter_tree_rows(&rows, "cargo"), vec![1, 0]);
    // No query: chronological, which is what keeps /tree opening at the
    // bottom instead of on the best match.
    assert_eq!(filter_tree_rows(&rows, "   "), vec![0, 1, 2]);
}

#[test]
fn fuzzy_matches_harness_slash_model_and_multi_token() {
    assert!(fuzzy_score("pi/", "pi/ollama/kimi-k2.6:cloud").is_some());
    assert!(fuzzy_score("pi kimi", "pi/ollama/kimi-k2.6:cloud").is_some());
    assert!(fuzzy_score("opus", "claude/claude-opus-4-6").is_some());
    assert!(fuzzy_score("claude/", "pi/ollama/kimi-k2.6:cloud").is_none());

    let exact_prefix = fuzzy_score("opus", "claude/claude-opus-4-6").unwrap();
    let scattered = fuzzy_score("opus", "opencode/google/user-test").unwrap();
    assert!(exact_prefix > scattered);
    // Subsequence scoring counts adjacent characters and separator bonuses
    // even if the preceding characters occupy several UTF-8 bytes.
    assert_eq!(fuzzy_score("Açz", "alpha-çZero"), Some(62));
    assert_eq!(fuzzy_score("zx", "文Z💬/X"), Some(32));
    assert_eq!(fuzzy_score("zz", "文Z💬/X"), None);
}

#[test]
fn slash_palette_navigation_wraps_and_scrolls_selection_into_view() {
    // Down from the last row wraps to the first; Up from the first wraps
    // to the last.
    assert_eq!(next_slash_selection(0, 3, true), Some(1));
    assert_eq!(next_slash_selection(2, 3, true), Some(0));
    assert_eq!(next_slash_selection(0, 3, false), Some(2));
    assert_eq!(next_slash_selection(1, 3, false), Some(0));
    assert_eq!(next_slash_selection(0, 0, true), None);

    // A 10-row window follows the highlight through longer match sets.
    assert_eq!(slash_window_start(3, 0, 10), 0);
    assert_eq!(slash_window_start(12, 0, 10), 0);
    assert_eq!(slash_window_start(12, 9, 10), 0);
    assert_eq!(slash_window_start(12, 10, 10), 1);
    assert_eq!(slash_window_start(12, 11, 10), 2);
}

#[test]
fn slash_palette_renders_the_highlighted_row_and_navigation_hint() {
    use ratatui::backend::TestBackend;

    let p = TuiPalette::morpheus();
    let matches = vec![
        SlashMatch {
            cmd: "/model".into(),
            desc: "fuzzy-find models".into(),
            harness: None,
        },
        SlashMatch {
            cmd: "/new".into(),
            desc: "start a fresh session".into(),
            harness: None,
        },
    ];
    let backend = TestBackend::new(64, 3);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| {
        let area = f.area();
        draw_slash_hints(f, area, &matches, 0, 1, &p);
    })
    .unwrap();

    let buf = term.backend().buffer();
    let mut screen = String::new();
    for y in 0..3 {
        for x in 0..64 {
            screen.push_str(buf[(x, y)].symbol());
        }
        screen.push('\n');
    }
    assert!(
        screen.contains("▸ /new"),
        "second row must carry the selection cursor:\n{screen}"
    );
    assert!(
        !screen.contains("▸ /model"),
        "unselected rows must not carry the cursor:\n{screen}"
    );
    assert!(
        screen.contains("↑/↓ move · Enter choose · Tab complete"),
        "palette must teach the keyboard controls:\n{screen}"
    );
}

#[test]
fn naked_context_dump_preserves_every_turn_verbatim() {
    let entries = vec![
        EntryKind::System {
            title: "banner".into(),
            body: "ignored".into(),
            tone: SystemTone::Accent,
        },
        EntryKind::User {
            text: "first question".into(),
            expanded: None,
        },
        EntryKind::Assistant {
            harness: "opencode".into(),
            text: "first answer".into(),
            tools: Vec::new(),
            footer: "ok".into(),
            thought: None,
        },
        EntryKind::User {
            text: "second question".into(),
            expanded: None,
        },
    ];
    let (dump, turns) =
        build_full_context_dump_from_entries(&entries, "opencode", "claude").unwrap();
    assert_eq!(turns, 3);
    assert!(dump.contains("from opencode -> claude · 3 turns"));
    assert!(dump.contains("USER:\nfirst question"));
    assert!(dump.contains("ASSISTANT (opencode):\nfirst answer"));
    assert!(dump.contains("USER:\nsecond question"));
    assert!(!dump.contains("ignored"));
}

#[test]
fn native_session_and_cli_session_id_extraction_work() {
    assert_eq!(native_session_harness(&SessionSource::Pi), Some("pi"));
    assert_eq!(
        native_session_harness(&SessionSource::Claude),
        Some("claude")
    );
    assert_eq!(native_session_harness(&SessionSource::Codex), Some("codex"));
    assert_eq!(
        native_session_harness(&SessionSource::Qwen),
        Some("qwen-code")
    );
    assert_eq!(native_session_harness(&SessionSource::Agy), Some("agy"));
    assert_eq!(
        native_session_harness(&SessionSource::Reasonix),
        Some("reasonix")
    );

    assert_eq!(
        extract_cli_session_id(r#"{"type":"system","session_id":"abc-123"}"#).as_deref(),
        Some("abc-123")
    );
    assert_eq!(
        extract_cli_session_id(r#"{"type":"thread.started","thread_id":"thr-9"}"#).as_deref(),
        Some("thr-9")
    );
    assert_eq!(
        extract_cli_session_id(r#"{"type":"step","sessionID":"ses_42"}"#).as_deref(),
        Some("ses_42")
    );
    assert_eq!(extract_cli_session_id("plain text"), None);
}

#[test]
fn absorbed_harness_commands_exclude_morpheus_overlap_and_tag_harness() {
    let harness_cmds = vec![
        ("grill-me".into(), "Interactive Q&A".into()),
        ("compact".into(), "Overlaps with Morpheus".into()),
    ];
    let matches = matching_slash_commands("/gr", "agy", &harness_cmds, &[]);
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].cmd, "/grill-me");
    assert_eq!(matches[0].harness.as_deref(), Some("agy"));

    // Morpheus's own /compact wins; absorbed /compact is filtered out.
    let compact = matching_slash_commands("/compact", "agy", &harness_cmds, &[]);
    assert_eq!(compact.len(), 1);
    assert_eq!(compact[0].harness, None);
}

#[test]
fn morpheus_mcp_command_shadows_every_harness_mcp() {
    for harness in ["claude", "codex", "opencode", "pi"] {
        let matches = matching_slash_commands(
            "/mcp",
            harness,
            &[("mcp".into(), "native MCP command".into())],
            &[],
        );
        assert_eq!(matches.len(), 1, "harness {harness}: {matches:?}");
        assert_eq!(matches[0].cmd, "/mcp");
        assert_eq!(matches[0].harness, None);
    }
}

#[test]
fn custom_commands_join_the_palette_with_a_morpheus_tag() {
    let custom = vec![test_custom_command(
        "audit:deep",
        "Audit deeply.",
        "Deep audit",
    )];
    let matches = matching_slash_commands("/audit", "codex", &[], &custom);
    assert_eq!(matches.len(), 1, "{matches:?}");
    assert_eq!(matches[0].cmd, "/audit:deep");
    assert_eq!(matches[0].desc, "Deep audit");
    assert_eq!(matches[0].harness.as_deref(), Some("morpheus"));

    // A project command shadows a same-named harness command.
    let shadow = vec![test_custom_command("audit", "Mine.", "Project audit")];
    let matches = matching_slash_commands(
        "/audit",
        "codex",
        &[("audit".into(), "Harness audit".into())],
        &shadow,
    );
    assert_eq!(matches.len(), 1, "{matches:?}");
    assert_eq!(matches[0].desc, "Project audit");
    assert_eq!(matches[0].harness.as_deref(), Some("morpheus"));
}

#[test]
fn custom_commands_colliding_with_builtins_are_hidden() {
    for builtin in ["compact", "review", "annotate", "hashlines"] {
        let custom = vec![test_custom_command(builtin, "Mine.", "Project override")];
        let matches = matching_slash_commands(&format!("/{builtin}"), "codex", &[], &custom);
        assert_eq!(matches.len(), 1, "{builtin}: {matches:?}");
        assert_eq!(matches[0].cmd, format!("/{builtin}"));
        assert_eq!(
            matches[0].harness, None,
            "the built-in must win for {builtin}"
        );
    }
}

#[test]
fn custom_commands_colliding_with_builtin_aliases_are_hidden() {
    for alias in [
        "exit",
        "q",
        "config",
        "keys",
        "mem",
        "wt",
        "attach",
        "rename",
        "account",
        "inspector",
        "send",
        "dry",
        "models",
        "harness",
    ] {
        assert!(
            crate::commands::is_builtin_slash_name(alias),
            "{alias} must be a built-in alias"
        );
        let custom = vec![test_custom_command(alias, "Mine.", "Project alias")];
        let matches = matching_slash_commands(&format!("/{alias}"), "codex", &[], &custom);
        assert!(
            !matches
                .iter()
                .any(|m| m.cmd == format!("/{alias}") && m.harness.as_deref() == Some("morpheus")),
            "{alias}: {matches:?}"
        );
    }
    assert!(crate::commands::is_builtin_slash_name("/exit"));
    assert!(crate::commands::is_builtin_slash_name("/?"));
    assert!(!crate::commands::is_builtin_slash_name("project-review"));
}

#[test]
fn custom_command_dispatch_expands_and_sends_as_a_prompt() {
    let dir = std::env::temp_dir().join(format!("morpheus-custom-dispatch-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.dry_run = true;
    state.custom_commands = vec![test_custom_command(
        "audit",
        "Audit $1 carefully with $ARGUMENTS",
        "Audit a path",
    )];

    state.handle_slash("audit src/main.rs");

    assert_eq!(
        state.last_prompt.as_deref(),
        Some("Audit src/main.rs carefully with src/main.rs")
    );
    match state.entries.last() {
        Some(EntryKind::User { text, .. }) => assert_eq!(text, "/audit src/main.rs"),
        other => panic!("expected the user-visible /audit display, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tui_slash_bodied_custom_command_expands_once() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-single-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.dry_run = true;
    state.custom_commands = vec![
        test_custom_command("outer", "/review $1", "Outer"),
        test_custom_command("review", "REVIEWED: $1", "Review"),
    ];

    state.handle_slash("outer src/lib.rs");

    assert_eq!(
        state.last_prompt.as_deref(),
        Some("/review src/lib.rs"),
        "the TUI expands once and leaves the inner slash text alone"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn custom_command_expansion_error_is_visible_and_sends_nothing() {
    let dir = std::env::temp_dir().join(format!("morpheus-custom-error-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.custom_commands = vec![test_custom_command("bad", "@missing.txt", "Broken")];

    state.handle_slash("bad");

    assert!(state.last_prompt.is_none(), "nothing must be dispatched");
    assert!(
        !state.is_busy(),
        "no worker may start on an expansion error"
    );
    match state.entries.last() {
        Some(EntryKind::System { title, body, tone }) => {
            assert_eq!(title, "command");
            assert!(body.contains("cannot read"), "{body}");
            assert!(matches!(tone, SystemTone::Error));
        }
        other => panic!("expected a visible error entry, got {other:?}"),
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn test_custom_command(
    name: &str,
    body: &str,
    description: &str,
) -> morpheus_runtime::CustomCommand {
    morpheus_runtime::CustomCommand {
        name: name.into(),
        description: description.into(),
        argument_hint: None,
        body: body.into(),
        source: std::path::PathBuf::from("test.md"),
        workspace_scoped: true,
    }
}

#[test]
fn failure_classifier_detects_auth_and_quota_cleanly() {
    assert_eq!(
        classify_harness_failure("Error 401: Unauthorized - not logged in", true),
        Some(HarnessFailure::Auth)
    );
    assert_eq!(
        classify_harness_failure("RESOURCE_EXHAUSTED: quota exceeded for model", false),
        Some(HarnessFailure::Quota)
    );
    assert_eq!(
        classify_harness_failure("You've hit your usage limit for now.", false),
        Some(HarnessFailure::Quota)
    );
    assert_eq!(
        classify_harness_failure("Here is your refactored Rust function.", false),
        None
    );
    assert_eq!(
        classify_harness_failure("unknown model \"deepseek-v4-flash\"", true),
        Some(HarnessFailure::Model)
    );
    assert_eq!(
        classify_harness_failure("model_not_found: requested model is unavailable", false),
        Some(HarnessFailure::Model)
    );
    // A quota message that happens to name a model stays a quota failure.
    assert_eq!(
        classify_harness_failure("rate limit reached for model gpt-x", false),
        Some(HarnessFailure::Quota)
    );

    for harness in ["agy", "claude", "codex", "opencode", "pi", "reasonix"] {
        let quota_hint = format_harness_failure_hint(harness, None, HarnessFailure::Quota);
        let auth_hint = format_harness_failure_hint(harness, None, HarnessFailure::Auth);
        let model_hint = format_harness_failure_hint(harness, None, HarnessFailure::Model);
        assert!(
            quota_hint.contains(&format!("/login {harness}")),
            "quota hint for {harness} must mention /login {harness}: {quota_hint}"
        );
        assert!(
            auth_hint.contains(&format!("/login {harness}")),
            "auth hint for {harness} must mention /login {harness}: {auth_hint}"
        );
        assert!(
            model_hint.contains("Ctrl+P") && model_hint.contains(harness),
            "model hint for {harness} must point at the picker: {model_hint}"
        );
    }
    let morpheus_hint = format_harness_failure_hint("morpheus", None, HarnessFailure::Quota);
    assert!(
        !morpheus_hint.contains("/login morpheus"),
        "API-key-only morpheus should not suggest /login morpheus: {morpheus_hint}"
    );
}

#[test]
fn pasted_image_paths_and_clipboard_persistence_work() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-img-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload";
    let shot = dir.join("my screenshot.png");
    let second = dir.join("diagram.webp");
    let txt = dir.join("notes.txt");
    std::fs::write(&shot, png_bytes).unwrap();
    std::fs::write(&second, b"RIFF\x00\x00\x00\x00WEBPdata").unwrap();
    std::fs::write(&txt, b"hello").unwrap();

    // Quoted, file:// URI with %20, escaped spaces, and multi-line paste all resolve.
    let quoted = format!("'{}'", shot.display());
    assert_eq!(
        extract_pasted_image_paths(&quoted, &dir),
        Some(vec![shot.clone()])
    );
    let uri = format!("file://{}", shot.display().to_string().replace(' ', "%20"));
    assert_eq!(
        extract_pasted_image_paths(&uri, &dir),
        Some(vec![shot.clone()])
    );
    let multi = format!("{}\n{}", shot.display(), second.display());
    assert_eq!(
        extract_pasted_image_paths(&multi, &dir),
        Some(vec![shot.clone(), second.clone()])
    );
    // Non-image files are ignored so normal text/path pasting is untouched.
    assert_eq!(
        extract_pasted_image_paths(&txt.display().to_string(), &dir),
        None
    );

    // Clipboard persistence deduplicates by SHA-256 and formats refs cleanly.
    let saved1 = persist_clipboard_image(&dir, "image/png", png_bytes).unwrap();
    let saved2 = persist_clipboard_image(&dir, "image/png", png_bytes).unwrap();
    assert_eq!(saved1, saved2);
    assert_eq!(std::fs::read(&saved1).unwrap(), png_bytes);

    let attached = AttachedImage {
        tag: "[image #1 · png · 24 B]".into(),
        path: saved1.clone(),
        media_type: "image/png".into(),
        base64_data: encode_base64(png_bytes),
        bytes: png_bytes.len(),
    };
    let refs = append_image_file_refs("what is broken here?", &[attached]);
    assert!(refs.contains("what is broken here?"));
    assert!(refs.contains(&format!("[Attached image: {}]", saved1.display())));
    assert_eq!(format_image_bytes(512), "512 B");
    assert_eq!(format_image_bytes(2048), "2.0 KB");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bounded_live_tool_window_and_post_turn_folding_work() {
    let mk = |tool: &str, running: bool, is_error: bool, ms: Option<u64>| ToolPill {
        call_id: None,
        tool: tool.into(),
        summary: "arg".into(),
        elided: None,
        is_error,
        running,
        started_at: None,
        duration_ms: ms,
    };
    let tools = vec![
        mk("read", false, false, Some(120)),
        mk("read", false, true, Some(200)),
        mk("edit", false, false, Some(300)),
        mk("bash", false, false, Some(1400)),
        mk("read", false, false, Some(80)),
        mk("bash", true, false, None),
    ];
    let (hidden, visible) = select_live_tools(&tools, 3);
    // Active running tool, recent trailing tools, AND the earlier error all stay visible.
    assert!(visible.iter().any(|t| t.running));
    assert!(visible.iter().any(|t| t.is_error));
    assert_eq!(hidden.len() + visible.len(), tools.len());
    assert_eq!(
        summarize_tool_counts(&tools.iter().collect::<Vec<_>>()),
        "read×3, edit, bash×2"
    );

    // Width clamping collapses multi-line summaries into one bounded line.
    assert_eq!(
        truncate_single_line("line1\n  line2   line3", 12),
        "line1 line2…"
    );
    assert_eq!(format_duration_ms(450), "450ms");
    assert_eq!(format_duration_ms(2400), "2.4s");
    assert_eq!(format_duration_ms(65_000), "1m05s");

    // Finished entry folds >2 tools into 1 summary line + errored tools, and expands on Ctrl+O.
    let p = TuiPalette::morpheus();
    let entry = EntryKind::Assistant {
        harness: "agy".into(),
        text: "Done.".into(),
        tools: tools.clone(),
        footer: "ok".into(),
        thought: None,
    };
    let mut folded = Vec::new();
    render_entry(&mut folded, &entry, &p, false, HistoryViewMode::Full, 100);
    let mut expanded = Vec::new();
    render_entry(&mut expanded, &entry, &p, true, HistoryViewMode::Full, 100);
    assert!(folded.len() < expanded.len());
}

#[test]
fn thinking_is_collapsed_by_default_and_expands_with_details() {
    let p = TuiPalette::morpheus();
    let entry = EntryKind::Assistant {
        harness: "reasonix".into(),
        text: "Done.".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: Some("checked the parser\nfound the edge case".into()),
    };

    let render_text = |expanded: bool| {
        let mut lines = Vec::new();
        render_entry(&mut lines, &entry, &p, expanded, HistoryViewMode::Full, 100);
        let text: String = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.as_ref())
            .collect::<Vec<_>>()
            .join("\n");
        (lines.len(), text)
    };

    let (folded_rows, folded) = render_text(false);
    assert!(folded.contains("thinking"), "header must always be visible");
    assert!(
        !folded.contains("found the edge case"),
        "collapsed thinking must not take page space"
    );

    let (expanded_rows, expanded) = render_text(true);
    assert!(expanded.contains("found the edge case"));
    assert!(expanded_rows > folded_rows);
}

#[test]
fn a_finished_turn_keeps_its_reasoning_after_the_live_buffers_reset() {
    let dir = std::env::temp_dir().join(format!("morpheus-thought-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
    let mut state =
        TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();

    state.turn_thought.push_str("step one: read the parser");
    state.turn_thought.push_str("\nstep two: fix the edge case");
    let thought = state.take_turn_thought();
    assert!(thought.as_deref().unwrap().contains("fix the edge case"));
    assert!(
        state.turn_thought.is_empty(),
        "taking the reasoning must clear the buffer"
    );
    assert!(state.take_turn_thought().is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn composer_layout_has_zero_boundary_jitter_and_accurate_vertical_navigation() {
    // Exact boundary (len == width): stays on row 0 with cursor at col == width
    // (strictly inside avail_w = width + 1), never creating a phantom row.
    let exact = "abcdefghij";
    let lines = layout_input(exact, 10);
    assert_eq!(lines.len(), 1);
    assert_eq!(cursor_to_visual(&lines, exact, exact.len()), (0, 10));

    // One char past boundary: wraps onto row 1 smoothly.
    let over = "abcdefghijk";
    let lines_over = layout_input(over, 10);
    assert_eq!(lines_over.len(), 2);
    assert_eq!(cursor_to_visual(&lines_over, over, over.len()), (1, 1));

    // Word-boundary wrapping keeps words intact instead of mid-word chopping.
    let phrase = "hello world again";
    let wrapped = layout_input(phrase, 8);
    assert_eq!(wrapped[0].text, "hello ");
    assert_eq!(wrapped[1].text, "world ");
    assert_eq!(wrapped[2].text, "again");

    // Every byte boundary maps strictly inside `0..wrapped.len()`.
    for (byte_idx, _) in phrase.char_indices() {
        let (r, c) = cursor_to_visual(&wrapped, phrase, byte_idx);
        assert!(r < wrapped.len());
        assert!(c <= 8);
    }
    let (end_r, end_c) = cursor_to_visual(&wrapped, phrase, phrase.len());
    assert_eq!((end_r, end_c), (2, 5));

    // Moving up from row 2 col 3 lands on row 1 col 3 ("wor|ld ").
    let up_byte = visual_to_cursor(&wrapped, phrase, 1, 3);
    assert_eq!(&phrase[up_byte..up_byte + 2], "ld");
    assert_eq!(cursor_to_visual(&wrapped, phrase, up_byte), (1, 3));

    // Moving up to row 0 with a large desired column stays on row 0 (never spills to row 1).
    let clamp_byte = visual_to_cursor(&wrapped, phrase, 0, 50);
    let (r0, _) = cursor_to_visual(&wrapped, phrase, clamp_byte);
    assert_eq!(r0, 0);

    // Hard newlines and multi-byte UTF-8 stay invariant-safe.
    let multi = "first line\nsecond 🚀 line\n";
    let mlines = layout_input(multi, 12);
    assert!(mlines.len() >= 3);
    let (mr, mc) = cursor_to_visual(&mlines, multi, multi.len());
    assert_eq!((mr, mc), (mlines.len() - 1, 0));

    // Exact-width word followed by a space absorbs the wrap-boundary space so
    // the wrapped line starts flush at column 0 (never with a stray leading space).
    let boundary = "hello just writing";
    let b_lines = layout_input(boundary, 10);
    assert_eq!(b_lines.len(), 2);
    assert_eq!(b_lines[0].text, "hello just");
    assert_eq!(b_lines[1].text, "writing");
    assert_eq!(cursor_to_visual(&b_lines, boundary, 10), (0, 10));
    assert_eq!(cursor_to_visual(&b_lines, boundary, 11), (1, 0));
    assert_eq!(cursor_to_visual(&b_lines, boundary, boundary.len()), (1, 7));
    for (byte_idx, _) in boundary.char_indices() {
        let (r, c) = cursor_to_visual(&b_lines, boundary, byte_idx);
        assert!(r < b_lines.len());
        assert!(c <= 10);
    }
    assert_eq!(visual_to_cursor(&b_lines, boundary, 0, 50), 10);
    assert_eq!(visual_to_cursor(&b_lines, boundary, 1, 0), 11);

    // Typing a trailing space right at the wrap boundary moves the cursor to
    // column 0 of the next line cleanly without inserting a leading space.
    let trailing_sp = "hello just ";
    let ts_lines = layout_input(trailing_sp, 10);
    assert_eq!(ts_lines.len(), 2);
    assert_eq!(ts_lines[0].text, "hello just");
    assert_eq!(ts_lines[1].text, "");
    assert_eq!(cursor_to_visual(&ts_lines, trailing_sp, 10), (0, 10));
    assert_eq!(cursor_to_visual(&ts_lines, trailing_sp, 11), (1, 0));

    // Transcript wrapped_line_count accounts for word boundaries (not naive div_ceil).
    let chat_lines = vec![Line::from("aaaa bbbb ccccc")];
    assert_eq!(wrapped_line_count(&chat_lines, 8), 3);
}

#[test]
fn replayed_turns_render_natively_and_carry_into_explicit_context_dumps() {
    let p = TuiPalette::morpheus();
    let tools = vec![
        ToolPill {
            call_id: None,
            tool: "Read".into(),
            summary: "morpheus-cli/src/tui.rs".into(),
            elided: None,
            is_error: false,
            running: false,
            started_at: None,
            duration_ms: Some(45),
        },
        ToolPill {
            call_id: None,
            tool: "Bash".into(),
            summary: "cargo test".into(),
            elided: None,
            is_error: true,
            running: false,
            started_at: None,
            duration_ms: Some(1200),
        },
        ToolPill {
            call_id: None,
            tool: "Edit".into(),
            summary: "morpheus-runtime/src/sessions.rs".into(),
            elided: None,
            is_error: false,
            running: false,
            started_at: None,
            duration_ms: Some(90),
        },
    ];
    let entries = vec![
        EntryKind::ReplayedUser {
            text: "Prior question".into(),
            in_handoff: true,
        },
        EntryKind::ReplayedAssistant {
            harness: "claude".into(),
            text: "Prior **answer**".into(),
            tools,
            footer: "claude-opus-5-5 · 3 tools".into(),
            thought: None,
        },
        EntryKind::ContextBoundary {
            session_label: "claude/abc123".into(),
            turns: 2,
            tools: 3,
            source_bytes: 64_000,
            mode_label: "sealed handoff".into(),
            target_label: "codex (cli) · gpt-5".into(),
            wire_summary: "sealed handoff sha256:deadbeef · 120 chars wire".into(),
            packet_hash: Some("deadbeef".into()),
            mark_state: Some("Pending".into()),
            handle_count: 1,
            wire_payload_chars: 120,
            handoff_verbatim: Some("Prior question".into()),
            file_path: "/tmp/claude-abc123.jsonl".into(),
            is_native: false,
            delivered: false,
        },
    ];

    let flatten = |lines: &[Line<'static>]| -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    // Full conversation view renders user, assistant markdown, folded tools + error pill,
    // metadata footer, and the sleek context boundary seam.
    let mut full_folded = Vec::new();
    for e in &entries {
        render_entry(&mut full_folded, e, &p, false, HistoryViewMode::Full, 100);
    }
    let flat_full = flatten(&full_folded);
    assert!(flat_full.contains("Prior question"));
    assert!(flat_full.contains("◈"));
    assert!(flat_full.contains("Prior answer"));
    assert!(flat_full.contains("3 tools"));
    assert!(flat_full.contains("Bash"));
    assert!(flat_full.contains("resumed claude/abc123"));
    assert!(flat_full.contains("Ctrl+T"));

    // Expanding tools (Ctrl+O) expands replayed tool pills too.
    let mut full_expanded = Vec::new();
    for e in &entries {
        render_entry(&mut full_expanded, e, &p, true, HistoryViewMode::Full, 100);
    }
    assert!(full_expanded.len() > full_folded.len());
    assert!(flatten(&full_expanded).contains("morpheus-runtime/src/sessions.rs"));

    // Agent Context view hides replayed turns completely (0 lines each) and
    // expands the boundary into the exact wire context card.
    let mut agent_lines = Vec::new();
    for (idx, e) in entries.iter().enumerate() {
        let mut per_entry = Vec::new();
        render_entry(
            &mut per_entry,
            e,
            &p,
            false,
            HistoryViewMode::AgentContext,
            100,
        );
        if idx < 2 {
            assert!(
                per_entry.is_empty(),
                "replayed turns hidden in AgentContext view"
            );
        }
        agent_lines.extend(per_entry);
    }
    let flat_agent = flatten(&agent_lines);
    assert!(flat_agent.contains("AGENT WIRE CONTEXT"));
    assert!(flat_agent.contains("sha256:deadbeef"));
    assert!(flat_agent.contains("Prior question"));
    assert!(!flat_agent.contains("Prior answer"));

    // Explicit context dumps (naked switch, branch, /compact) now carry the
    // replayed turns; ordinary prompts still do not.
    let (dump, _turns) = build_full_context_dump_from_entries(&entries, "agy", "claude")
        .expect("replayed turns carry into explicit context dumps");
    assert!(dump.contains("Prior question"));
    assert!(dump.contains("Prior **answer**"));
    let (compact, turns, _) =
        build_compacted_context(&entries, "agy", "").expect("replayed turns are compactable");
    assert!(turns >= 2);
    assert!(compact.contains("Prior question"));
}

#[test]
fn wrapped_line_count_matches_ratatui_paragraph_including_long_urls() {
    let cases = [
        ("", 10),
        ("short", 10),
        ("abcdefghij", 10),
        ("abcdefghijk", 10),
        ("hello world again", 8),
        ("hello world", 5),
        ("aaaa bbbb ccccc", 8),
        (
            "  - Terminal mouse capture ([tui.rs](file:///home/user/Documents/morpheus/morpheus-cli/src/tui.rs#L446-L468), [tui.rs](file:///home/user/Documents/morpheus/morpheus-cli/src/tui.rs#L7485-L7535)): enabled EnableMouseCapture on TUI entry.",
            80,
        ),
        ("emoji 🚀 wrap boundary test", 11),
    ];
    for (text, width) in cases {
        let single = vec![Line::from(text)];
        let expected = Paragraph::new(single.clone())
            .wrap(Wrap { trim: false })
            .line_count(width as u16);
        assert_eq!(
            wrapped_line_count(&single, width as u16),
            expected,
            "mismatch for {text:?} at width {width}"
        );
        let mid = text
            .char_indices()
            .nth(text.chars().count() / 2)
            .map(|(i, _)| i)
            .unwrap_or(0);
        let split = vec![Line::from(vec![
            Span::raw(&text[..mid]),
            Span::raw(&text[mid..]),
        ])];
        let expected_split = Paragraph::new(split.clone())
            .wrap(Wrap { trim: false })
            .line_count(width as u16);
        assert_eq!(
            wrapped_line_count(&split, width as u16),
            expected_split,
            "multi-span mismatch for {text:?} at width {width}"
        );
    }
}

#[test]
fn extract_cli_live_events_handles_claude_stream_events_and_pi_thoughts() {
    let claude_think = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"planning"}}}"#;
    let evs = extract_cli_live_events(claude_think);
    assert!(matches!(evs.as_slice(), [WorkerMsg::ThoughtChunk(t)] if t == "planning"));

    let claude_tool = r#"{"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"tool_use","name":"Read"}}}"#;
    let evs = extract_cli_live_events(claude_tool);
    assert!(matches!(evs.as_slice(), [WorkerMsg::ToolStart { tool, .. }] if tool == "Read"));

    let pi_think = r#"{"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","delta":"checking"}}"#;
    let evs = extract_cli_live_events(pi_think);
    assert!(matches!(evs.as_slice(), [WorkerMsg::ThoughtChunk(t)] if t == "checking"));
}

#[test]
fn wrap_thought_tail_shows_newest_streaming_words_not_frozen_prefix() {
    let long_paragraph = "Initial setup text that should scroll away once newer reasoning tokens arrive at the live streaming tail of the paragraph right now.";
    let lines = wrap_thought_tail(long_paragraph, 28, 3);
    assert_eq!(lines.len(), 3);
    let joined = lines.join(" ");
    assert!(
        joined.contains("right now."),
        "must show the live streaming tail, got: {joined:?}"
    );
    assert!(
        !joined.contains("Initial setup"),
        "must scroll past frozen prefix, got: {joined:?}"
    );

    // Activity wave cycles cleanly across all frames.
    let frames: Vec<&str> = (0..8).map(render_activity_wave).collect();
    assert_eq!(frames.len(), 8);
    assert_ne!(frames[0], frames[4]);
}

#[test]
fn transcript_bottom_message_and_footer_are_never_hidden_behind_composer() {
    use ratatui::backend::TestBackend;

    let p = TuiPalette::morpheus();
    // Build a long transcript with multi-line URLs, bullets, and a brand-new user message
    // at the bottom, then render into a small 80x16 viewport.
    let entries = vec![
        EntryKind::Assistant {
            harness: "agy".into(),
            text: concat!(
                "- Terminal mouse capture ([tui.rs](file:///home/user/Documents/morpheus/morpheus-cli/src/tui.rs#L446-L468), ",
                "[tui.rs](file:///home/user/Documents/morpheus/morpheus-cli/src/tui.rs#L7485-L7535)): enabled EnableMouseCapture on TUI entry.\n",
                "- Smooth coalesced scrolling ([tui.rs](file:///home/user/Documents/morpheus/morpheus-cli/src/tui.rs#L4677-L4752)): added handle_mouse.\n",
                "  - Main transcript scrolls 3 lines per wheel tick and re-engages auto_scroll at bottom.\n",
                "  - Also scrolls selection in floating modals (/resume, /model, /tree, /settings).\n",
                "  - Ignores pointer movement events so hovering causes zero unnecessary redraws.\n\n",
                "Verified with cargo test --workspace (169/169 passing, zero warnings)."
            ).into(),
            tools: Vec::new(),
            footer: "ok · warm acp · 2.1s".into(),
            thought: None,
        },
        EntryKind::User {
            text: "MY_BRAND_NEW_SENT_MESSAGE".into(),
            expanded: None,
        },
    ];

    let mut rendered_entries = Vec::new();
    let mut heights = Vec::new();
    let width: u16 = 76;
    let viewport_h: u16 = 12;
    let mut history_rows = 0usize;
    for e in &entries {
        let mut r = Vec::new();
        render_entry(&mut r, e, &p, false, HistoryViewMode::Full, 100);
        let h = wrapped_line_count(&r, width).saturating_add(1);
        history_rows += h;
        heights.push((width, h));
        rendered_entries.push(r);
    }

    let live_lines = vec![Line::from("●•··· thinking  0.1s")];
    let live_rows = wrapped_line_count(&live_lines, width);
    let total_lines = history_rows + live_rows;
    assert!(total_lines > viewport_h as usize);

    let max_scroll = total_lines.saturating_sub(viewport_h as usize);
    let view_start = max_scroll;
    let view_end = view_start + viewport_h as usize;

    let mut lines = Vec::new();
    let mut row_cursor = 0usize;
    let mut started = false;
    for (rendered, &(_, entry_h)) in rendered_entries.iter().zip(heights.iter()) {
        let entry_end = row_cursor + entry_h;
        if !started && entry_end <= view_start {
            row_cursor = entry_end;
            continue;
        }
        if row_cursor >= view_end {
            break;
        }
        started = true;
        lines.extend(rendered.iter().cloned());
        lines.push(Line::default());
        row_cursor = entry_end;
    }
    if history_rows < view_end {
        lines.extend(live_lines);
    }

    let para = Paragraph::new(lines).wrap(Wrap { trim: false });
    let local_scroll = para.line_count(width).saturating_sub(viewport_h as usize) as u16;

    let backend = TestBackend::new(width, viewport_h);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|frame| {
        let area = frame.area();
        frame.render_widget(para.scroll((local_scroll, 0)), area);
    })
    .unwrap();

    let buf = term.backend().buffer();
    let mut screen = String::new();
    for y in 0..viewport_h {
        for x in 0..width {
            screen.push_str(buf[(x, y)].symbol());
        }
        screen.push('\n');
    }
    assert!(
        screen.contains("ok · warm acp · 2.1s"),
        "assistant footer must be visible, screen:\n{screen}"
    );
    assert!(
        screen.contains("MY_BRAND_NEW_SENT_MESSAGE"),
        "just-sent user message must be visible, screen:\n{screen}"
    );
    assert!(
        screen.contains("thinking  0.1s"),
        "live status row must be visible at bottom, screen:\n{screen}"
    );
}

#[test]
fn title_page_scrolls_away_with_the_conversation_instead_of_pinning() {
    use ratatui::backend::TestBackend;

    let p = TuiPalette::morpheus();
    let width: u16 = 76;
    let viewport_h: usize = 12;

    let hero = welcome_lines("free", 1.25, width, 60, &p);
    let hero_rows = wrapped_line_count(&hero, width);
    assert!(
        hero_rows > viewport_h,
        "the title page should own the initial viewport"
    );

    let mut rendered_entries = Vec::new();
    let mut heights = Vec::new();
    let mut history_rows = 0usize;
    for i in 0..4 {
        let mut rendered = Vec::new();
        render_entry(
            &mut rendered,
            &EntryKind::User {
                text: format!("message number {i}"),
                expanded: None,
            },
            &p,
            false,
            HistoryViewMode::Full,
            100,
        );
        let h = wrapped_line_count(&rendered, width).saturating_add(1);
        history_rows += h;
        heights.push((width, h));
        rendered_entries.push(rendered);
    }

    let total_lines = hero_rows + history_rows;
    let max_scroll = total_lines.saturating_sub(viewport_h);

    let render = |view_start: usize| -> String {
        let (lines, skipped_rows) = compose_transcript_view(
            &hero,
            hero_rows,
            &rendered_entries,
            &heights,
            history_rows,
            Vec::new(),
            view_start,
            viewport_h,
        );
        let para = Paragraph::new(lines).wrap(Wrap { trim: false });
        let local_scroll = view_start.saturating_sub(skipped_rows) as u16;
        let backend = TestBackend::new(width, viewport_h as u16);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            let area = f.area();
            f.render_widget(para.scroll((local_scroll, 0)), area);
        })
        .unwrap();

        let buf = term.backend().buffer();
        let mut screen = String::new();
        for y in 0..viewport_h as u16 {
            for x in 0..width {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        screen
    };

    let has_braille = |s: &str| s.chars().any(|c| ('\u{2800}'..='\u{28ff}').contains(&c));

    let top = render(0);
    assert!(
        has_braille(&top),
        "pentachoron must be visible at the top of the scrollback:\n{top}"
    );

    let bottom = render(max_scroll);
    assert!(
        !has_braille(&bottom),
        "the title page must scroll away instead of pinning over the conversation:\n{bottom}"
    );
    assert!(
        bottom.contains("message number 3"),
        "latest turn must be visible at the bottom:\n{bottom}"
    );
}

#[test]
fn pentachoron_row_budget_matches_emblem_and_off_frame_cull() {
    let p = TuiPalette::morpheus();
    let width: u16 = 76;
    for height in [14u16, 20, 30, 40, 60] {
        let emblem = render_3d_morpheus_emblem(1.25, width, height, &p);
        assert_eq!(
            emblem.len(),
            welcome_emblem_rows(height),
            "emblem row budget must match the rendered braille block at height {height}"
        );
    }

    // Once the title page is scrolled fully above the fold, draw_transcript
    // passes an empty hero slice: the row budget still culls its space, but
    // no pentachoron lines are built or drawn.
    let hero_rows = welcome_block_rows("free", width, 40, &p);
    let emblem_rows = welcome_emblem_rows(40);
    assert!(emblem_rows < hero_rows);

    let mut rendered = Vec::new();
    render_entry(
        &mut rendered,
        &EntryKind::User {
            text: "below the fold".into(),
            expanded: None,
        },
        &p,
        false,
        HistoryViewMode::Full,
        100,
    );
    let entry_h = wrapped_line_count(&rendered, width).saturating_add(1);
    let (lines, skipped_rows) = compose_transcript_view(
        &[],
        hero_rows,
        std::slice::from_ref(&rendered),
        &[(width, entry_h)],
        entry_h,
        Vec::new(),
        hero_rows,
        12,
    );
    assert_eq!(
        skipped_rows, hero_rows,
        "the title page rows must still be skipped while culled"
    );
    let has_braille = |s: &str| s.chars().any(|c| ('\u{2800}'..='\u{28ff}').contains(&c));
    assert!(
        !lines.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| has_braille(span.content.as_ref()))
        }),
        "an off-frame title page must not render any pentachoron rows"
    );
    assert!(
        lines.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.content.contains("below the fold"))
        }),
        "the transcript must still render below the culled title page"
    );
}

#[test]
fn pentachoron_projection_skipped_while_wordmark_tail_stays_in_frame() {
    let p = TuiPalette::morpheus();
    let width: u16 = 76;
    let height: u16 = 40;
    let emblem_rows = welcome_emblem_rows(height);
    let hero_rows = welcome_block_rows("free", width, height, &p);
    assert!(emblem_rows < hero_rows, "the tail lives below the emblem");

    let full = welcome_lines("free", 1.25, width, height, &p);
    let culled = welcome_lines_culled("free", 1.25, width, height, &p, false);
    let mut full_page = full.clone();
    full_page.push(Line::default());
    let mut culled_page = culled.clone();
    culled_page.push(Line::default());

    // Same geometry, so scroll offsets do not shift when the emblem is
    // skipped...
    assert_eq!(full.len(), culled.len());
    assert_eq!(
        wrapped_line_count(&full_page, width),
        hero_rows,
        "the cached title-page height must match the projected page"
    );
    assert_eq!(
        wrapped_line_count(&culled_page, width),
        hero_rows,
        "the culled placeholder rows must preserve the scroll height"
    );

    let has_braille = |lines: &[Line<'static>]| {
        lines.iter().any(|line| {
            line.spans.iter().any(|span| {
                span.content
                    .chars()
                    .any(|c| ('\u{2800}'..='\u{28ff}').contains(&c))
            })
        })
    };
    assert!(has_braille(&full), "the emblem is in frame at scroll 0");
    assert!(
        !has_braille(&culled),
        "scrolling the emblem above the fold must skip the 4D projection"
    );
    assert!(
        culled.iter().any(|line| line
            .spans
            .iter()
            .any(|span| span.content.contains("Absorbed from your machine"))),
        "the absorption receipt tail must survive while the emblem is culled"
    );
    assert!(
        culled
            .iter()
            .any(|line| line.spans.iter().any(|span| span.content.contains("█▄ ▄█"))),
        "the wordmark must survive while the emblem is culled"
    );
}

#[test]
fn resume_and_model_picker_cursors_edit_and_click_accurately() {
    let mut rp = ResumePicker::open("hello world".into());
    assert_eq!(rp.cursor, 11);
    rp.move_left();
    rp.move_left();
    rp.insert_char('X');
    assert_eq!(rp.query, "hello worXld");
    rp.move_home();
    rp.insert_str("pi/ ");
    assert_eq!(rp.query, "pi/ hello worXld");
    rp.set_cursor_col(4);
    rp.delete_forward();
    assert_eq!(rp.query, "pi/ ello worXld");
    rp.move_end();
    rp.delete_word_back();
    assert_eq!(rp.query, "pi/ ello ");
    rp.kill_to_start();
    assert_eq!(rp.query, "");
    assert_eq!(rp.cursor, 0);

    let mut mp = ModelPicker {
        all: Vec::new(),
        harnesses: vec!["agy".into(), "claude".into()],
        harness_filter: None,
        query: "gemini".into(),
        cursor: 6,
        selected: 0,
        target_slot: None,
        filter_cache: std::cell::RefCell::new(None),
    };
    mp.set_cursor_col(3);
    mp.insert_char('-');
    assert_eq!(mp.query, "gem-ini");
    mp.backspace();
    assert_eq!(mp.query, "gemini");
}

fn model_choice(
    harness: &str,
    id: &str,
    display_name: Option<&str>,
    available: bool,
) -> ModelChoice {
    ModelChoice {
        harness: harness.into(),
        adapter_tier: AdapterTier::WireOverlay,
        model_id: id.into(),
        provider: None,
        tier: ModelTier::Frontier,
        source: "test".into(),
        display_name: display_name.map(str::to_string),
        available,
        note: (!available).then(|| "needs TEST_API_KEY".into()),
        base_url: None,
        api_key_env: None,
        is_default: false,
    }
}

#[test]
fn model_picker_orders_usable_models_first_and_searches_display_names() {
    let mut picker = ModelPicker {
        all: vec![
            model_choice("morpheus", "no-key", Some("No Key"), false),
            model_choice("claude", "claude-opus-5-5", Some("Opus 5.5"), true),
        ],
        harnesses: vec!["morpheus".into(), "claude".into()],
        harness_filter: None,
        query: String::new(),
        cursor: 0,
        selected: 0,
        target_slot: None,
        filter_cache: std::cell::RefCell::new(None),
    };
    let ordered = picker.filtered();
    assert_eq!(ordered[0].model_id, "claude-opus-5-5");
    assert_eq!(ordered[1].model_id, "no-key");

    picker.query = "5.5".into();
    let searched = picker.filtered();
    assert!(searched
        .iter()
        .any(|choice| choice.model_id == "claude-opus-5-5"));
}

#[test]
fn live_catalog_reconciliation_keeps_listed_models_and_adopts_the_default() {
    let mut resolved = model_choice("reasonix", "deepseek-flash/deepseek-flash", None, true);
    resolved.is_default = true;
    let other = model_choice("reasonix", "deepseek-flash/other", None, true);
    let choices = vec![other, resolved];

    // A listed model is never replaced.
    assert!(compatible_model_choice(&choices, "deepseek-flash/deepseek-flash").is_none());
    // A stale, auto-selected model becomes the harness default.
    let replacement =
        compatible_model_choice(&choices, "deepseek-flash/deepseek-v4-flash").unwrap();
    assert_eq!(replacement.model_id, "deepseek-flash/deepseek-flash");
    // No usable catalog entry means no guess.
    assert!(compatible_model_choice(&[], "stale").is_none());
    // A default that is not usable is skipped in favor of a usable entry.
    let mut unavailable = model_choice("reasonix", "no-key", None, false);
    unavailable.is_default = true;
    let usable = model_choice("reasonix", "usable", None, true);
    let choices = vec![unavailable, usable];
    assert_eq!(
        compatible_model_choice(&choices, "stale").unwrap().model_id,
        "usable"
    );
}

#[test]
fn priority_catalog_replaces_only_that_harness() {
    let mut current = (
        vec![
            model_choice("reasonix", "stale", None, true),
            model_choice("claude", "claude-opus-5-5", None, true),
        ],
        vec!["reasonix".to_string(), "claude".to_string()],
    );
    let replacement = (
        vec![model_choice("reasonix", "resolved", None, true)],
        vec!["reasonix".to_string()],
    );
    replace_harness_models(&mut current, replacement, "reasonix");
    let ids: Vec<&str> = current.0.iter().map(|c| c.model_id.as_str()).collect();
    assert_eq!(ids, vec!["claude-opus-5-5", "resolved"]);
    assert_eq!(current.1, vec!["reasonix", "claude"]);
}

#[test]
fn prompt_history_persists_multiline_dedups_and_cycles_smoothly() {
    let tmp = std::env::temp_dir().join(format!("morpheus-hist-test-{}", new_req_id()));
    let path = tmp.join("history.jsonl");
    append_prompt_history_to(&path, "first prompt");
    append_prompt_history_to(&path, "line one\nline two\nline three");
    append_prompt_history_to(&path, "line one\nline two\nline three");
    append_prompt_history_to(&path, "latest prompt");

    let loaded = load_prompt_history_from(&path);
    assert_eq!(
        loaded,
        vec![
            "first prompt".to_string(),
            "line one\nline two\nline three".to_string(),
            "latest prompt".to_string(),
        ]
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn auth_parsers_and_login_commands_cover_all_harnesses() {
    // agy signed-in with Gemini 0% exhausted and Claude/GPT 45%
    let agy_json = r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"weekly","remaining_fraction":0,"reset_time":"2026-12-12T21:51:28Z"}]},{"name":"Claude and GPT models","buckets":[{"window":"weekly","remaining_fraction":0.45,"reset_time":"2026-12-12T19:00:23Z"}]}]}}}"#;
    let (status, account, _detail, buckets) = parse_agy_usage_json(agy_json, "", true);
    assert_eq!(status, AuthStatusKind::QuotaExhausted);
    assert!(account.contains("Gemini 0%"));
    assert!(account.contains("Claude/GPT 45%"));
    assert!(agy_model_bucket_exhausted(&buckets, "gemini-4-neon").is_some());
    assert!(agy_model_bucket_exhausted(&buckets, "claude-opus-5-5").is_none());

    // agy signed-out
    let (so_status, _, _, so_buckets) =
        parse_agy_usage_json("", "Error: Please sign in to view account usage.", false);
    assert_eq!(so_status, AuthStatusKind::SignedOut);
    assert!(so_buckets.is_empty());

    // claude JSON
    let (cs, ca, _) = parse_claude_auth_status(
        r#"{"loggedIn":true,"authMethod":"claude.ai","email":"dev@example.com"}"#,
        true,
    );
    assert_eq!(cs, AuthStatusKind::SignedIn);
    assert_eq!(ca, "dev@example.com");

    // codex status
    let (xs, xa, _) = parse_codex_login_status("Logged in using ChatGPT\n", "", true);
    assert_eq!(xs, AuthStatusKind::SignedIn);
    assert!(xa.contains("ChatGPT"));

    // pi keys only (never exposes tokens)
    let pi_keys = parse_pi_auth_providers(
        r#"{"openrouter":{"apiKey":"secret"},"openai-codex":{"token":"secret"}}"#,
    );
    assert_eq!(pi_keys, vec!["openai-codex", "openrouter"]);

    // opencode list
    let (os, oa, od) = parse_opencode_auth_list(
        "DeepSeek        API key    stored\nGitHub Copilot  OAuth      stored\n",
        true,
    );
    assert_eq!(os, AuthStatusKind::SignedIn);
    assert_eq!(oa, "2 connected");
    assert!(od.contains("DeepSeek"));

    // login commands use the verified CLI subcommands
    assert_eq!(
        login_command_for_harness("claude", None),
        Some(("claude".into(), vec!["auth".into(), "login".into()]))
    );
    assert_eq!(
        login_command_for_harness("agy", None),
        Some(("agy".into(), vec!["acp".into(), "--login".into()]))
    );
    assert_eq!(
        login_command_for_harness("pi", Some("openai-codex")),
        Some((
            "pi".into(),
            vec!["auth".into(), "login".into(), "openai-codex".into()]
        ))
    );
    assert_eq!(
        login_command_for_harness("codex", None),
        Some(("codex".into(), vec!["login".into()]))
    );
}

#[test]
fn finished_turn_never_terminates_or_retires_a_replacement_turn() {
    // The warm ACP child is shared across turns. A cancel watchdog armed
    // for turn 1 must not terminate it once turn 1 has finished and a
    // replacement turn has taken over the session (force-send).
    let finished = TurnToken::new(1);
    finished.finish();
    assert!(finished.is_done(), "finished turns suppress the watchdog");

    let replacement = TurnToken::new(2);
    assert!(
        !replacement.is_done(),
        "a live turn keeps its watchdog armed"
    );

    // Turn 1's cleanup only retires its own registration.
    let mut active = Some(replacement.clone());
    if active.as_ref().is_some_and(|t| t.id == finished.id) {
        active = None;
    }
    assert_eq!(
        active.map(|t| t.id),
        Some(2),
        "stale cleanup must not clear the replacement turn's cancel handle"
    );

    // Cancellation is scoped to the interrupted turn.
    finished.mark_cancelled();
    assert!(finished.was_cancelled());
    assert!(!replacement.was_cancelled());
}

#[test]
fn anim_clock_keeps_the_grid_but_drops_missed_frames() {
    let interval = EMBLEM_FRAME_INTERVAL;
    let t0 = Instant::now();

    // On time, and mildly late (normal timer skew): stay on the fixed grid
    // so the cadence never stretches.
    assert_eq!(
        advance_anim_clock(t0, interval, t0 + interval),
        t0 + interval
    );
    assert_eq!(
        advance_anim_clock(t0, interval, t0 + interval + Duration::from_millis(2)),
        t0 + interval
    );

    // A stall that missed a whole frame must not schedule a catch-up frame
    // almost immediately (that reads as a stutter-burst): resync to now.
    let stalled_until = t0 + Duration::from_millis(45);
    assert_eq!(
        advance_anim_clock(t0, interval, stalled_until),
        stalled_until
    );
}

#[test]
fn sync_frame_writer_flushes_entire_frame_in_one_atomic_write() {
    struct CountingWriter {
        writes: usize,
        bytes: Vec<u8>,
    }
    impl Write for CountingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut writer = SyncFrameWriter::new(CountingWriter {
        writes: 0,
        bytes: Vec::new(),
    });
    for _ in 0..50 {
        writer.write_all(b"cell-escape-seq").unwrap();
    }
    assert_eq!(
        writer.inner.writes, 0,
        "writes must stay buffered until flush"
    );
    writer.flush().unwrap();
    assert_eq!(
        writer.inner.writes, 1,
        "entire synchronized frame must emit in one single write()"
    );
    let out = String::from_utf8_lossy(&writer.inner.bytes);
    assert!(
        out.starts_with("\x1b[?2026h"),
        "must start with BeginSynchronizedUpdate"
    );
    assert!(
        out.ends_with("\x1b[?2026l"),
        "must end with EndSynchronizedUpdate"
    );
}

#[test]
fn sync_frame_writer_coalesces_mid_frame_cursor_flushes() {
    struct CountingWriter {
        writes: usize,
        bytes: Vec<u8>,
    }
    impl Write for CountingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let (mut writer, gate) = SyncFrameWriter::new_with_gate(CountingWriter {
        writes: 0,
        bytes: Vec::new(),
    });
    gate.set(true);
    writer.write_all(b"diff-cells").unwrap();
    // Simulate CrosstermBackend::show_cursor() calling execute!(Show) -> flush()
    writer.write_all(b"\x1b[?25h").unwrap();
    writer.flush().unwrap();
    assert_eq!(
        writer.inner.writes, 0,
        "mid-frame flush from execute!(Show) must not split the DEC 2026 frame"
    );
    // Simulate CrosstermBackend::set_cursor_position() calling execute!(MoveTo) -> flush()
    writer.write_all(b"\x1b[10;5H").unwrap();
    writer.flush().unwrap();
    assert_eq!(writer.inner.writes, 0);

    gate.set(false);
    writer.flush().unwrap();
    assert_eq!(writer.inner.writes, 1);
    let out = String::from_utf8_lossy(&writer.inner.bytes);
    assert!(
        out.starts_with("\x1b[?2026h\x1b[?25l"),
        "frame must begin with BeginSynchronizedUpdate + Hide"
    );
    assert_eq!(
        out.matches("\x1b[?2026h").count(),
        1,
        "must emit exactly one synchronized block"
    );
    assert_eq!(
        out.matches("\x1b[?2026l").count(),
        1,
        "must end with exactly one synchronized block"
    );
    assert!(out.ends_with("\x1b[10;5H\x1b[?2026l"));
}

#[test]
fn atomic_crossterm_backend_hides_moves_then_shows_cursor_in_one_write() {
    use ratatui::backend::Backend;
    use ratatui::buffer::Cell as BufferCell;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone, Default)]
    struct SharedLog {
        writes: Rc<RefCell<usize>>,
        bytes: Rc<RefCell<Vec<u8>>>,
    }
    impl Write for SharedLog {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            *self.writes.borrow_mut() += 1;
            self.bytes.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let log = SharedLog::default();
    let mut backend = AtomicCrosstermBackend::new(log.clone());
    let mut cell = BufferCell::default();
    cell.set_symbol("3");

    // Replicate ratatui::Terminal::try_draw's exact call order:
    // draw -> show_cursor -> set_cursor_position -> flush
    backend
        .draw(std::iter::once((18u16, 12u16, &cell)))
        .unwrap();
    backend.show_cursor().unwrap();
    backend.set_cursor_position((4u16, 8u16)).unwrap();
    assert_eq!(
        *log.writes.borrow(),
        0,
        "entire frame must stay buffered until final backend.flush()"
    );
    backend.flush().unwrap();

    assert_eq!(*log.writes.borrow(), 1, "must flush in one atomic write()");
    let out = String::from_utf8_lossy(&log.bytes.borrow()).into_owned();
    assert!(
        out.starts_with("\x1b[?2026h\x1b[?25l"),
        "frame must begin with BeginSynchronizedUpdate + Hide, got: {out:?}"
    );
    let move_idx = out
        .find("\x1b[9;5H")
        .expect("MoveTo(4, 8) -> CSI 9;5H must be present");
    let show_idx = out.find("\x1b[?25h").expect("cursor Show must be present");
    assert!(
        move_idx < show_idx,
        "MoveTo must precede Show so non-DEC-2026 terminals never flash cursor at diff cell: {out:?}"
    );
    assert!(
        out.ends_with("\x1b[?25h\x1b[?2026l"),
        "frame must end with Show + EndSynchronizedUpdate, got: {out:?}"
    );
    assert_eq!(out.matches("\x1b[?2026h").count(), 1);
    assert_eq!(out.matches("\x1b[?2026l").count(), 1);
}

#[test]
fn pentachoron_emblem_coalesces_spans_and_elides_blank_rows() {
    let p = TuiPalette::morpheus();
    let emblem = render_3d_morpheus_emblem(1.25, 80, 40, &p);
    assert_eq!(emblem.len(), welcome_emblem_rows(40));
    let total_spans: usize = emblem.iter().map(|l| l.spans.len()).sum();
    assert!(
        total_spans < 350,
        "coalesced emblem must emit far fewer spans than 76*28=2128, got {total_spans}"
    );
    assert!(
        emblem.iter().any(|l| l.spans.is_empty()),
        "completely blank rows should emit zero-span Line::default()"
    );
}

#[test]
fn prev_word_boundary_is_utf8_safe_on_multibyte_whitespace() {
    let s = "hello\u{00a0}world";
    let cut = prev_word_boundary(s);
    assert!(s.is_char_boundary(cut));
    assert_eq!(&s[cut..], "world");

    let s2 = "alpha\u{3000}beta";
    let cut2 = prev_word_boundary(s2);
    assert!(s2.is_char_boundary(cut2));
    assert_eq!(&s2[cut2..], "beta");
}

#[test]
fn grapheme_widths_collapse_joined_emoji_and_keycaps() {
    assert_eq!(str_display_width("👨‍👩‍👧‍👦"), 2);
    assert_eq!(str_display_width("👍🏽"), 2);
    assert_eq!(str_display_width("🇺🇸"), 2);
    assert_eq!(str_display_width("1️⃣"), 2);
    assert_eq!(str_display_width("👨‍👩‍👧‍👦x"), 3);

    let family = "👨‍👩‍👧‍👦";
    assert_eq!(display_col_to_byte(&format!("{family}x"), 2), family.len());
    let lines = layout_input(&format!("{family}x"), 2);
    assert_eq!(lines.len(), 2, "family occupies one 2-col cell, x wraps");
    assert_eq!(lines[0].text, family);
}
#[test]
fn wrapped_line_count_matches_ratatui_for_whitespace_only_lines() {
    for raw in ["", "   ", "          ", "  hello  ", "a\tb"] {
        let line = vec![Line::from(raw)];
        let expected = Paragraph::new(line.clone())
            .wrap(Wrap { trim: false })
            .line_count(10);
        assert_eq!(
            wrapped_line_count(&line, 10),
            expected,
            "mismatch for {raw:?}"
        );
    }
}

#[test]
fn incremental_live_markdown_matches_full_render() {
    let p = TuiPalette::morpheus();
    let md = Markdown {
        palette: &p,
        width: 80,
        details: false,
    };
    let full = "# Heading\n\nSome **bold** and `code` text.\n- item 1\n- item 2\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n> quote line\ntrailing partial";

    let mut complete_lines = Vec::new();
    let mut parsed_bytes = 0usize;
    let mut in_code = false;
    let mut tail_line: Option<Line<'static>> = None;

    // Feed in small irregular chunks (including mid-line and multi-line chunks),
    // mirroring `update_live_markdown_cache`.
    let mut acc = String::new();
    for chunk in full.as_bytes().chunks(7) {
        acc.push_str(std::str::from_utf8(chunk).unwrap());
        let remainder = &acc[parsed_bytes..];
        let mut cursor = 0usize;
        while let Some(nl_rel) = remainder[cursor..].find('\n') {
            let line_end = cursor + nl_rel;
            let raw = remainder[cursor..line_end].trim_end_matches('\r');
            md.line(&mut complete_lines, &mut in_code, raw);
            cursor = line_end + 1;
        }
        parsed_bytes += cursor;
        let tail = remainder[cursor..].trim_end_matches('\r');
        if tail.is_empty() {
            tail_line = None;
        } else {
            let mut tmp_in_code = in_code;
            let mut tmp_lines = Vec::with_capacity(1);
            md.line(&mut tmp_lines, &mut tmp_in_code, tail);
            tail_line = tmp_lines.into_iter().next();
        }
    }
    if let Some(tail) = tail_line {
        complete_lines.push(tail);
    }

    let mut expected = Vec::new();
    md.render(&mut expected, full);
    assert_eq!(complete_lines, expected);
}

#[test]
fn orchestrator_team_slots_and_delegation_state_update_cleanly() {
    let mut team = OrchestratorTeam::default();
    assert_eq!(team.configured_count(), 0);
    assert!(!team.delegation_active());
    assert!(team.settings_summary().contains("defaults"));

    let sup = RoleBinding {
        harness: "agy".into(),
        model: "gemini-4-neon".into(),
        model_tier: "frontier".into(),
        provider: None,
        base_url: None,
        api_key_env: None,
    };
    team.set(TeamSlot::Supervisor, Some(sup));
    assert_eq!(team.configured_count(), 1);
    assert!(!team.delegation_active());
    assert!(team.settings_summary().contains("supervisor only"));

    let imp = RoleBinding {
        harness: "codex".into(),
        model: "gpt-5.4".into(),
        model_tier: "frontier".into(),
        provider: None,
        base_url: None,
        api_key_env: None,
    };
    team.set(TeamSlot::Implementer, Some(imp));
    assert_eq!(team.configured_count(), 2);
    assert!(team.delegation_active());
    assert!(team.settings_summary().contains("2/3"));

    team.set(TeamSlot::Implementer, None);
    assert_eq!(team.configured_count(), 1);
    assert!(!team.delegation_active());
}

#[test]
fn dispatch_config_prefers_team_bindings_and_falls_back_to_profiles() {
    use morpheus_runtime::profiles::{default_profiles, ProfileAdapterTier};

    let mut profiles = default_profiles();
    // Pin the reviewer fallback fixture to `claude` with a stale model ID so the
    // test is deterministic on clean CI runners without external CLIs on PATH and
    // verifies upgrade to `claude`'s current default model (`claude-opus-5-5`).
    let reviewer_profile = profiles
        .iter_mut()
        .find(|profile| profile.role == "reviewer")
        .expect("reviewer profile");
    reviewer_profile.harness = "claude".into();
    reviewer_profile.adapter_tier = ProfileAdapterTier::NativeCli;
    reviewer_profile.provider = "anthropic".into();
    reviewer_profile.model = "claude-opus".into();

    let workspace = std::env::temp_dir().join(format!("morpheus-dispatch-config-{}", new_req_id()));
    std::fs::create_dir_all(&workspace).unwrap();
    let team = OrchestratorTeam {
        implementer: Some(RoleBinding {
            harness: "codex".into(),
            model: "gpt-5.4".into(),
            model_tier: "frontier".into(),
            provider: Some("openai".into()),
            base_url: None,
            api_key_env: None,
        }),
        ..Default::default()
    };

    let config = dispatch_config_for_team(
        &team,
        &profiles,
        "main",
        PermissionPosture::Ask,
        &workspace,
        None,
    );
    let implementer = config.implementer.as_ref().expect("implementer target");
    assert_eq!(implementer.harness, "codex");
    assert_eq!(implementer.model, "gpt-5.4");
    assert_eq!(implementer.provider.as_deref(), Some("openai"));

    let reviewer = config.reviewer.as_ref().expect("reviewer fallback");
    assert_eq!(reviewer.harness, "claude");
    assert_eq!(reviewer.model, "claude-opus-5-5");
    assert_eq!(config.tab, "main");
    assert_eq!(config.permission, Some(PermissionPosture::Ask));
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn raw_transcript_is_bounded_and_archives_into_one_marker() {
    let dir = std::env::temp_dir().join(format!("morpheus-transcript-bound-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
    let mut state =
        TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();
    for index in 0..(MAX_TRANSCRIPT_ENTRIES + 300) {
        state.push_entry(EntryKind::System {
            title: format!("note {index}"),
            body: "body".into(),
            tone: SystemTone::Accent,
        });
    }
    assert!(
        state.entries.len() <= MAX_TRANSCRIPT_ENTRIES,
        "in-memory history is bounded: {}",
        state.entries.len()
    );
    assert!(state.archived_turns > 0);
    assert_eq!(state.rendered_entries.len(), state.entries.len());
    assert_eq!(state.rendered_entry_heights.len(), state.entries.len());
    assert!(
        state.transcript_bytes <= COMPACT_TRANSCRIPT_BYTES + 512,
        "byte budget respected: {}",
        state.transcript_bytes
    );
    match &state.entries[0] {
        EntryKind::System { title, body, .. } => {
            assert_eq!(title, "history archived");
            assert!(body.contains("earlier turns released from memory"));
        }
        other => panic!("expected archive marker, got {other:?}"),
    }

    // A reader scrolled up is never compacted underneath.
    state.auto_scroll = false;
    let before = state.entries.len();
    for index in 0..100 {
        state.push_entry(EntryKind::System {
            title: format!("extra {index}"),
            body: "body".into(),
            tone: SystemTone::Accent,
        });
    }
    assert!(state.entries.len() > before);

    let _ = std::fs::remove_dir_all(&dir);
}
#[test]
fn steer_lands_in_the_running_turn_instead_of_the_queue() {
    let dir = std::env::temp_dir().join(format!("morpheus-steer-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
    let mut state =
        TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();
    state.harness = "morpheus".into();

    // A running built-in turn: the steer is handed to the loop's mailbox so the
    // agent sees it before its next step, and it does *not* become a queued
    // prompt (the queue only fires once the turn is over).
    let (_tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    state.handle_slash("steer stop editing the parser");
    assert_eq!(
        state.take_steers(),
        vec!["stop editing the parser".to_string()],
        "the steer must reach the running loop's mailbox"
    );
    assert!(
        state.queued_prompts.is_empty(),
        "steering mid-turn must not wait for the turn to end"
    );

    // An external harness owns the whole turn and ACP has no steering
    // message, so a steer interrupts the current step and continues on the
    // same warm session with the instruction attached. Nothing is queued.
    state.harness = "codex".into();
    state.dry_run = true;
    state.live_text = "partial answer".into();
    state.handle_slash("steer after the turn");
    assert!(state.take_steers().is_empty());
    assert!(
        state.queued_prompts.is_empty(),
        "an external steer must interrupt, not wait for the turn to end"
    );
    assert_eq!(
        state.role_toast.as_deref(),
        Some("steered · interrupted the current step")
    );
    assert!(
        state.entries.iter().any(|entry| matches!(
            entry,
            EntryKind::Assistant { text, footer, .. }
                if text == "partial answer" && footer.starts_with("steered")
        )),
        "the interrupted turn keeps its partial output"
    );
    assert!(
        state
            .last_prompt
            .as_deref()
            .is_some_and(|prompt| prompt.starts_with("[MORPHEUS STEER]")),
        "the steer prompt must be marked so the agent knows it is a redirect"
    );

    // Whatever the loop never reached is re-queued on the way out, never lost.
    state.harness = "morpheus".into();
    state.handle_slash("steer one more thing");
    assert_eq!(state.steers().len(), 1);
    state.requeue_steers();
    assert_eq!(state.queued_prompts.len(), 1);
    assert_eq!(state.queued_prompts[0].text, "one more thing");
    assert!(state.take_steers().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn render_cache_keeps_the_tail_and_measures_evicted_entries() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let dir = std::env::temp_dir().join(format!("morpheus-render-cache-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
    let mut state =
        TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();
    // `TuiState::new` replays the active profile's tab ledger, so the transcript
    // starts non-empty. Start from a clean slate: this test is about the render
    // cache, not about what a previous session left behind.
    state.entries.clear();
    state.rendered_entries.clear();
    state.rendered_entry_heights.clear();
    state.transcript_bytes = 0;
    for index in 0..260 {
        state.push_entry(EntryKind::System {
            title: format!("note {index}"),
            body: "body text".into(),
            tone: SystemTone::Accent,
        });
    }
    let last = state.rendered_entries.len() - 1;
    assert_eq!(last, 259);
    assert!(
        state.rendered_entries[0].is_none(),
        "old rendered lines are evicted from RAM"
    );
    assert!(
        state.rendered_entries[last].is_some(),
        "the recent tail stays rendered"
    );

    let backend = TestBackend::new(100, 30);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| draw(frame, &mut state)).unwrap();
    let measured_width = state.rendered_entry_heights[0].0;
    assert!(measured_width > 0);
    assert!(state
        .rendered_entry_heights
        .iter()
        .all(|(w, _)| *w == measured_width));
    assert!(
        state.rendered_entry_heights[0].1 > 0,
        "evicted entries keep a measured scroll height"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
#[test]
fn switch_handoff_queues_recent_turns_and_survives_a_retry() {
    let dir = std::env::temp_dir().join(format!("morpheus-switch-handoff-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
    let mut state =
        TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();
    state.entries.push(EntryKind::User {
        text: "fix the parser bug".into(),
        expanded: None,
    });
    state.entries.push(EntryKind::Assistant {
        harness: "reasonix".into(),
        text: "I found the tokenizer edge case.".into(),
        tools: Vec::new(),
        footer: String::new(),
        thought: None,
    });
    // Simulate restored history: no last_prompt, but entries exist.
    state.last_prompt = None;

    let note = state.queue_switch_handoff(&engine, "reasonix", "claude", None);
    assert!(note.contains("verbatim msgs"), "note: {note}");
    let block = state
        .resumed_context
        .clone()
        .expect("switch queues a handoff block");
    assert!(block.contains("[MORPHEUS HANDOFF"));
    assert!(block.contains("fix the parser bug"));
    assert!(block.contains("tokenizer edge case"));
    assert!(block.contains("packet reference:"));

    // A dry-run/refused turn must put the block back for the next prompt.
    state.pending_handoff = state.resumed_context.take();
    assert!(state.resumed_context.is_none());
    state.restore_pending_handoff();
    assert!(state.resumed_context.is_some());

    // Resuming a different session clears every pending artifact.
    state.pending_handoff = state.resumed_context.take();
    state.last_prompt = Some("stale".into());
    state.reset_pending_session_context();
    assert!(state.resumed_context.is_none());
    assert!(state.pending_handoff.is_none());
    assert!(state.last_prompt.is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn recalled_multiline_history_moves_between_lines_before_older_entries() {
    let dir = std::env::temp_dir().join(format!("morpheus-history-lines-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
    let mut state =
        TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();
    state.composer_wrap_width = 40;
    state.history = vec!["older".into(), "one\ntwo".into()];

    state.history_up();
    assert_eq!(state.input, "one\ntwo");
    state.move_up();
    assert_eq!(
        state.input, "one\ntwo",
        "Up stays inside the recalled entry"
    );
    assert!(state.cursor < state.input.len());
    state.move_up();
    assert_eq!(state.input, "older", "Up at the first line browses history");

    let _ = std::fs::remove_dir_all(&dir);
}
#[test]
fn slash_arguments_submit_and_help_lists_keys() {
    let dir = std::env::temp_dir().join(format!("morpheus-slash-args-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
    let mut state =
        TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();

    state.input = "/model opus".into();
    state.cursor = state.input.len();
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    );
    let picker = state.model_picker.as_ref().expect("model picker opens");
    assert_eq!(picker.query, "opus", "arguments reach the picker query");

    state.model_picker = None;
    state.input.clear();
    state.handle_slash("help");
    let help = state
        .entries
        .iter()
        .rev()
        .find_map(|entry| match entry {
            EntryKind::System { title, body, .. } if title == "commands & keys" => {
                Some(body.clone())
            }
            _ => None,
        })
        .expect("help entry");
    assert!(help.contains("KEYS"));
    assert!(help.contains("Ctrl+G team"));

    let _ = std::fs::remove_dir_all(&dir);
}
#[test]
fn composer_ignores_unbound_chords_and_preserves_a_normal_draft_on_esc() {
    let dir = std::env::temp_dir().join(format!("morpheus-input-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
    let mut state =
        TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();

    // Unbound Ctrl/Alt chords must not type their letter into the composer.
    state.input.clear();
    state.cursor = 0;
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
    );
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT),
    );
    assert_eq!(state.input, "");
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
    );
    assert_eq!(state.input, "x");

    // Ctrl+Backspace / Ctrl+Delete remove words.
    state.input = "alpha beta gamma".into();
    state.cursor = 6;
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL),
    );
    assert_eq!(state.input, "alpha gamma");
    state.cursor = 6;
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL),
    );
    assert_eq!(state.input, "gamma");

    // Esc preserves a real draft but still dismisses a slash palette.
    state.input = "please refactor the parser".into();
    state.cursor = state.input.len();
    state.role_toast = None;
    handle_key(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(state.input, "please refactor the parser");
    state.input = "/mod".into();
    state.cursor = 4;
    handle_key(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(state.input.is_empty());

    // Tabs are inserted as spaces so the display matches what is sent.
    state.input.clear();
    state.cursor = 0;
    state.insert_char('\t');
    assert_eq!(state.input, "    ");

    // A single Ctrl+C with a draft warns instead of quitting.
    state.input = "unsent work".into();
    state.cursor = state.input.len();
    state.should_quit = false;
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    );
    assert!(!state.should_quit);
    assert_eq!(state.input, "unsent work");
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
    );
    assert!(state.should_quit);

    let _ = std::fs::remove_dir_all(&dir);
}
#[test]
fn orchestrator_role_integrates_team_strip_modal_shortcuts_and_role_cmd() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let dir = std::env::temp_dir().join(format!("morpheus-orch-ux-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
    let mut state =
        TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();
    state.orchestrator_team = OrchestratorTeam::default();
    state.role_models.remove("orchestrator");

    // 1. Ctrl+G opens TeamModal; 1/2/3/Tab navigate slots; Ctrl+G toggles it closed.
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
    );
    assert!(state.team_modal.is_some());
    assert_eq!(state.team_modal.as_ref().unwrap().selected, 0);
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE),
    );
    assert_eq!(state.team_modal.as_ref().unwrap().selected, 2);
    handle_key(&mut state, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(state.team_modal.as_ref().unwrap().selected, 0);
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
    );
    assert_eq!(state.team_modal.as_ref().unwrap().selected, 1);
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
    );
    assert!(state.team_modal.is_none());

    // 2. Tab cycling from free -> orchestrator does NOT trap the user in a modal,
    // clears role_toast so the persistent team strip shows immediately, and lets
    // another Tab move cleanly to implementer.
    assert_eq!(state.role, "free");
    handle_key(&mut state, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(state.role, "orchestrator");
    assert_eq!(
        state.harness, "morpheus",
        "orchestrator must fall back to the profile's built-in harness"
    );
    assert!(state.team_modal.is_none());
    assert!(state.role_toast.is_none());

    // 3. Drawing while in orchestrator renders the clickable persistent team strip
    // with per-slot hit targets; clicking the reviewer chip opens TeamModal on Reviewer.
    let backend = TestBackend::new(120, 30);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| draw(frame, &mut state))
        .expect("render orchestrator frame");
    let rev_rect = state
        .hit_map
        .orchestrator_strip_slots
        .iter()
        .find_map(|(r, slot)| (*slot == Some(TeamSlot::Reviewer)).then_some(*r))
        .expect("orchestrator strip must expose clickable reviewer slot");
    let click = crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: rev_rect.x,
        row: rev_rect.y,
        modifiers: KeyModifiers::NONE,
    };
    assert!(handle_mouse(&mut state, click));
    assert_eq!(
        state.team_modal.as_ref().map(|m| m.selected),
        Some(TeamSlot::Reviewer.index())
    );
    handle_key(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(state.team_modal.is_none());

    // Second Tab continues past orchestrator to implementer cleanly.
    handle_key(&mut state, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(state.role, "implementer");

    // 4. Explicit `/role orchestrator` with unset team auto-opens TeamModal.
    state.handle_slash("role orchestrator");
    assert_eq!(state.role, "orchestrator");
    assert!(
        state.team_modal.is_some(),
        "/role orchestrator with solo/unset team should open TeamModal immediately"
    );
    state.team_modal = None;

    // Once delegation is configured, `/role orchestrator` does not pop the modal.
    state.role = "free".into();
    state.orchestrator_team.implementer = Some(RoleBinding {
        harness: "reasonix".into(),
        model: "deepseek-flash".into(),
        model_tier: "frontier".into(),
        provider: None,
        base_url: None,
        api_key_env: None,
    });
    state.handle_slash("role orchestrator");
    assert_eq!(state.role, "orchestrator");
    assert!(state.team_modal.is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_index_refresh_discovers_newly_created_morpheus_tab() {
    let dir = std::env::temp_dir().join(format!("morpheus-idx-refresh-{}", new_req_id()));
    let logs = dir.join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let host = "testhost";

    let main_ledger = logs.join(format!("{host}-main.jsonl"));
    std::fs::write(
        &main_ledger,
        "{\"seq\":1,\"recorded_at_unix_ms\":1000,\"kind\":\"RequestShaped\",\"request_id\":\"req_1\",\"harness\":\"agy\"}\n",
    )
    .unwrap();

    let isolated_home = dir.join("home");
    std::fs::create_dir_all(&isolated_home).unwrap();
    let mut index = SessionIndex::start_with_home(&dir, host, isolated_home);
    let deadline = Instant::now() + Duration::from_secs(30);
    while index.scanning && Instant::now() < deadline {
        index.poll(true);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        index
            .sessions
            .iter()
            .any(|s| s.source == SessionSource::MorpheusTab && s.id == "main"),
        "initial scan should discover main tab"
    );

    let new_ledger = logs.join(format!("{host}-tab-fresh.jsonl"));
    std::fs::write(
        &new_ledger,
        "{\"seq\":1,\"recorded_at_unix_ms\":2000,\"kind\":\"RequestShaped\",\"request_id\":\"req_2\",\"harness\":\"agy\"}\n",
    )
    .unwrap();

    index.refresh(&dir, host);
    let deadline = Instant::now() + Duration::from_secs(30);
    while index.scanning && Instant::now() < deadline {
        index.poll(true);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        index
            .sessions
            .iter()
            .any(|s| s.source == SessionSource::MorpheusTab && s.id == "tab-fresh"),
        "refresh() must discover tabs created after startup without restarting Morpheus"
    );

    // Inspect incremental updates before Done can replace the entire list.
    let (tx, rx) = mpsc::channel();
    index.rx = Some(rx);
    let mut newest = index.sessions[0].clone();
    newest.path = logs.join("testhost-newest.jsonl");
    newest.updated_unix_ms += 1;
    tx.send(SessionIndexMsg::Item(newest.clone())).unwrap();
    assert!(index.poll(true));
    assert_eq!(index.sessions[0], newest);
    newest.updated_unix_ms = 0;
    tx.send(SessionIndexMsg::Item(newest.clone())).unwrap();
    assert!(index.poll(true));
    assert_eq!(index.sessions.last(), Some(&newest));
    assert_eq!(index.sessions.len(), 3);
    for (pos, session) in index.sessions.iter().enumerate() {
        assert_eq!(index.by_path[&session.path], pos);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn handoff_messages_include_replayed_history_and_let_the_packet_budget_them() {
    let mut entries: Vec<EntryKind> = (0..7)
        .map(|i| {
            if i % 2 == 0 {
                EntryKind::User {
                    text: format!("user {i}"),
                    expanded: None,
                }
            } else {
                EntryKind::Assistant {
                    harness: "agy".into(),
                    text: format!("assistant {i}"),
                    tools: Vec::new(),
                    footer: String::new(),
                    thought: None,
                }
            }
        })
        .collect();
    entries.push(EntryKind::ReplayedUser {
        text: "replayed question".into(),
        in_handoff: false,
    });
    entries.push(EntryKind::System {
        title: "note".into(),
        body: "system text is not a conversation turn".into(),
        tone: SystemTone::Accent,
    });

    let messages = handoff_messages_from_entries(&entries);
    let texts: Vec<&str> = messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(
        texts,
        vec![
            "user 0",
            "assistant 1",
            "user 2",
            "assistant 3",
            "user 4",
            "assistant 5",
            "user 6",
            "replayed question",
        ]
    );
    assert_eq!(messages.len(), 8, "system entries are skipped");
    assert_eq!(messages.last().unwrap().role, "user");
    assert_eq!(messages[1].role, "assistant (agy)");
    assert_eq!(messages[2].role, "user");
}

#[test]
fn osc52_sequence_formats_plain_tmux_and_rejects_oversized() {
    let plain = osc52_sequence("hello", false).unwrap();
    assert_eq!(plain, "\x1b]52;c;aGVsbG8=\x07");

    let tmux = osc52_sequence("hello", true).unwrap();
    assert_eq!(tmux, "\x1bPtmux;\x1b\x1b]52;c;aGVsbG8=\x07\x1b\\");

    let huge = "a".repeat(MAX_OSC52_RAW_BYTES + 1);
    assert!(osc52_sequence(&huge, false).is_err());

    assert_eq!(clipboard_commands(false, true)[0].0, "pbcopy");
    assert_eq!(clipboard_commands(true, false)[0].0, "wl-copy");
    assert_eq!(clipboard_commands(false, false)[0].0, "xclip");
}

#[test]
fn resume_picker_finds_a_session_by_what_was_said_inside_it() {
    let dir = std::env::temp_dir().join(format!("morpheus-resume-deep-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let matching = dir.join("matching.jsonl");
    let other = dir.join("other.jsonl");
    // Titles never mention `kswapd`; only the conversation body does.
    std::fs::write(
        &matching,
        "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"why is kswapd eating the box\"}}\n",
    )
    .unwrap();
    std::fs::write(
        &other,
        "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"unrelated plumbing\"}}\n",
    )
    .unwrap();

    let row = |path: &Path, label: &str| ResumableSession {
        is_child: false,
        id: label.to_string(),
        source: SessionSource::Claude,
        source_label: label.to_string(),
        title: "some ordinary opening prompt".to_string(),
        excerpt: String::new(),
        path: path.to_path_buf(),
        updated_unix_ms: 0,
        turns: 1,
        lineage: None,
        workspace: None,
        opening_prompt: String::new(),
        latest_prompt: String::new(),
        verified_marks: 0,
    };
    let mut sessions = vec![row(&matching, "a"), row(&other, "b")];
    sessions[0].is_child = true;
    let mut empty = ResumePicker::open(String::new());
    assert_eq!(empty.filtered_indices_cached(&sessions, 0), &[1]);
    assert_eq!(empty.cached_indices, vec![1]);

    let mut picker = ResumePicker::open("kswapd".to_string());
    // Sub-sessions are hidden by default; this test intentionally makes the
    // matching row a child, so reveal subs before searching its body.
    picker.toggle_children();
    assert!(
        picker.match_score("kswapd", &sessions[0]).is_none(),
        "the body is not parsed into the row"
    );

    picker.ensure_deep_search(&dir, "test", &dir, &sessions);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && picker.deep_hits.is_empty() {
        picker.poll_deep_search();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        picker.match_score("kswapd", &sessions[0]).is_some(),
        "raw content matches must surface a session whose title does not"
    );
    assert!(
        picker.match_score("kswapd", &sessions[1]).is_none(),
        "a session without the phrase stays filtered out"
    );

    let indices = picker.filtered_indices_cached(&sessions, 0);
    assert_eq!(indices, vec![0], "only the matching session is listed");
    picker.query = "unmatched-zyx987".into();
    assert!(
        picker.filtered_indices_cached(&sessions, 0).is_empty(),
        "Enter in the same input batch must never reuse old body hits"
    );
    picker.query = "harness:pi kswapd".into();
    picker.ensure_deep_search(&dir, "test", &dir, &sessions);
    assert!(picker.filtered_indices_cached(&sessions, 0).is_empty());
    picker.query = "harness:claude kswapd".into();
    picker.ensure_deep_search(&dir, "test", &dir, &sessions);
    let deadline = Instant::now() + Duration::from_secs(5);
    while picker.deep_search_running() && Instant::now() < deadline {
        picker.poll_deep_search();
        std::thread::yield_now();
    }
    assert_eq!(picker.filtered_indices_cached(&sessions, 0), &[0]);
    let stop = Arc::new(AtomicBool::new(false));
    picker.deep_stop = Some(Arc::clone(&stop));
    drop(picker);
    assert!(stop.load(Ordering::Relaxed));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_titles_keep_both_ends_when_elided() {
    // A resume row is ~58 columns wide on the default modal, so a stored
    // "first request … latest request" title must not lose its tail: two
    // sessions that opened with the same pasted blob are only distinguishable
    // by what was asked last.
    let title = "refactor the resume picker so titles are searchable and readable xxxxxxxxxx the last thing I asked was about nix flake pins";
    let short = elide_middle(title, 40);
    assert_eq!(
        short.chars().count(),
        40,
        "fits the budget exactly: {short}"
    );
    assert!(short.starts_with("refactor the resume"), "{short}");
    assert!(
        short.ends_with("nix flake pins"),
        "the latest request survives: {short}"
    );
    assert_eq!(elide_middle("short", 40), "short");
    assert_eq!(elide_middle("whatever", 0), "");
}

#[test]
fn model_switch_keeps_a_cli_session_but_restarts_model_bound_substrates() {
    // ACP binds the model at spawn; codex's app-server keys its warm session
    // on it. Those need a handoff when the model changes.
    assert!(harness_restarts_on_model_change("reasonix"));
    assert!(harness_restarts_on_model_change("agy"));
    assert!(harness_restarts_on_model_change("codex"));
    // CLI harnesses resume their own session under a new --model.
    assert!(!harness_restarts_on_model_change("claude"));
    assert!(!harness_restarts_on_model_change("pi"));
    assert!(!harness_restarts_on_model_change("opencode"));
    // The built-in loop has no substrate to restart.
    assert!(!harness_restarts_on_model_change("morpheus"));
}

fn plan_test_state(dir: &std::path::Path) -> (App, MorpheusEngine, TuiState) {
    let app = App {
        dir: dir.to_path_buf(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: Some(PermissionPosture::Ask),
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open(dir, "testhost", "main").unwrap();
    let mut state = TuiState::new(
        &app,
        &engine,
        Some("orchestrator".to_string()),
        Some("morpheus".to_string()),
        None,
        None,
    )
    .unwrap();
    // The external harness is what makes this path plan-protocol driven; the
    // validation gate itself is harness-independent.
    state.state_dir = dir.to_path_buf();
    state.host = "testhost".into();
    state.harness = "codex".into();
    state.plan_mode = PlanMode::AwaitingPlan;
    (app, engine, state)
}

#[test]
fn invalid_plan_after_repair_cap_asks_for_a_direct_answer() {
    let dir = std::env::temp_dir().join(format!("morpheus-plan-gate-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.dry_run = true;
    state.plan_original_prompt = "do the thing".into();
    state.plan_repair_attempts = MAX_PLAN_REPAIRS;
    let user_entries_before = state
        .entries
        .iter()
        .filter(|entry| matches!(entry, EntryKind::User { .. }))
        .count();

    let invalid = TeamPlan {
        goal: "   ".into(),
        steps: Vec::new(),
        max_rounds: 1,
        max_parallel: morpheus_runtime::plan::DEFAULT_PLAN_MAX_PARALLEL,
        isolated_worktrees: false,
    };
    assert!(state.start_plan_execution(invalid));
    assert_eq!(state.plan_mode, PlanMode::FinalAnswer);
    assert!(
        state.worker_rx.is_some(),
        "the final answer turn must start"
    );
    assert_eq!(state.plan_repair_attempts, MAX_PLAN_REPAIRS);
    let user_entries_after = state
        .entries
        .iter()
        .filter(|entry| matches!(entry, EntryKind::User { .. }))
        .count();
    assert_eq!(
        user_entries_before, user_entries_after,
        "internal final-answer turns must not look like user prompts"
    );
    match state.entries.last() {
        Some(EntryKind::System { title, body, tone }) => {
            assert_eq!(title, "plan skipped");
            assert!(body.contains("direct answer"), "{body}");
            assert!(matches!(tone, SystemTone::Warning));
        }
        other => panic!("expected the final-answer note, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

fn drive_assistant_reply(state: &mut TuiState, text: &str) {
    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    tx.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
        acp_session_id: None,
        harness: "codex".into(),
        text: text.into(),
        tools: Vec::new(),
        footer: "ok".into(),
        usage: None,
    })))
    .unwrap();
    state.poll_worker();
}

#[test]
fn final_answer_prose_shows_the_degraded_note() {
    let dir = std::env::temp_dir().join(format!("morpheus-final-prose-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.plan_mode = PlanMode::FinalAnswer;
    state.plan_original_prompt = "do the thing".into();

    drive_assistant_reply(&mut state, "Here is the direct answer.");
    assert_eq!(state.plan_mode, PlanMode::Off);
    assert_eq!(
        state.role_toast.as_deref(),
        Some("answered directly; no plan executed")
    );
    match state.entries.last() {
        Some(EntryKind::System { title, body, tone }) => {
            assert_eq!(title, "delegation skipped");
            assert_eq!(body, PLAN_DEGRADED_NOTE);
            assert!(matches!(tone, SystemTone::Warning));
        }
        other => panic!("expected the degraded note, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn final_answer_plan_block_shows_the_failure_note() {
    let dir = std::env::temp_dir().join(format!("morpheus-final-block-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.plan_mode = PlanMode::FinalAnswer;
    state.plan_original_prompt = "do the thing".into();

    drive_assistant_reply(
        &mut state,
        "```morpheus-plan\n{\"goal\":\"g\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"t\"}]}\n```",
    );
    assert_eq!(state.plan_mode, PlanMode::Off);
    assert!(
        state.role_toast.is_none(),
        "a plan block must not claim 'answered directly'"
    );
    match state.entries.last() {
        Some(EntryKind::System { title, body, .. }) => {
            assert_eq!(title, "delegation skipped");
            assert_eq!(body, PLAN_DEGRADED_FAILED_NOTE);
        }
        other => panic!("expected the failure note, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn final_answer_empty_shows_the_failure_note() {
    let dir = std::env::temp_dir().join(format!("morpheus-final-empty-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.plan_mode = PlanMode::FinalAnswer;
    state.plan_original_prompt = "do the thing".into();

    drive_assistant_reply(&mut state, "   ");
    assert_eq!(state.plan_mode, PlanMode::Off);
    assert!(state.role_toast.is_none());
    match state.entries.last() {
        Some(EntryKind::System { title, body, .. }) => {
            assert_eq!(title, "delegation skipped");
            assert_eq!(body, PLAN_DEGRADED_FAILED_NOTE);
        }
        other => panic!("expected the failure note, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn internal_failover_keeps_instructions_and_no_user_bubble() {
    let dir = std::env::temp_dir().join(format!("morpheus-failover-internal-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.dry_run = true;
    state.last_prompt = Some("the user's request".into());
    state.plan_inflight = Some(PlanInflight {
        prompt: "automatic repair attempt 1/2: fix the plan".into(),
        internal: true,
    });
    let user_entries_before = state
        .entries
        .iter()
        .filter(|entry| matches!(entry, EntryKind::User { .. }))
        .count();

    let (prompt, internal, images) = state.failover_dispatch().expect("failover prompt");
    assert!(internal);
    assert!(images.is_empty());
    assert!(prompt.contains("automatic repair attempt 1/2"));
    assert_eq!(
        state.last_prompt.as_deref(),
        Some("the user's request"),
        "failover must not overwrite the user prompt"
    );

    // The failover path re-dispatches through the internal entry point.
    state.dispatch_internal_prompt(prompt);
    assert_eq!(
        state.last_prompt.as_deref(),
        Some("the user's request"),
        "internal failover must keep last_prompt for Up-arrow"
    );
    let user_entries_after = state
        .entries
        .iter()
        .filter(|entry| matches!(entry, EntryKind::User { .. }))
        .count();
    assert_eq!(
        user_entries_before, user_entries_after,
        "internal failover must not create a User bubble"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repair_turn_is_internal_and_keeps_the_original_prompt() {
    let dir = std::env::temp_dir().join(format!("morpheus-plan-repair-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.dry_run = true;
    state.plan_original_prompt = "the original request".into();
    state.plan_repair_attempts = 0;
    state.last_prompt = Some("the original request".into());
    let user_entries_before = state
        .entries
        .iter()
        .filter(|entry| matches!(entry, EntryKind::User { .. }))
        .count();

    assert!(state.request_plan_repair_or_degrade("plan step id must not be empty"));
    assert_eq!(state.plan_mode, PlanMode::Repairing);
    assert_eq!(state.plan_repair_attempts, 1);
    assert!(state.worker_rx.is_some(), "repair turn must dispatch");
    assert_eq!(
        state.last_prompt.as_deref(),
        Some("the original request"),
        "internal repair must not overwrite last_prompt"
    );
    let user_entries_after = state
        .entries
        .iter()
        .filter(|entry| matches!(entry, EntryKind::User { .. }))
        .count();
    assert_eq!(
        user_entries_before, user_entries_after,
        "repairs must not appear as user prompts"
    );
    match state.entries.last() {
        Some(EntryKind::System { title, body, .. }) => {
            assert_eq!(title, "plan repair");
            assert!(body.contains("automatic repair attempt 1/2"), "{body}");
        }
        other => panic!("expected a repair note, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn new_prompt_captures_and_resets_the_plan_repair_budget() {
    let dir = std::env::temp_dir().join(format!("morpheus-plan-original-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.dry_run = true;
    state.plan_mode = PlanMode::Off;

    state.dispatch_prompt_with_images("hello".into(), "hello".into(), Vec::new());
    assert_eq!(state.plan_original_prompt, "hello");
    assert_eq!(state.plan_repair_attempts, 0);
    assert_eq!(state.plan_mode, PlanMode::AwaitingPlan);

    // A completed plan/repair turn keeps the original and the count.
    state.plan_mode = PlanMode::Repairing;
    state.plan_repair_attempts = 2;
    // The next real operator prompt resets both.
    state.plan_mode = PlanMode::Off;
    state.dispatch_prompt_with_images("next".into(), "next".into(), Vec::new());
    assert_eq!(state.plan_original_prompt, "next");
    assert_eq!(state.plan_repair_attempts, 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_team_target_is_not_model_repaired() {
    let dir = std::env::temp_dir().join(format!("morpheus-plan-config-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    // Remove every target: the validator reports a configuration error, which
    // must never enter the automatic repair loop.
    state.cached_profiles.clear();
    state.orchestrator_team = OrchestratorTeam::default();
    state.plan_original_prompt = "do the thing".into();
    state.plan_repair_attempts = 0;

    let plan = TeamPlan {
        goal: "g".into(),
        steps: vec![morpheus_runtime::plan::PlanStep {
            id: "s1".into(),
            role: "implementer".into(),
            task: "do it".into(),
            timeout_ms: None,
            depends_on: Vec::new(),
            read_only: false,
            repair: true,
            repairs: None,
        }],
        max_rounds: 1,
        max_parallel: morpheus_runtime::plan::DEFAULT_PLAN_MAX_PARALLEL,
        isolated_worktrees: false,
    };
    assert!(!state.start_plan_execution(plan));
    assert_eq!(state.plan_mode, PlanMode::Off);
    assert_eq!(state.plan_repair_attempts, 0, "config is not repaired");
    assert!(state.worker_rx.is_none());
    match state.entries.last() {
        Some(EntryKind::System { title, body, tone }) => {
            assert_eq!(title, "orchestrator plan blocked");
            assert!(body.contains("no implementer target"), "{body}");
            assert!(!body.contains("[config:"), "tag leaked: {body}");
            assert!(body.contains("/team implementer"), "{body}");
            assert!(matches!(tone, SystemTone::Error));
        }
        other => panic!("expected a config error, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cancelling_a_plan_stays_busy_until_the_thread_is_gone() {
    let dir = std::env::temp_dir().join(format!("morpheus-plan-cancel-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
    let mut state = TuiState::new(
        &app,
        &engine,
        Some("orchestrator".to_string()),
        Some("morpheus".to_string()),
        None,
        None,
    )
    .unwrap();

    // Model a plan that is still reaping a sleeping child.
    let (_tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    state.busy_since = Some(Instant::now());
    state.plan_mode = PlanMode::AwaitingPlan;
    state.next_turn_id = 7;
    let flag = Arc::new(AtomicBool::new(false));
    let token = TurnToken::new(7);
    *state.active_cancel.lock().unwrap() = Some(ActiveCancel::Plan {
        flag: Arc::clone(&flag),
        token,
    });
    state.plan_thread = Some(std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(250));
    }));

    state.cancel_active_turn(false, "cancelled");
    assert!(flag.load(Ordering::SeqCst), "the plan flag must be set");
    assert!(state.plan_cancel_requested);
    assert!(
        state.is_busy(),
        "a cancelled plan must stay busy while its thread is alive"
    );
    assert!(
        state.worker_rx.is_some(),
        "the completion channel must survive cancellation"
    );

    // A force-send during that window must queue, not start a second plan.
    state.input = "second plan".into();
    state.cursor = state.input.len();
    state.force_send();
    assert_eq!(
        state.queued_prompts.len(),
        1,
        "the new prompt must wait for the plan thread"
    );
    assert!(state.is_busy());

    // The completion message ends the window.
    state.finish_plan_thread();
    state.worker_rx = None;
    state.busy_since = None;
    assert!(
        !state.is_busy(),
        "the turn can go idle only after the thread is gone"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

fn test_plan() -> TeamPlan {
    TeamPlan {
        goal: "ship it".into(),
        steps: vec![
            PlanStep {
                id: "s1".into(),
                role: "implementer".into(),
                task: "write the code".into(),
                timeout_ms: None,
                depends_on: Vec::new(),
                read_only: false,
                repair: true,
                repairs: None,
            },
            PlanStep {
                id: "s2".into(),
                role: "reviewer".into(),
                task: "review the code".into(),
                timeout_ms: None,
                depends_on: vec!["s1".into()],
                read_only: false,
                repair: true,
                repairs: Some("s1".into()),
            },
        ],
        max_rounds: 1,
        max_parallel: 4,
        isolated_worktrees: false,
    }
}

#[test]
fn plan_pane_renames_steps_and_keeps_references_valid() {
    let mut plan = test_plan();
    apply_plan_field(&mut plan, 0, PlanFocus::StepId, "impl").unwrap();
    assert_eq!(plan.steps[0].id, "impl");
    assert_eq!(plan.steps[1].depends_on, vec!["impl".to_string()]);
    assert_eq!(plan.steps[1].repairs.as_deref(), Some("impl"));

    // A reviewer's read-only flag forces repair off, and a non-reviewer may
    // never claim it.
    apply_plan_field(&mut plan, 1, PlanFocus::StepReadOnly, "true").unwrap();
    assert!(plan.steps[1].read_only);
    assert!(!plan.steps[1].repair);
    assert!(apply_plan_field(&mut plan, 0, PlanFocus::StepReadOnly, "true").is_err());

    // Self-dependency and unknown roles are rejected before validation.
    assert!(apply_plan_field(&mut plan, 0, PlanFocus::StepDepends, "impl").is_err());
    assert!(apply_plan_field(&mut plan, 0, PlanFocus::StepRole, "supervisor").is_err());
}

#[test]
fn plan_pane_edits_step_timeout_in_seconds() {
    let mut plan = test_plan();
    apply_plan_field(&mut plan, 0, PlanFocus::StepTimeout, "900").unwrap();
    assert_eq!(plan.steps[0].timeout_ms, Some(900_000));
    apply_plan_field(&mut plan, 0, PlanFocus::StepTimeout, "").unwrap();
    assert_eq!(plan.steps[0].timeout_ms, None);
    apply_plan_field(&mut plan, 0, PlanFocus::StepTimeout, "0").unwrap();
    assert_eq!(plan.steps[0].timeout_ms, None, "0 means unbounded");
    assert!(apply_plan_field(&mut plan, 0, PlanFocus::StepTimeout, "99999").is_err());
    assert!(apply_plan_field(&mut plan, 0, PlanFocus::StepTimeout, "soon").is_err());
}

#[test]
fn plan_pane_fields_edit_plan_limits_and_cycle() {
    let mut plan = test_plan();
    apply_plan_field(&mut plan, 0, PlanFocus::MaxRounds, "3").unwrap();
    apply_plan_field(&mut plan, 0, PlanFocus::MaxParallel, "2").unwrap();
    assert_eq!(plan.max_rounds, 3);
    assert_eq!(plan.max_parallel, 2);
    assert!(apply_plan_field(&mut plan, 0, PlanFocus::MaxRounds, "nope").is_err());

    let mut focus = PlanFocus::Goal;
    for _ in 0..PlanFocus::ORDER.len() {
        focus = next_plan_focus(focus, true);
    }
    assert_eq!(focus, PlanFocus::Goal, "Tab must cycle back to the goal");
}

#[test]
fn agent_monitor_reattaches_completed_steps_from_a_durable_run() {
    let plan = test_plan();
    let mut run = PlanRun::new(
        std::path::Path::new("/tmp/workspace"),
        "main",
        &plan,
        "resume it",
        &DispatchConfig::default(),
    );
    run.completed_steps
        .push(morpheus_runtime::plan::StepOutcome {
            id: "s1".into(),
            role: "implementer".into(),
            status: "ok".into(),
            output: "already done".into(),
            is_error: false,
        });
    let mut pane = AgentsPane::default();
    pane.load_run(&run);
    assert!(matches!(
        pane.agents[0].state,
        AgentRunState::Done {
            is_error: false,
            ..
        }
    ));
    assert_eq!(pane.agents[0].output, "already done");
    assert!(matches!(pane.agents[1].state, AgentRunState::Pending));
}

#[test]
fn agent_monitor_tracks_live_events_and_marks_unrun_steps_skipped() {
    let plan = test_plan();
    let mut pane = AgentsPane::default();
    pane.load_plan(&plan);
    assert_eq!(pane.agents.len(), 2);
    assert_eq!(pane.agents[0].id, "s1");

    pane.apply(DispatchEvent::Started {
        id: "s1".into(),
        role: "implementer".into(),
        harness: "morpheus".into(),
        model: "deepseek-chat".into(),
        task: "write the code".into(),
    });
    assert!(
        matches!(pane.agents[0].state, AgentRunState::Starting { .. }),
        "a requested dispatch is not execution evidence: {:?}",
        pane.agents[0].state
    );
    assert!(pane.agents[0].state.is_running());
    assert_eq!(pane.agents[0].runs, 1);
    assert!(pane.agents[0]
        .activity()
        .contains("worker startup unconfirmed"));
    pane.apply(DispatchEvent::Connected { id: "s1".into() });
    assert!(
        matches!(pane.agents[0].state, AgentRunState::Running { .. }),
        "a connected worker may be reported as running"
    );
    assert!(pane.agents[0].activity().contains("worker connected"));

    pane.apply(DispatchEvent::Tool {
        id: "s1".into(),
        tool: "read".into(),
        summary: "src/lib.rs".into(),
        is_error: None,
    });
    pane.apply(DispatchEvent::Tool {
        id: "s1".into(),
        tool: "read".into(),
        summary: "src/lib.rs".into(),
        is_error: Some(false),
    });
    assert!(pane.agents[0]
        .activity()
        .contains("last text or tool event"));
    assert_eq!(pane.agents[0].tools.len(), 1);
    assert!(!pane.agents[0].tools[0].running);

    pane.apply(DispatchEvent::Text {
        id: "s1".into(),
        text: "working".into(),
    });
    pane.apply(DispatchEvent::Finished {
        id: "s1".into(),
        status: "ok".into(),
        output: "done".into(),
        is_error: false,
        duration_ms: 1200,
    });
    assert!(matches!(
        pane.agents[0].state,
        AgentRunState::Done {
            is_error: false,
            ..
        }
    ));
    assert_eq!(pane.agents[0].output, "done");

    let outcome = PlanOutcome {
        goal: plan.goal.clone(),
        steps: Vec::new(),
        rounds: 0,
        repairs: 0,
        verdict: None,
        stopped: Some("cancelled".into()),
    };
    pane.finish_plan(&outcome, true);
    assert_eq!(
        pane.agents[0].state.label(),
        "ok · 1.2s",
        "a finished child keeps its real result"
    );
    assert!(matches!(
        pane.agents[1].state,
        AgentRunState::Skipped { .. }
    ));
}

#[test]
fn agent_monitor_keeps_a_silent_worker_starting_and_promotes_on_evidence() {
    let plan = test_plan();
    let mut pane = AgentsPane::default();
    pane.load_plan(&plan);
    pane.apply(DispatchEvent::Started {
        id: "s1".into(),
        role: "implementer".into(),
        harness: "codex".into(),
        model: "gpt".into(),
        task: "think".into(),
    });
    // A silent worker has produced no evidence: it must stay "starting", never
    // "running", no matter how long the dispatch request has been pending.
    assert!(matches!(
        pane.agents[0].state,
        AgentRunState::Starting { .. }
    ));
    assert!(pane.agents[0].activity().contains("startup unconfirmed"));

    // The first text event is evidence even if no Connected event arrived.
    pane.apply(DispatchEvent::Text {
        id: "s1".into(),
        text: "hello".into(),
    });
    assert!(matches!(
        pane.agents[0].state,
        AgentRunState::Running { .. }
    ));
    assert_eq!(pane.agents[0].output, "hello");

    // A plan that stops while the child is still starting resolves the tab
    // honestly instead of leaving a permanent spinner.
    pane.apply(DispatchEvent::Started {
        id: "s2".into(),
        role: "reviewer".into(),
        harness: "codex".into(),
        model: "gpt".into(),
        task: "review".into(),
    });
    let outcome = PlanOutcome {
        goal: plan.goal.clone(),
        steps: Vec::new(),
        rounds: 0,
        repairs: 0,
        verdict: None,
        stopped: Some("step s2 failed".into()),
    };
    pane.finish_plan(&outcome, false);
    assert!(matches!(
        pane.agents[1].state,
        AgentRunState::Done { is_error: true, .. }
    ));
    assert!(pane.agents[1].state.label().contains("step s2 failed"));
}

#[test]
fn agent_monitor_keeps_scroll_and_follow_per_agent() {
    let plan = test_plan();
    let mut pane = AgentsPane::default();
    pane.load_plan(&plan);

    // New agents start at the top in follow mode.
    assert_eq!(pane.agents[0].scroll, 0);
    assert!(pane.agents[0].follow);

    pane.scroll_selected(5);
    assert_eq!(pane.agents[0].scroll, 5);
    assert!(!pane.agents[0].follow);

    // Switching tabs must not reset the first tab's reading position.
    pane.select_next(true);
    assert_eq!(pane.agents[1].scroll, 0);
    assert!(pane.agents[1].follow);
    pane.scroll_selected(2);

    pane.select(0);
    assert_eq!(
        pane.agents[0].scroll, 5,
        "switching tabs preserves the agent's own scroll"
    );
    assert!(!pane.agents[0].follow);
    assert_eq!(pane.agents[1].scroll, 2);

    // Follow toggling and Home act on the selected agent only.
    pane.toggle_selected_follow();
    assert!(pane.agents[0].follow);
    pane.jump_selected_top();
    assert_eq!(pane.agents[0].scroll, 0);
    assert!(!pane.agents[0].follow);
    assert_eq!(pane.agents[1].scroll, 2);

    // A restart resets only the restarted agent's own view.
    pane.scroll_selected(7);
    pane.agents[1].scroll = 9;
    pane.agents[1].follow = false;
    pane.apply(DispatchEvent::Started {
        id: "s1".into(),
        role: "implementer".into(),
        harness: "morpheus".into(),
        model: "deepseek-chat".into(),
        task: "write the code".into(),
    });
    assert_eq!(pane.agents[0].scroll, 0);
    assert!(pane.agents[0].follow);
    assert_eq!(
        pane.agents[1].scroll, 9,
        "a restart must not disturb another agent's scroll"
    );
    assert!(!pane.agents[1].follow);
}

#[test]
fn agent_monitor_shell_renders_roster_counts_and_cancel_state() {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let dir = std::env::temp_dir().join(format!("morpheus-monitor-shell-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
    let mut state = TuiState::new(
        &app,
        &engine,
        Some("orchestrator".to_string()),
        None,
        None,
        None,
    )
    .unwrap();
    state.agents_pane.load_plan(&test_plan());
    state.agents_pane.open = true;
    state.agents_pane.agents[0].state = AgentRunState::Done {
        status: "cancelled".into(),
        is_error: true,
        duration_ms: 1_200,
    };

    let palette = TuiPalette::morpheus();
    let backend = TestBackend::new(140, 42);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            draw_agents_pane(frame, area, &mut state, &palette);
        })
        .expect("render wide sub-agent monitor");

    let buf = terminal.backend().buffer();
    let mut screen = String::new();
    for y in 0..42 {
        for x in 0..140 {
            screen.push_str(buf[(x, y)].symbol());
        }
        screen.push('\n');
    }
    assert!(
        screen.contains("◆ sub-agents"),
        "the pane marker must survive the redesign:\n{screen}"
    );
    assert!(
        screen.contains("0 running"),
        "the header must report the resolved run count:\n{screen}"
    );
    assert!(
        screen.contains("cancelled"),
        "a cancelled agent must stay legible:\n{screen}"
    );
    assert!(
        screen.contains("implementer") && screen.contains("reviewer"),
        "the wide roster must list every agent:\n{screen}"
    );
    assert!(
        screen.contains("no tool events"),
        "an empty tool list must collapse to one header badge:\n{screen}"
    );
    assert!(
        screen.contains("Tab switch") && screen.contains("Esc close"),
        "the footer must stay a scannable key/label line:\n{screen}"
    );
    assert!(state.hit_map.modal_rect.is_some());

    // Narrow shells drop the side roster and use the compact tab bar instead.
    let backend = TestBackend::new(80, 30);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            draw_agents_pane(frame, area, &mut state, &palette);
        })
        .expect("render narrow sub-agent monitor");
    let buf = terminal.backend().buffer();
    let mut screen = String::new();
    for y in 0..30 {
        for x in 0..80 {
            screen.push_str(buf[(x, y)].symbol());
        }
        screen.push('\n');
    }
    assert!(
        screen.contains("◆ sub-agents"),
        "the marker must survive the narrow layout:\n{screen}"
    );
    assert!(
        screen.contains(" s1 ") || screen.contains("1✗"),
        "the compact tab bar must still expose tab indices:\n{screen}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agent_monitor_long_markdown_wraps_without_eating_the_tail() {
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;

    let p = TuiPalette::morpheus();
    let mut agent = AgentView::new("s1", "implementer", "write the code");
    agent.output = format!("## Report\n\n{}{}\n", "word ".repeat(80), "TAIL-MARKER");
    agent.output_version = agent.output_version.saturating_add(1);

    let width = 36u16;
    let logical_lines = agent.output.lines().count();
    let rows = render_agent_output(&mut agent, width, &p).total_rows;
    assert!(
        rows > logical_lines,
        "a long Markdown line must soft-wrap ({rows} rows for {logical_lines} logical lines)"
    );
    let cached = agent.render_cache.as_ref().unwrap();
    let rendered_text: String = cached
        .lines
        .iter()
        .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
        .collect();
    assert!(
        rendered_text.contains("TAIL-MARKER"),
        "the markdown render must not truncate the end of a long line"
    );

    // Render the inspector into a narrow sub-rect of a wider terminal: the
    // marker must survive and no cell may be written outside the pane.
    let backend = TestBackend::new(90, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    let area = Rect {
        x: 10,
        y: 2,
        width,
        height: 20,
    };
    terminal
        .draw(|frame| draw_agents_inspector(frame, area, &mut agent, &p))
        .expect("render the markdown inspector");

    let buf = terminal.backend().buffer();
    let mut screen = String::new();
    for y in area.y..area.y + area.height {
        let mut row = String::new();
        for x in 0..90 {
            let symbol = buf[(x, y)].symbol();
            if x < area.x || x >= area.x + area.width {
                assert!(
                    symbol.trim().is_empty(),
                    "output spilled past the inspector width at ({x}, {y}): {symbol:?}"
                );
            } else {
                row.push_str(symbol);
            }
        }
        assert!(
            str_display_width(row.trim_end()) <= width as usize,
            "a rendered row exceeded the pane width: {row:?}"
        );
        screen.push_str(&row);
        screen.push('\n');
    }
    assert!(
        screen.contains("TAIL-MARKER"),
        "follow mode must keep the wrapped tail visible:\n{screen}"
    );
}

#[test]
fn agent_monitor_wrapped_scroll_and_follow_survive_tab_switch() {
    let plan = test_plan();
    let mut pane = AgentsPane::default();
    pane.load_plan(&plan);
    pane.apply(DispatchEvent::Started {
        id: "s1".into(),
        role: "implementer".into(),
        harness: "morpheus".into(),
        model: "deepseek-chat".into(),
        task: "write the code".into(),
    });
    pane.apply(DispatchEvent::Text {
        id: "s1".into(),
        text: "line one\nline two\nline three\n".into(),
    });

    // Pause the first agent part-way through its wrapped stream.
    pane.scroll_selected(7);
    assert_eq!(pane.agents[0].scroll, 7);
    assert!(!pane.agents[0].follow);

    // Switching tabs and scrolling another agent must not touch it.
    pane.select_next(true);
    pane.scroll_selected(2);
    assert_eq!(pane.agents[1].scroll, 2);
    assert!(!pane.agents[1].follow);

    pane.select(0);
    assert_eq!(
        pane.agents[0].scroll, 7,
        "switching tabs preserves the first agent's wrapped scroll"
    );
    assert!(!pane.agents[0].follow);

    // Follow toggles act only on the selected agent.
    pane.toggle_selected_follow();
    assert!(pane.agents[0].follow);
    pane.select_next(true);
    assert!(!pane.agents[1].follow);
    assert_eq!(pane.agents[1].scroll, 2);
}

#[test]
fn agent_monitor_render_cache_reuses_and_invalidates() {
    let plan = test_plan();
    let mut pane = AgentsPane::default();
    pane.load_plan(&plan);
    pane.apply(DispatchEvent::Started {
        id: "s1".into(),
        role: "implementer".into(),
        harness: "morpheus".into(),
        model: "deepseek-chat".into(),
        task: "write the code".into(),
    });
    pane.apply(DispatchEvent::Text {
        id: "s1".into(),
        text: "hello `world`\n".into(),
    });
    let p = TuiPalette::morpheus();
    let width = 40u16;

    let first_version;
    {
        let agent = &mut pane.agents[0];
        first_version = agent.output_version;
        let first_rows = render_agent_output(agent, width, &p).total_rows;
        assert_eq!(agent.render_builds, 1, "the first render fills the cache");

        // Same output version and geometry: no re-parse, same rows.
        let second_rows = render_agent_output(agent, width, &p).total_rows;
        assert_eq!(second_rows, first_rows);
        assert_eq!(
            agent.render_builds, 1,
            "an unchanged frame must reuse the cached render"
        );
        let cache = agent.render_cache.as_ref().unwrap();
        assert_eq!(cache.output_version, first_version);
        assert_eq!(cache.width, width);
    }

    // A Text event bumps the version, so the next render rebuilds.
    pane.apply(DispatchEvent::Text {
        id: "s1".into(),
        text: "\nmore output\n".into(),
    });
    {
        let agent = &mut pane.agents[0];
        assert!(agent.output_version > first_version);
        render_agent_output(agent, width, &p);
        assert_eq!(
            agent.render_builds, 2,
            "a Text event must invalidate the cached render"
        );

        // Geometry changes invalidate too.
        render_agent_output(agent, width + 11, &p);
        assert_eq!(
            agent.render_builds, 3,
            "a width change must invalidate the cached render"
        );
        let cache = agent.render_cache.as_ref().unwrap();
        assert_eq!(cache.width, width + 11);
        assert_eq!(cache.output_version, agent.output_version);
    }

    // A palette swap drops palette-derived spans.
    pane.invalidate_render_caches();
    {
        let agent = &mut pane.agents[0];
        render_agent_output(agent, width + 11, &p);
        assert_eq!(
            agent.render_builds, 4,
            "a palette swap must drop the cached render"
        );
    }
}

#[test]
fn agent_monitor_render_cache_keeps_the_tail_at_the_output_cap() {
    let p = TuiPalette::morpheus();
    let mut agent = AgentView::new("s1", "implementer", "task");
    // One logical line at the raw output cap, taller than the wrapped row
    // budget at this width. Dropping it would blank the whole stream.
    let mut body = "a".repeat(AGENT_OUTPUT_MAX_BYTES - "TAIL-MARKER".len());
    body.push_str("TAIL-MARKER");
    assert_eq!(body.len(), AGENT_OUTPUT_MAX_BYTES);
    agent.output = body;
    agent.output_version = agent.output_version.saturating_add(1);

    let width = 24u16;
    let rendered = render_agent_output(&mut agent, width, &p);
    let text: String = rendered
        .lines
        .iter()
        .flat_map(|line| line.spans.iter().map(|span| span.content.as_ref()))
        .collect();
    assert!(
        rendered.total_rows > 0,
        "the capped single line must not be dropped"
    );
    assert!(
        text.contains("TAIL-MARKER"),
        "the newest bytes must survive the wrapped-row cap"
    );
}

#[test]
fn flush_transcript_writes_waits_for_a_pending_append() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let done = std::sync::Arc::new(AtomicBool::new(false));
    let flag = std::sync::Arc::clone(&done);
    TRANSCRIPT_WRITES
        .lock()
        .expect("write registry")
        .push(std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(25));
            flag.store(true, Ordering::SeqCst);
        }));
    flush_transcript_writes();
    assert!(
        done.load(Ordering::SeqCst),
        "exit must not return before a finished turn reaches disk"
    );
}

#[test]
fn flush_persist_queue_applies_earlier_writes() {
    let dir = std::env::temp_dir().join(format!(
        "morpheus-prefs-flush-{}-{}",
        std::process::id(),
        new_req_id()
    ));
    let path = dir.join("prefs.json");
    let _ = persist_sender().send(PersistTask::SavePrefs {
        path: path.clone(),
        prefs: Box::new(TuiPrefs {
            theme: Some("obsidian".into()),
            ..TuiPrefs::default()
        }),
        write_permission: false,
    });
    flush_persist_queue();
    let text = std::fs::read_to_string(&path).expect("flush must wait for the write");
    let parsed: TuiPrefs = serde_json::from_str(&text).expect("valid TuiPrefs json");
    assert_eq!(parsed.theme.as_deref(), Some("obsidian"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn incremental_action_needs_approval_and_does_not_echo_raw_json() {
    let dir = std::env::temp_dir().join(format!("morpheus-action-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    drive_assistant_reply(
        &mut state,
        r#"{"action":"delegate","role":"implementer","task":"change it"}"#,
    );
    assert!(state.decisions.active);
    assert!(state.worker_rx.is_none());
    assert_eq!(
        state.pending_plan.as_ref().unwrap().plan.steps[0].task,
        "change it"
    );
    assert!(!state
        .entries
        .iter()
        .any(|e| matches!(e,EntryKind::Assistant{text,..} if text.contains("delegate"))));
    state.refuse_pending_plan();
    assert!(state.pending_plan.is_none());
    assert!(state.worker_rx.is_none());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn file_list_compacts_paths_and_details_restore_them() {
    let p = TuiPalette::morpheus();
    let path="/home/user/Documents/jericho_falls/android/app/src/main/java/ui/(debug)/DashboardScreen.kt";
    let source=format!("### New / Updated Files\n- [DashboardScreen.kt](file://{path})\n- [`ci.yml`](file:///home/user/Documents/jericho_falls/.github/workflows/ci.yml)");
    let mut rows = Vec::new();
    Markdown {
        palette: &p,
        width: 36,
        details: false,
    }
    .render(&mut rows, &source);
    assert_eq!(
        rows.iter().map(ToString::to_string).collect::<Vec<_>>(),
        [
            "  New / Updated Files",
            "  • DashboardScreen.kt",
            "  • ci.yml"
        ]
    );
    rows.clear();
    Markdown {
        palette: &p,
        width: 200,
        details: true,
    }
    .render(&mut rows, &source);
    assert!(rows[1].to_string().contains(path));
}

#[test]
fn markdown_preserves_literals_and_renders_heading_code_without_padding() {
    let p = TuiPalette::morpheus();
    let mut rows = Vec::new();
    Markdown{palette:&p,width:80,details:false}.render(&mut rows,"## Release gate (`v0.2`)\n\n\n[docs](https://example.org)\n```txt\n- [src](file:///home/a)\n```\n[unfinished](file:///x");
    let rows: Vec<_> = rows.iter().map(ToString::to_string).collect();
    assert_eq!(rows[0], "  Release gate (v0.2)");
    assert_eq!(rows[2], "  [docs](https://example.org)");
    assert!(rows[4].contains("- [src](file:///home/a)"));
    assert!(rows[5].contains("[unfinished](file:///x"));
}

#[test]
fn markdown_list_wraps_numbered_nested_and_wide_tokens() {
    let p = TuiPalette::morpheus();
    for (src, first, indent) in [
        (
            "12. **SDK** and `cargo-ndk` verification",
            "  12. SDK",
            "      ",
        ),
        (
            "  - DashboardScreen.kt日本語👩‍💻.rs",
            "    • Dashboard",
            "      ",
        ),
    ] {
        let mut rows = Vec::new();
        Markdown {
            palette: &p,
            width: 16,
            details: false,
        }
        .render(&mut rows, src);
        assert!(rows[0].to_string().starts_with(first), "{rows:?}");
        assert!(rows.len() > 1);
        assert!(rows[1..].iter().all(|r| r.to_string().starts_with(indent)));
        assert!(rows.iter().all(|r| r.width() <= 16));
        assert_eq!(wrapped_line_count(&rows, 16), rows.len());
    }
}

#[test]
fn markdown_stream_reflows_on_resize_and_link_completion() {
    let dir = std::env::temp_dir().join(format!("md-resize-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    let p = TuiPalette::morpheus();
    state.live_text =
        "1. Run `cargo test` and inspect the output\n  - [file.rs](file:///tmp/large/path/file.rs"
            .into();
    state.live_text_version += 1;
    for width in [18, 55, 23] {
        update_live_markdown_cache(&mut state, width, &p);
        let mut expected = Vec::new();
        Markdown {
            palette: &p,
            width,
            details: false,
        }
        .render(&mut expected, &state.live_text);
        let mut actual = state.cached_live_complete_lines.clone();
        actual.extend(state.cached_live_tail_lines.clone());
        assert_eq!(actual, expected);
        assert_eq!(
            state.cached_live_complete_rows,
            wrapped_line_count(&state.cached_live_complete_lines, width)
        );
        if width == 55 {
            state.live_text.push(')');
            state.live_text_version += 1;
        }
    }
    assert_eq!(state.cached_live_tail_lines[0].to_string(), "    • file.rs");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn multiline_paste_survives_submit_and_deleted_blocks_stay_deleted() {
    let dir = std::env::temp_dir().join(format!("paste-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_, _, mut state) = plan_test_state(&dir);
    for n in [2, 15] {
        let text = "\tcall()\r\n    next()\r\n".repeat(n);
        state.handle_paste(text.clone());
        assert_eq!(
            state.take_outbound().unwrap().text,
            text.replace("\r\n", "\n")
        );
    }
    // A command copied out of the transcript must paste back byte for byte,
    // including backslash continuations, blank lines and leading indentation.
    let command = concat!(
        "cargo run -p morpheus-cli -- \\\n",
        "  --tab nightly\n",
        "\n",
        "make -C crates/core \\\n",
        "  TESTS='a b c'"
    );
    state.handle_paste(command.replace('\n', "\r\n"));
    assert_eq!(state.take_outbound().unwrap().text, command);
    state.handle_paste("private\n".repeat(20));
    state.input = "replacement".into();
    assert_eq!(state.take_outbound().unwrap().text, "replacement");
    let _ = std::fs::remove_dir_all(dir);
}

/// Drive a real mouse drag over a TestBackend transcript and assert the text
/// the release handler hands to the clipboard. This is the end-to-end harness:
/// entries rendered by `render_entry`, wrapped and painted by Ratatui, captured
/// by `TextSelection` from `handle_mouse`, with only the OS clipboard write
/// observed through a test hook.
#[test]
fn mouse_drag_copies_multiline_commands_tabs_and_wrapped_paths_cleanly() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    let command = concat!(
        "cargo run -p morpheus-cli -- \\\n",
        "  --tab nightly \\\n",
        "  --provider https://api.example.org/v1/very/long/path/segments/chat/completions \\\n",
        "  --model deepseek-flash"
    );
    let makefile = "all:\tbuild test\n\tcargo test --workspace -- --nocapture";
    let expanded_makefile = "all:    build test\n    cargo test --workspace -- --nocapture";

    for (width, height) in [(72u16, 140u16), (46, 200)] {
        let dir = std::env::temp_dir().join(format!("morpheus-tui-copy-{width}-{}", new_req_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = App {
            dir: dir.clone(),
            tab: "main".into(),
            json: false,
            theme: theme::Theme::detect(true),
            tui_theme_name: None,
            permission: None,
            hashlines: false,
            lsp: false,
        };
        let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
        let mut state = TuiState::new(
            &app,
            &engine,
            Some("free".to_string()),
            Some("morpheus".to_string()),
            None,
            None,
        )
        .unwrap();
        state.entries = vec![
            EntryKind::User {
                text: command.to_string(),
                expanded: None,
            },
            EntryKind::Assistant {
                harness: "morpheus".into(),
                text: format!(
                    "Here is the fix:\n\n```make\n{makefile}\n```\n\nRun it with a single drag."
                ),
                tools: Vec::new(),
                footer: "ok · 1.2s".into(),
                thought: None,
            },
        ];
        state.rebuild_rendered_entries();

        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, &mut state)).unwrap();
        let rect = state
            .transcript_rect
            .expect("a drawn transcript exposes a mouse rect");
        let mouse = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };

        assert!(handle_mouse(
            &mut state,
            mouse(MouseEventKind::Down(MouseButton::Left), rect.x, rect.y)
        ));
        terminal.draw(|frame| draw(frame, &mut state)).unwrap();
        assert!(handle_mouse(
            &mut state,
            mouse(
                MouseEventKind::Drag(MouseButton::Left),
                rect.right() - 1,
                rect.bottom() - 1
            )
        ));
        terminal.draw(|frame| draw(frame, &mut state)).unwrap();
        assert!(handle_mouse(
            &mut state,
            mouse(
                MouseEventKind::Up(MouseButton::Left),
                rect.right() - 1,
                rect.bottom() - 1
            )
        ));

        let copied = test_hooks::take_copy().expect("release records the copied text");
        assert!(
            copied.contains(command),
            "width {width}: multi-line command must reassemble verbatim, got:\n{copied}"
        );
        assert!(
            copied.contains(expanded_makefile),
            "width {width}: tabbed code must expand and keep indentation, got:\n{copied}"
        );
        assert!(!copied.contains('\t'), "width {width}: raw tab copied");
        assert!(
            !copied.contains('▎') && !copied.contains("you  "),
            "width {width}: chrome leaked into the copy:\n{copied}"
        );
        for line in copied.lines() {
            assert_eq!(
                line.trim_end_matches(' '),
                line,
                "width {width}: silent trailing space in:\n{copied}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn osc52_clipboard_round_trips_multiline_commands_with_tabs() {
    use morpheus_runtime::decode_base64;

    let text = "cargo test -- \\\n  --workspace\n\nmake -C core\tcheck\n";
    let seq = osc52_sequence(text, false).expect("sequence fits the OSC 52 cap");
    let encoded = seq
        .strip_prefix("\x1b]52;c;")
        .and_then(|rest| rest.strip_suffix("\x07"))
        .expect("plain OSC 52 framing");
    assert_eq!(
        decode_base64(encoded).as_deref(),
        Some(text.as_bytes()),
        "OSC 52 must deliver the selection bytes unmodified"
    );

    // tmux wraps the same payload in a DCS passthrough without touching it.
    let wrapped = osc52_sequence(text, true).expect("tmux sequence");
    assert!(wrapped.starts_with("\x1bPtmux;\x1b\x1b]52;c;"));
    assert!(wrapped.contains(encoded));
    assert!(wrapped.ends_with("\x07\x1b\\"));
}

fn make_paste_test_state(label: &str) -> (PathBuf, TuiState) {
    let dir = std::env::temp_dir().join(format!("morpheus-pp-{label}-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
    let mut state = TuiState::new(
        &app,
        &engine,
        Some("free".to_string()),
        Some("morpheus".to_string()),
        None,
        None,
    )
    .unwrap();
    state.state_dir = dir.join(".morpheus-state");
    state.dry_run = true;
    (dir, state)
}

fn large_paste_fixture(marker: &str) -> String {
    (1..=14)
        .map(|i| format!("{marker}-line-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn absolute_filesystem_paths_are_not_slash_commands() {
    use crate::commands::strip_slash_command;

    for path_prompt in [
        "/home/user/Downloads/sm_superstore_case3(1).zip please inspect",
        "/Users/alice/Documents/report.pdf summarize",
        "/tmp/data.csv check columns",
        "/var/log/syslog tail errors",
        "/etc/hosts show entries",
        "/a/b/c",
        "// leading comment",
        "/.env check keys",
        "/README.md summarize",
        "/tmp is full",
        "/home directory",
    ] {
        assert_eq!(
            strip_slash_command(path_prompt),
            None,
            "filesystem path must not be parsed as a slash command: {path_prompt}"
        );
    }

    for slash_cmd in [
        "/help",
        "/?",
        "/model opus",
        "/git_issue broken paste",
        "/switch-account claude",
        "/ops:deploy prod",
        "/nonexistent arg",
    ] {
        assert!(
            strip_slash_command(slash_cmd).is_some(),
            "plausible slash command must still parse as a command: {slash_cmd}"
        );
    }

    let (dir, mut state) = make_paste_test_state("abs-path");
    let payload = large_paste_fixture("ABS_PATH_PASTE");
    state.insert_str("/home/user/Downloads/sm_superstore_case3(1).zip analyze ");
    state.handle_paste(payload.clone());
    assert!(
        state.input.contains("[pasted text #"),
        "large paste should collapse to a compact placeholder in the composer"
    );
    state.submit();

    assert!(
        !state
            .entries
            .iter()
            .any(|e| matches!(e, EntryKind::System { title, .. } if title == "unknown command")),
        "absolute path prompt must never be rejected as unknown command"
    );
    let dispatched = state
        .last_prompt
        .as_deref()
        .expect("absolute path prompt must be dispatched");
    assert!(
        dispatched.starts_with("/home/user/Downloads/sm_superstore_case3(1).zip analyze "),
        "dispatched prompt must preserve the leading path: {dispatched}"
    );
    assert!(
        dispatched.contains(&payload),
        "dispatched prompt must contain the expanded pasted payload"
    );
    assert!(
        !dispatched.contains("[pasted text #"),
        "wire prompt must never contain raw paste placeholders: {dispatched}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rejected_slash_command_plus_up_arrow_preserves_and_expands_paste() {
    let (dir, mut state) = make_paste_test_state("rejected-slash");
    let payload = large_paste_fixture("REJECTED_SLASH_PASTE");
    state.insert_str("/nonexistent ");
    state.handle_paste(payload.clone());
    state.submit();

    assert!(
        state
            .entries
            .iter()
            .any(|e| matches!(e, EntryKind::System { title, .. } if title == "unknown command")),
        "unknown slash command should still be rejected"
    );
    assert!(
        state.last_prompt.is_none(),
        "rejected slash command must not dispatch to the agent"
    );

    state.history_up();
    assert!(
        state.input.starts_with("/nonexistent ") && state.input.contains("[pasted text #"),
        "Up Arrow should recall the compact prompt with its placeholder: {}",
        state.input
    );
    state.input = state.input.replacen("/nonexistent", "analyze", 1);
    state.cursor = state.input.len();
    state.submit();

    let dispatched = state
        .last_prompt
        .as_deref()
        .expect("edited recalled prompt must dispatch");
    assert!(
        dispatched.starts_with("analyze "),
        "edited prefix must be preserved: {dispatched}"
    );
    assert!(
        dispatched.contains(&payload),
        "recalled paste must expand to full content after rejected slash command"
    );
    assert!(
        !dispatched.contains("[pasted text #"),
        "wire prompt must never contain raw paste placeholders: {dispatched}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn normal_up_arrow_history_recall_preserves_and_expands_paste() {
    let (dir, mut state) = make_paste_test_state("history-recall");
    let payload = large_paste_fixture("HISTORY_RECALL_PASTE");
    state.insert_str("summarize ");
    state.handle_paste(payload.clone());
    state.submit();

    let first = state
        .last_prompt
        .clone()
        .expect("first submit must dispatch");
    assert!(first.contains(&payload));
    assert!(!first.contains("[pasted text #"));

    // Reset busy state so the second submit dispatches immediately.
    state.worker_rx = None;
    state.busy_since = None;
    state.last_prompt = None;

    state.history_up();
    assert!(state.input.contains("[pasted text #"));
    state.submit();

    let second = state
        .last_prompt
        .as_deref()
        .expect("recalled submit must dispatch");
    assert!(
        second.contains(&payload),
        "resubmitted history entry must expand pasted content"
    );
    assert!(
        !second.contains("[pasted text #"),
        "resubmitted wire prompt must never contain raw paste placeholders: {second}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn draft_stash_and_restore_preserves_pasted_blocks() {
    let (dir, mut state) = make_paste_test_state("draft-stash");
    let payload = large_paste_fixture("STASHED_DRAFT_PASTE");
    state.insert_str("review ");
    state.handle_paste(payload.clone());
    state.stash_current_draft();

    // Simulate switching to another tab and losing in-memory pasted_blocks
    // (as across a restart or tab switch).
    state.tab = "other".into();
    state.load_draft_for_current_tab();
    assert!(state.input.is_empty());
    state.pasted_blocks.clear();

    state.tab = "main".into();
    state.load_draft_for_current_tab();
    assert!(state.input.contains("[pasted text #"));
    state.submit();

    let dispatched = state
        .last_prompt
        .as_deref()
        .expect("restored draft must dispatch");
    assert!(
        dispatched.contains(&payload),
        "restored draft must expand its stashed pasted block"
    );
    assert!(
        !dispatched.contains("[pasted text #"),
        "restored draft must never leak raw paste placeholders: {dispatched}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn visual_transcript_and_handoff_preserve_expanded_pasted_content() {
    let (dir, mut state) = make_paste_test_state("transcript-handoff");
    let payload = large_paste_fixture("TRANSCRIPT_HANDOFF_PASTE");
    state.insert_str("inspect ");
    state.handle_paste(payload.clone());
    state.submit();

    flush_transcript_writes();
    let transcript_path =
        morpheus_runtime::morpheus_transcript_path(&state.state_dir, &state.host, &state.tab);
    let raw_transcript = std::fs::read_to_string(&transcript_path)
        .expect("visual transcript should be persisted for user turn");
    assert!(
        raw_transcript.contains(&payload.replace('\n', "\\n")),
        "persisted visual transcript must carry the real pasted content, got:\n{raw_transcript}"
    );
    assert!(
        !raw_transcript.contains("[pasted text #"),
        "persisted visual transcript must never contain raw paste placeholders:\n{raw_transcript}"
    );

    let handoff = handoff_messages_from_entries(&state.entries);
    assert_eq!(handoff.len(), 1);
    assert!(handoff[0].text.contains(&payload));
    assert!(!handoff[0].text.contains("[pasted text #"));

    let (dump, turns) = build_full_context_dump_from_entries(&state.entries, "claude", "codex")
        .expect("full context dump");
    assert_eq!(turns, 1);
    assert!(dump.contains(&payload));
    assert!(!dump.contains("[pasted text #"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn set_permission_preserves_armed_handoff_and_rearms_when_entries_exist() {
    let (dir, mut state) = make_paste_test_state("perm-handoff");
    state.harness = "morpheus".into();
    state.permission = PermissionPosture::Ask;

    // Case 1: already-armed handoff is preserved across Shift+Tab.
    let armed = "[MORPHEUS HANDOFF · sha256:abc]\nPRIOR\n---\n".to_string();
    state.resumed_context = Some(armed.clone());
    state.set_permission(PermissionPosture::Allow);
    assert_eq!(state.resumed_context.as_deref(), Some(armed.as_str()));

    // Case 2: after handoff is consumed (None), Shift+Tab with active/replayed
    // entries queues a fresh sealed handoff before respawning.
    state.resumed_context = None;
    state.entries.push(EntryKind::ReplayedUser {
        text: "keep secret token ORION-77".into(),
        in_handoff: true,
    });
    state.entries.push(EntryKind::ReplayedAssistant {
        harness: "agy".into(),
        text: "noted ORION-77".into(),
        tools: Vec::new(),
        footer: "replayed".into(),
        thought: None,
    });
    state.set_permission(PermissionPosture::Reject);
    let queued = state
        .resumed_context
        .as_deref()
        .expect("set_permission must queue a fresh handoff when history exists");
    assert!(queued.contains("[MORPHEUS HANDOFF"), "got: {queued}");
    assert!(queued.contains("ORION-77"), "got: {queued}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cancel_active_turn_restores_pending_handoff_into_resumed_context() {
    let (dir, mut state) = make_paste_test_state("cancel-handoff");
    let armed = "[MORPHEUS HANDOFF · sha256:def]\nRECOVER ME\n---\n".to_string();
    state.resumed_context = None;
    state.pending_handoff = Some(armed.clone());
    state.busy_since = Some(Instant::now());

    state.cancel_active_turn(true, "cancelled");

    assert_eq!(state.pending_handoff, None);
    assert_eq!(state.resumed_context.as_deref(), Some(armed.as_str()));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn native_acp_reload_boundary_still_arms_sealed_handoff() {
    let (dir, mut state) = make_paste_test_state("native-acp-handoff");
    state.harness = "agy".into();
    let transcript = dir.join("agy-session.jsonl");
    std::fs::write(
        &transcript,
        concat!(
            "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>token VEGA-42</USER_REQUEST>\"}\n",
            "{\"type\":\"PLANNER_RESPONSE\",\"content\":\"ack VEGA-42\"}\n",
        ),
    )
    .unwrap();
    let session = morpheus_runtime::ResumableSession {
        is_child: false,
        id: "agy-42".into(),
        source: morpheus_runtime::SessionSource::Agy,
        source_label: "agy/agy-42".into(),
        title: "token VEGA-42".into(),
        excerpt: String::new(),
        path: transcript,
        updated_unix_ms: 0,
        turns: 2,
        lineage: None,
        workspace: None,
        opening_prompt: String::new(),
        latest_prompt: String::new(),
        verified_marks: 0,
    };
    let engine = state.open_engine().unwrap();
    let packet = resume_foreign_session(&engine, &session, &state.harness).unwrap();
    let replay = ResumeReplay {
        turns: 2,
        tools: 0,
        source_bytes: 128,
        acp_session_id: Some("agy-42".into()),
    };

    state.show_resume_boundary(&session, replay, Some(packet), None, true);

    let armed = state
        .resumed_context
        .as_deref()
        .expect("native ACP reload must still arm a sealed handoff");
    assert!(armed.contains("[MORPHEUS HANDOFF"), "got: {armed}");
    assert!(armed.contains("VEGA-42"), "got: {armed}");

    let _ = std::fs::remove_dir_all(&dir);
}

fn spawn_mock_acp_for_epoch_test(dir: &Path, name: &str) -> AcpSession {
    let script = dir.join(format!("{name}.py"));
    let body = r#"import json, sys

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    method = req.get("method")
    if method == "initialize":
        emit({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        emit({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "sess_epoch"}})
"#;
    std::fs::write(&script, body).unwrap();
    AcpSession::spawn("python3", &[script.to_string_lossy().into_owned()], dir).unwrap()
}

fn spawn_mock_codex_for_epoch_test(dir: &Path, name: &str) -> CodexSession {
    let script = dir.join(format!("{name}.py"));
    let body = r#"import json, sys

def send(obj):
    print(json.dumps(obj), flush=True)

for line in sys.stdin:
    m = json.loads(line)
    meth = m.get("method")
    if meth == "initialize":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {}})
    elif meth == "thread/start":
        send({"jsonrpc": "2.0", "id": m["id"], "result": {"thread": {"id": "th_epoch"}}})
"#;
    std::fs::write(&script, body).unwrap();
    let arg = script.to_string_lossy().into_owned();
    CodexSession::spawn_with("python3", &[&arg], dir).unwrap()
}

#[test]
fn cross_pane_epoch_invalidation_for_warm_acp_preserves_handoff() {
    let (dir_a, mut pane_a) = make_paste_test_state("epoch-acp-a");
    let (dir_b, mut pane_b) = make_paste_test_state("epoch-acp-b");
    let epoch_path = dir_a.join("xdg").join("morpheus").join("auth_epochs.json");
    pane_a.auth_epoch_path = Some(epoch_path.clone());
    pane_b.auth_epoch_path = Some(epoch_path.clone());

    pane_b.harness = "agy".into();
    pane_b.model = "gemini-2.5-pro".into();
    pane_b.permission = PermissionPosture::Ask;
    let session = spawn_mock_acp_for_epoch_test(&dir_b, "mock_acp");
    *pane_b.warm_acp.lock().unwrap() = Some(WarmAcp {
        harness: "agy".into(),
        model: "gemini-2.5-pro".into(),
        needs_model: false,
        has_history: true,
        effort: None,
        permission: PermissionPosture::Ask,
        auth_epoch: 0,
        session,
        last_thread_total: TokenTotals::default(),
    });
    pane_b.entries.push(EntryKind::User {
        text: "remember SECRET_TOKEN_ALPHA".into(),
        expanded: None,
    });
    pane_b.entries.push(EntryKind::Assistant {
        harness: "agy".into(),
        text: "acknowledged SECRET_TOKEN_ALPHA".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });

    assert!(
        !pane_b.warm_session_needs_respawn(),
        "matching epoch 0 must keep warm ACP session"
    );

    let bumped = pane_a.bump_auth_epoch("agy");
    assert_eq!(bumped, 1);
    assert!(
        pane_b.warm_session_needs_respawn(),
        "cross-pane epoch bump must mark Pane B warm ACP session for respawn"
    );

    pane_b.dispatch_prompt_with_images("next question".into(), "next question".into(), Vec::new());
    let handoff = pane_b
        .pending_handoff
        .as_deref()
        .expect("pre-dispatch must arm handoff before appending new prompt");
    assert!(handoff.contains("[MORPHEUS HANDOFF"), "got: {handoff}");
    assert!(handoff.contains("SECRET_TOKEN_ALPHA"), "got: {handoff}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let parent_mode = std::fs::metadata(epoch_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let file_mode = std::fs::metadata(&epoch_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(parent_mode, 0o700);
        assert_eq!(file_mode, 0o600);
    }

    pane_b.reset_warm_acp();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn cross_pane_epoch_invalidation_for_warm_codex_preserves_handoff() {
    let (dir_a, mut pane_a) = make_paste_test_state("epoch-codex-a");
    let (dir_b, mut pane_b) = make_paste_test_state("epoch-codex-b");
    let epoch_path = dir_a.join("xdg").join("morpheus").join("auth_epochs.json");
    pane_a.auth_epoch_path = Some(epoch_path.clone());
    pane_b.auth_epoch_path = Some(epoch_path);

    pane_b.harness = "codex".into();
    pane_b.model = "gpt-5".into();
    pane_b.permission = PermissionPosture::Ask;
    let session = spawn_mock_codex_for_epoch_test(&dir_b, "mock_codex");
    *pane_b.warm_codex.lock().unwrap() = Some(WarmCodex {
        harness: "codex".into(),
        model: "gpt-5".into(),
        effort: None,
        permission: PermissionPosture::Ask,
        auth_epoch: 0,
        session,
        last_thread_total: TokenTotals::default(),
    });
    pane_b.entries.push(EntryKind::User {
        text: "remember SECRET_TOKEN_CODEX".into(),
        expanded: None,
    });
    pane_b.entries.push(EntryKind::Assistant {
        harness: "codex".into(),
        text: "noted SECRET_TOKEN_CODEX".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });

    assert!(!pane_b.warm_session_needs_respawn());
    assert_eq!(pane_a.bump_auth_epoch("codex"), 1);
    assert!(pane_b.warm_session_needs_respawn());

    pane_b.dispatch_prompt_with_images("continue".into(), "continue".into(), Vec::new());
    let handoff = pane_b
        .pending_handoff
        .as_deref()
        .expect("pre-dispatch must arm handoff for stale WarmCodex");
    assert!(handoff.contains("[MORPHEUS HANDOFF"), "got: {handoff}");
    assert!(handoff.contains("SECRET_TOKEN_CODEX"), "got: {handoff}");

    pane_b.reset_warm_acp();
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn cross_pane_epoch_invalidation_for_cli_session_clears_sid_and_preserves_handoff() {
    let (dir_a, mut pane_a) = make_paste_test_state("epoch-cli-a");
    let (dir_b, mut pane_b) = make_paste_test_state("epoch-cli-b");
    let epoch_path = dir_a.join("xdg").join("morpheus").join("auth_epochs.json");
    pane_a.auth_epoch_path = Some(epoch_path.clone());
    pane_b.auth_epoch_path = Some(epoch_path);

    pane_b.harness = "claude".into();
    pane_b.set_cli_session("claude", "sid-old-0");
    pane_b.entries.push(EntryKind::User {
        text: "remember SECRET_TOKEN_CLAUDE".into(),
        expanded: None,
    });
    pane_b.entries.push(EntryKind::Assistant {
        harness: "claude".into(),
        text: "noted SECRET_TOKEN_CLAUDE".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });

    assert!(!pane_b.warm_session_needs_respawn());
    assert_eq!(pane_a.bump_auth_epoch("claude"), 1);
    assert!(pane_b.warm_session_needs_respawn());

    // Case 1: `resumed_context` is None -> pre-dispatch arms handoff AND clears stale `cli_session`.
    pane_b.dispatch_prompt_with_images("next".into(), "next".into(), Vec::new());
    let handoff = pane_b
        .pending_handoff
        .as_deref()
        .expect("stale cli_session must arm handoff before dispatch");
    assert!(handoff.contains("SECRET_TOKEN_CLAUDE"), "got: {handoff}");
    assert!(
        pane_b.cli_session.lock().unwrap().is_none(),
        "stale cli_session must be cleared before dispatch"
    );

    // Case 2: even when `resumed_context` is already armed (e.g. via `apply_resume_session`),
    // a stale `cli_session` is still unconditionally cleared.
    pane_b.set_cli_session("claude", "sid-armed-1");
    pane_b.resumed_context = Some("ALREADY_ARMED_HANDOFF".into());
    assert_eq!(pane_a.bump_auth_epoch("claude"), 2);
    pane_b.dispatch_prompt_with_images("again".into(), "again".into(), Vec::new());
    assert!(
        pane_b.cli_session.lock().unwrap().is_none(),
        "stale cli_session must be cleared even when resumed_context was already armed"
    );

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

struct MockLogoutGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl MockLogoutGuard {
    fn install(mock_logout: MockLogoutHook) -> Self {
        static AUTH_MOCK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let lock = AUTH_MOCK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_mock_logout_hook(Some(mock_logout));
        Self { _lock: lock }
    }
}

impl Drop for MockLogoutGuard {
    fn drop(&mut self) {
        set_mock_logout_hook(None);
    }
}

#[test]
fn trigger_auth_logout_for_opencode_and_claude_bumps_epoch_and_preserves_handoff() {
    let (dir_oc, mut state_oc) = make_paste_test_state("logout-opencode");
    let logout_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let calls_ref = std::sync::Arc::clone(&logout_calls);
    let _guard = MockLogoutGuard::install(Box::new(move |h, _prov, _dir| {
        calls_ref.lock().unwrap().push(h.to_string());
        (true, format!("mock signed out of {h}"))
    }));

    let epoch_path = dir_oc.join("xdg").join("morpheus").join("auth_epochs.json");
    state_oc.auth_epoch_path = Some(epoch_path.clone());
    state_oc.harness = "opencode".into();
    state_oc.set_cli_session("opencode", "oc-sid-1");
    state_oc.entries.push(EntryKind::User {
        text: "preserve OPENCODE_CTX_99".into(),
        expanded: None,
    });
    state_oc.entries.push(EntryKind::Assistant {
        harness: "opencode".into(),
        text: "ack OPENCODE_CTX_99".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });

    state_oc.trigger_auth_logout("opencode", None, false, true);
    assert_eq!(state_oc.current_auth_epoch("opencode"), 1);
    assert!(state_oc.cli_session.lock().unwrap().is_none());
    let oc_handoff = state_oc
        .resumed_context
        .as_deref()
        .expect("opencode logout/switch must preserve handoff before early return");
    assert!(oc_handoff.contains("OPENCODE_CTX_99"), "got: {oc_handoff}");
    state_oc.cancel_active_auth_login();

    let (dir_cl, mut state_cl) = make_paste_test_state("logout-claude");
    state_cl.auth_epoch_path = Some(epoch_path);
    state_cl.harness = "claude".into();
    state_cl.set_cli_session("claude", "cl-sid-1");
    state_cl.entries.push(EntryKind::User {
        text: "preserve CLAUDE_CTX_88".into(),
        expanded: None,
    });
    state_cl.entries.push(EntryKind::Assistant {
        harness: "claude".into(),
        text: "ack CLAUDE_CTX_88".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });

    state_cl.trigger_auth_logout("claude", None, false, false);
    assert_eq!(state_cl.current_auth_epoch("claude"), 1);
    assert!(state_cl.cli_session.lock().unwrap().is_none());
    let cl_handoff = state_cl
        .resumed_context
        .as_deref()
        .expect("claude logout must preserve handoff");
    assert!(cl_handoff.contains("CLAUDE_CTX_88"), "got: {cl_handoff}");

    // Wait for background mock logout thread to complete before dropping the
    // mock hook and isolated PATH/HOME guard.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while logout_calls.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(logout_calls.lock().unwrap().as_slice(), ["claude"]);

    drop(_guard);
    let _ = std::fs::remove_dir_all(&dir_oc);
    let _ = std::fs::remove_dir_all(&dir_cl);
}

#[test]
fn cancelled_agy_switch_account_keeps_epoch_and_warm_session() {
    let (dir, mut state) = make_paste_test_state("cancel-agy-switch");
    let logout_calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let calls_ref = std::sync::Arc::clone(&logout_calls);
    let _guard = MockLogoutGuard::install(Box::new(move |h, _prov, _dir| {
        calls_ref.lock().unwrap().push(h.to_string());
        (true, format!("mock signed out of {h}"))
    }));

    let epoch_path = dir.join("xdg").join("morpheus").join("auth_epochs.json");
    state.auth_epoch_path = Some(epoch_path);
    state.harness = "agy".into();
    state.set_cli_session("agy", "agy-warm-sid");
    assert_eq!(state.current_auth_epoch("agy"), 0);

    // `/switch-account agy` launches `agy acp --login` directly without
    // logging out or bumping the shared auth epoch up front.
    state.trigger_auth_logout("agy", None, true, true);
    assert_eq!(
        state.current_auth_epoch("agy"),
        0,
        "agy switch-account must not bump auth_epochs before login succeeds"
    );
    assert!(
        state.cli_session.lock().unwrap().is_some(),
        "warm session must remain intact while switch-account login is in progress"
    );

    // Pressing Esc cancels login without bumping auth_epochs or calling logout.
    state.cancel_active_auth_login();
    assert_eq!(state.current_auth_epoch("agy"), 0);
    assert!(state.cli_session.lock().unwrap().is_some());
    assert!(
        logout_calls.lock().unwrap().is_empty(),
        "agy switch-account must never invoke background logout before login completes"
    );

    drop(_guard);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn poll_auth_hub_settled_transitions_bump_epoch_and_ignore_agy_quota_pct() {
    let (dir, mut state) = make_paste_test_state("auth-hub-settled");
    let epoch_path = dir.join("xdg").join("morpheus").join("auth_epochs.json");
    state.auth_epoch_path = Some(epoch_path);
    state.harness = "claude".into();
    state.set_cli_session("claude", "cl-sid-settled");
    state.entries.push(EntryKind::User {
        text: "keep HUB_CTX_77".into(),
        expanded: None,
    });
    state.entries.push(EntryKind::Assistant {
        harness: "claude".into(),
        text: "noted HUB_CTX_77".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });

    // Drain any initial background probe queued by TuiState::new, and seed clean entries.
    while state.auth_hub.rx.try_recv().is_ok() {}

    // 1. Initial settled observation for agy & claude must NOT bump epoch.
    let mut agy_ok = HarnessAuthEntry::placeholder("agy");
    agy_ok.installed = true;
    agy_ok.status = AuthStatusKind::SignedIn;
    agy_ok.account = "Gemini 100% · Claude/GPT 80%".into();
    agy_ok.detail = "Google account".into();

    let mut claude_a = HarnessAuthEntry::placeholder("claude");
    claude_a.installed = true;
    claude_a.status = AuthStatusKind::SignedIn;
    claude_a.account = "alice@example.com".into();
    claude_a.detail = "oauth".into();

    state.auth_hub.tx.send(AuthHubMsg::Entry(agy_ok)).unwrap();
    state.auth_hub.tx.send(AuthHubMsg::Entry(claude_a)).unwrap();
    assert!(state.poll_auth_hub());
    assert_eq!(state.current_auth_epoch("agy"), 0);
    assert_eq!(state.current_auth_epoch("claude"), 0);

    // 2. agy quota percentage change must NOT be treated as an account switch.
    let mut agy_low = HarnessAuthEntry::placeholder("agy");
    agy_low.installed = true;
    agy_low.status = AuthStatusKind::QuotaExhausted;
    agy_low.account = "Gemini 0% · Claude/GPT 40%".into();
    agy_low.detail = "resets soon".into();
    state.auth_hub.tx.send(AuthHubMsg::Entry(agy_low)).unwrap();
    assert!(state.poll_auth_hub());
    assert_eq!(state.current_auth_epoch("agy"), 0);

    // 3. Simulating probe_one setting entries[*].status = Checking must NOT wipe last_settled,
    //    so a subsequent SignedIn with a new account on claude bumps the epoch and arms handoff.
    if let Some(slot) = state
        .auth_hub
        .entries
        .iter_mut()
        .find(|e| e.harness == "claude")
    {
        slot.status = AuthStatusKind::Checking;
        slot.account = "checking…".into();
    }
    let mut claude_b = HarnessAuthEntry::placeholder("claude");
    claude_b.installed = true;
    claude_b.status = AuthStatusKind::SignedIn;
    claude_b.account = "bob@example.com".into();
    claude_b.detail = "oauth".into();
    state.auth_hub.tx.send(AuthHubMsg::Entry(claude_b)).unwrap();
    assert!(state.poll_auth_hub());
    assert_eq!(state.current_auth_epoch("claude"), 1);
    assert!(state.cli_session.lock().unwrap().is_none());
    let handoff = state
        .resumed_context
        .as_deref()
        .expect("settled account change must arm handoff");
    assert!(handoff.contains("HUB_CTX_77"), "got: {handoff}");

    // 4. agy SignedIn/QuotaExhausted -> SignedOut DOES bump epoch.
    let mut agy_out = HarnessAuthEntry::placeholder("agy");
    agy_out.installed = true;
    agy_out.status = AuthStatusKind::SignedOut;
    agy_out.account = "not signed in".into();
    state.auth_hub.tx.send(AuthHubMsg::Entry(agy_out)).unwrap();
    assert!(state.poll_auth_hub());
    assert_eq!(state.current_auth_epoch("agy"), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn force_send_pivots_in_place_on_builtin_and_preserves_partial_before_steer() {
    let dir = std::env::temp_dir().join(format!("morpheus-pivot-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();
    let mut state =
        TuiState::new(&app, &engine, Some("free".to_string()), None, None, None).unwrap();
    state.harness = "morpheus".into();

    let (tx, rx) = mpsc::channel();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    state.worker_rx = Some(rx);
    *state.active_cancel.lock().unwrap() = Some(ActiveCancel::Builtin {
        flag: Arc::clone(&cancel_flag),
        token: TurnToken::new(1),
    });
    state.live_text = "partial streamed answer".into();

    // First force_send (Alt+Enter / Ctrl+S) pivots in-place via steer mailbox
    // instead of hard-cancelling the built-in loop.
    state.input = "switch to lexer".into();
    state.cursor = state.input.len();
    state.force_send();
    assert!(
        !cancel_flag.load(Ordering::SeqCst),
        "first force_send on built-in loop must pivot in-place, not hard-cancel"
    );
    assert_eq!(state.steers().as_slice(), ["switch to lexer"]);

    // When BuiltinEvent::Steered(preempted_stream=true) arrives, the partial
    // assistant text is committed BEFORE the user's steer entry and live_text clears.
    tx.send(WorkerMsg::BuiltinEvent(BuiltinEvent::Steered {
        turn: 1,
        preempted_stream: true,
        skipped_tools: 0,
    }))
    .unwrap();
    assert!(state.poll_worker());
    assert!(state.live_text.is_empty());
    let len = state.entries.len();
    assert!(len >= 2);
    assert!(
        matches!(
            &state.entries[len - 2],
            EntryKind::Assistant { text, footer, .. }
                if text == "partial streamed answer" && footer == "steered · pivoted mid-stream"
        ),
        "partial assistant text must precede the user steer bubble: {:?}",
        &state.entries[len - 2..]
    );
    assert!(
        matches!(
            &state.entries[len - 1],
            EntryKind::User { text, .. } if text == "switch to lexer"
        ),
        "user steer bubble must follow the partial assistant entry"
    );

    // Second force_send while a steer is already pending falls through to hard cancel.
    state.dry_run = true;
    state.input = "hard stop now".into();
    state.cursor = state.input.len();
    state.force_send();
    assert!(
        cancel_flag.load(Ordering::SeqCst),
        "second force_send with a pending steer must hard-cancel"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn usage_and_handoff_commands_report_exact_accounting_and_transparency() {
    let dir = std::env::temp_dir().join(format!("morpheus-usage-handoff-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.harness = "claude".into();
    state.model = "claude-sonnet-4-5".into();

    // Turn 1 on claude with exact token + cache stats.
    state.entries.push(EntryKind::User {
        text: "audit token accounting".into(),
        expanded: None,
    });
    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    tx.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
        acp_session_id: None,
        harness: "claude".into(),
        text: "checked accounting".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        usage: Some(TurnUsage {
            tokens: TokenTotals {
                input_tokens: 200,
                output_tokens: 350,
                cached_input_tokens: 3_000,
                cache_creation_input_tokens: 800,
            },
            context_used: Some(4_000),
            window_tokens: Some(200_000),
            accounting: None,
        }),
    })))
    .unwrap();
    state.poll_worker();

    // Swap to codex: seals HandoffPacket and emits transparent receipt.
    state.handle_slash("swap codex");
    assert!(
        state.last_handoff.is_some(),
        "swap must capture HandoffSnapshot for /handoff"
    );
    assert!(
        !state.last_handoff.as_ref().unwrap().delivered,
        "handoff starts queued before next turn"
    );
    let swap_body = state
        .entries
        .iter()
        .rev()
        .find_map(|e| match e {
            EntryKind::System { title, body, .. } if title == "hotswap sealed" => {
                Some(body.clone())
            }
            _ => None,
        })
        .expect("swap system card");
    assert!(
        swap_body.contains("carried "),
        "swap card must show carried msgs + ~tok: {swap_body}"
    );
    assert!(
        swap_body.contains("dropped "),
        "swap card must state what does not transfer: {swap_body}"
    );

    // `/handoff` shows full transparency report; `/handoff raw` shows wire payload.
    state.handle_slash("handoff");
    let handoff_body = state
        .entries
        .iter()
        .rev()
        .find_map(|e| match e {
            EntryKind::System { title, body, .. } if title == "handoff receipt" => {
                Some(body.clone())
            }
            _ => None,
        })
        .expect("handoff receipt card");
    assert!(handoff_body.contains("claude -> codex (queued for next turn)"));
    assert!(handoff_body.contains("not transferred across harnesses:"));

    state.handle_slash("handoff raw");
    let raw_body = state
        .entries
        .iter()
        .rev()
        .find_map(|e| match e {
            EntryKind::System { title, body, .. } if title == "handoff wire payload" => {
                Some(body.clone())
            }
            _ => None,
        })
        .expect("handoff raw card");
    assert!(raw_body.contains("[MORPHEUS HANDOFF · claude -> codex"));

    // Turn 2 on codex with exact token stats marks handoff delivered and accumulates.
    let (tx2, rx2) = mpsc::channel();
    state.worker_rx = Some(rx2);
    tx2.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
        acp_session_id: None,
        harness: "codex".into(),
        text: "continued on codex".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        usage: Some(TurnUsage {
            tokens: TokenTotals {
                input_tokens: 2_000,
                output_tokens: 500,
                cached_input_tokens: 1_000,
                cache_creation_input_tokens: 0,
            },
            context_used: Some(2_500),
            window_tokens: Some(128_000),
            accounting: None,
        }),
    })))
    .unwrap();
    state.poll_worker();
    assert!(
        state.last_handoff.as_ref().unwrap().delivered,
        "completed turn must mark handoff delivered"
    );

    // `/usage` shows both harnesses, exact combined input (4000 + 2000 = 6000), output (850), and handoff overhead.
    state.handle_slash("usage");
    let usage_body = state
        .entries
        .iter()
        .rev()
        .find_map(|e| match e {
            EntryKind::System { title, body, .. } if title == "token usage" => Some(body.clone()),
            _ => None,
        })
        .expect("token usage card");
    assert!(
        usage_body.contains("6,000 in"),
        "exact mixed-provider total input: {usage_body}"
    );
    assert!(
        usage_body.contains("850 out"),
        "exact total output: {usage_body}"
    );
    assert!(
        usage_body.contains("claude/claude-sonnet-4-5"),
        "claude bucket: {usage_body}"
    );
    assert!(usage_body.contains("codex/"), "codex bucket: {usage_body}");
    assert!(
        usage_body.contains("claude -> codex"),
        "handoff row: {usage_body}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inv_ua_6_and_hr_5_session_isolation_abandoned_switches_and_failed_delivery() {
    let dir = std::env::temp_dir().join(format!("morpheus-inv-lifecycle-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.harness = "claude".into();
    state.model = "claude-sonnet-4-5".into();
    state.entries.push(EntryKind::User {
        text: "initial task".into(),
        expanded: None,
    });

    // Abandoned switches A -> B -> C before sending a turn must NOT inflate switch count.
    state.handle_slash("swap codex");
    assert_eq!(
        state.usage_ledger.switch_count(),
        0,
        "queued handoff must not inflate usage_ledger before delivery"
    );
    state.handle_slash("swap gemini");
    assert_eq!(
        state.usage_ledger.switch_count(),
        0,
        "abandoned intermediate switch must not be recorded"
    );

    // Failed turn (`exit 1`) must NOT mark handoff delivered or record it in usage_ledger.
    let (tx_fail, rx_fail) = mpsc::channel();
    state.worker_rx = Some(rx_fail);
    tx_fail
        .send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
            acp_session_id: None,
            harness: "gemini".into(),
            text: "error".into(),
            tools: Vec::new(),
            footer: "exit 1 · 0.2s · seq 1".into(),
            usage: None,
        })))
        .unwrap();
    state.poll_worker();
    assert!(
        !state.last_handoff.as_ref().unwrap().delivered,
        "failed turn must keep handoff queued (delivered == false)"
    );
    assert_eq!(
        state.usage_ledger.switch_count(),
        0,
        "failed turn must not record handoff as delivered"
    );

    // Successful turn marks handoff delivered and records exactly 1 switch.
    let (tx_ok, rx_ok) = mpsc::channel();
    state.worker_rx = Some(rx_ok);
    tx_ok
        .send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
            acp_session_id: None,
            harness: "gemini".into(),
            text: "done".into(),
            tools: Vec::new(),
            footer: "ok · 0.5s · seq 2".into(),
            usage: Some(TurnUsage {
                tokens: TokenTotals {
                    input_tokens: 1_000,
                    output_tokens: 200,
                    cached_input_tokens: 0,
                    cache_creation_input_tokens: 0,
                },
                context_used: Some(1_200),
                window_tokens: Some(128_000),
                accounting: None,
            }),
        })))
        .unwrap();
    state.poll_worker();
    assert!(state.last_handoff.as_ref().unwrap().delivered);
    assert_eq!(state.usage_ledger.switch_count(), 1);

    // Cancel/restore of an unrecorded handoff resets delivered = false,
    // whereas restoring a later pending payload after a delivered+recorded
    // switch handoff must NOT revert the already-delivered handoff (INV-HR-5).
    state.pending_handoff = Some("queued payload".into());
    state.resumed_context = None;
    state.restore_pending_handoff();
    assert_eq!(state.resumed_context.as_deref(), Some("queued payload"));
    assert!(
        state.last_handoff.as_ref().unwrap().delivered,
        "restore_pending_handoff must never revert an already-recorded delivered handoff"
    );

    // `/new` must isolate session scope: clear usage_ledger, context_usage, and last_handoff.
    state.handle_slash("new fresh-tab");
    assert!(
        state.usage_ledger.is_empty(),
        "/new must reset usage_ledger to avoid cross-session leakage"
    );
    assert!(state.context_usage.is_none());
    assert!(state.last_handoff.is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agents_pane_auto_opens_follows_active_step_respects_dismiss_and_closes_when_done() {
    let mut pane = AgentsPane::default();
    pane.apply(DispatchEvent::Started {
        id: "s1".into(),
        role: "implementer".into(),
        harness: "codex".into(),
        model: "o3".into(),
        task: "implement feature".into(),
    });
    pane.auto_open();
    assert!(pane.open);
    assert!(pane.auto_opened);
    assert_eq!(pane.selected, 0);

    // Finish s1 and start s2: auto-opened pane follows the newly active step.
    pane.apply(DispatchEvent::Finished {
        id: "s1".into(),
        status: "ok".into(),
        output: "done".into(),
        is_error: false,
        duration_ms: 120,
    });
    pane.apply(DispatchEvent::Started {
        id: "s2".into(),
        role: "reviewer".into(),
        harness: "claude".into(),
        model: "sonnet".into(),
        task: "review diff".into(),
    });
    assert_eq!(
        pane.selected, 1,
        "auto-opened monitor should advance to the active step when previous finished"
    );

    // Dismissing stops further auto-opens during the same run.
    pane.dismiss();
    assert!(!pane.open);
    assert!(pane.auto_open_dismissed);
    pane.auto_open();
    assert!(
        !pane.open,
        "dismissed monitor must not re-open automatically during the same run"
    );

    // Starting a new run clears dismissal; pinning prevents auto-close.
    pane.clear();
    assert!(!pane.auto_open_dismissed);
    pane.apply(DispatchEvent::Started {
        id: "s3".into(),
        role: "implementer".into(),
        harness: "morpheus".into(),
        model: "local".into(),
        task: "next run".into(),
    });
    pane.auto_open();
    assert!(pane.open && pane.auto_opened);
    pane.pin();
    pane.close_if_auto_opened();
    assert!(
        pane.open,
        "pinned monitor must stay open after operator interaction"
    );

    // Unpinned auto-opened pane closes cleanly on completion.
    pane.dismiss();
    pane.clear();
    pane.apply(DispatchEvent::Started {
        id: "s4".into(),
        role: "implementer".into(),
        harness: "morpheus".into(),
        model: "local".into(),
        task: "auto close".into(),
    });
    pane.auto_open();
    pane.close_if_auto_opened();
    assert!(!pane.open);
}

#[test]
fn inline_agents_feed_renders_running_tool_and_output_preview() {
    let mut pane = AgentsPane::default();
    pane.apply(DispatchEvent::Started {
        id: "s1".into(),
        role: "implementer".into(),
        harness: "codex".into(),
        model: "o3".into(),
        task: "add tests".into(),
    });
    pane.apply(DispatchEvent::Tool {
        id: "s1".into(),
        tool: "bash".into(),
        summary: "cargo test".into(),
        is_error: None,
    });
    pane.apply(DispatchEvent::Text {
        id: "s1".into(),
        text: "running unit tests now\n".into(),
    });
    let palette = TuiPalette::morpheus();
    let lines = render_inline_agents_lines(&pane, false, &palette, 0, 100);
    let rendered: String = lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("sub-agents"), "{rendered}");
    assert!(rendered.contains("implementer (s1)"), "{rendered}");
    assert!(rendered.contains("bash cargo test"), "{rendered}");
    assert!(rendered.contains("running unit tests now"), "{rendered}");
}

#[test]
fn yolo_command_toggles_permission_and_dispatches_event_refreshes_live_timestamp() {
    let dir = std::env::temp_dir().join(format!("morpheus-yolo-cmd-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.permission = PermissionPosture::Ask;

    state.handle_slash("yolo");
    assert_eq!(state.permission, PermissionPosture::Allow);
    state.handle_slash("yolo off");
    assert_eq!(state.permission, PermissionPosture::Ask);
    state.handle_slash("yolo on");
    assert_eq!(state.permission, PermissionPosture::Allow);

    // DispatchEvent must refresh live_last_event_at and auto-open agents_pane.
    state.live_last_event_at = None;
    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    tx.send(WorkerMsg::DispatchEvent(DispatchEvent::Started {
        id: "s1".into(),
        role: "implementer".into(),
        harness: "morpheus".into(),
        model: "local".into(),
        task: "work".into(),
    }))
    .unwrap();
    assert!(state.poll_worker());
    assert!(
        state.live_last_event_at.is_some(),
        "DispatchEvent must refresh live_last_event_at"
    );
    assert!(
        state.agents_pane.open && state.agents_pane.auto_opened,
        "DispatchEvent::Started must auto-open the sub-agent monitor"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inv_ua_4_and_ua_5_tui_codex_delta_reset_and_acp_multi_step_accumulation() {
    let dir = std::env::temp_dir().join(format!("morpheus-inv-ua4-ua5-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.harness = "codex".into();
    state.model = "gpt-5-codex".into();

    // Simulate Codex warm thread baseline across 3 turns:
    // Turn 1: two steps advancing thread_total to (1000, 200, 400).
    let mut prev_thread_total = TokenTotals::default();
    let mut turn1_acc = TurnUsageAccumulator::default();
    let step1 = ContextUsage {
        input_tokens: 400,
        output_tokens: 80,
        cached_input_tokens: 100,
        cache_creation_input_tokens: 0,
        total_tokens: 480,
        window_tokens: Some(128_000),
        thread_total: Some(TokenTotals {
            input_tokens: 400,
            output_tokens: 80,
            cached_input_tokens: 100,
            cache_creation_input_tokens: 0,
        }),
    };
    let step2 = ContextUsage {
        input_tokens: 600,
        output_tokens: 120,
        cached_input_tokens: 300,
        cache_creation_input_tokens: 0,
        total_tokens: 720,
        window_tokens: None, // must keep 128_000 window
        thread_total: Some(TokenTotals {
            input_tokens: 1_000,
            output_tokens: 200,
            cached_input_tokens: 400,
            cache_creation_input_tokens: 0,
        }),
    };
    turn1_acc.push(step1);
    turn1_acc.push(step2);
    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    tx.send(WorkerMsg::Usage(step1)).unwrap();
    tx.send(WorkerMsg::Usage(step2)).unwrap();
    tx.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
        acp_session_id: None,
        harness: "codex".into(),
        text: "turn 1".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        usage: turn1_acc.finish(
            Some(&mut prev_thread_total),
            input_accounting_for_harness("codex"),
        ),
    })))
    .unwrap();
    state.poll_worker();
    assert_eq!(
        state.context_usage.and_then(|u| u.window_tokens),
        Some(128_000),
        "live WorkerMsg::Usage must preserve window_tokens when later step omits it"
    );
    assert_eq!(state.usage_ledger.total_effective_input_tokens(), 1_000);
    assert_eq!(state.usage_ledger.totals().output_tokens, 200);

    // Turn 2: duplicate thread_total == prev_thread_total (zero delta, must NOT double-count `last`).
    let mut turn2_acc = TurnUsageAccumulator::default();
    turn2_acc.push(ContextUsage {
        input_tokens: 600,
        output_tokens: 120,
        cached_input_tokens: 300,
        cache_creation_input_tokens: 0,
        total_tokens: 720,
        window_tokens: Some(128_000),
        thread_total: Some(prev_thread_total),
    });
    let (tx2, rx2) = mpsc::channel();
    state.worker_rx = Some(rx2);
    tx2.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
        acp_session_id: None,
        harness: "codex".into(),
        text: "turn 2 dup".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        usage: turn2_acc.finish(
            Some(&mut prev_thread_total),
            input_accounting_for_harness("codex"),
        ),
    })))
    .unwrap();
    state.poll_worker();
    assert_eq!(
        state.usage_ledger.total_effective_input_tokens(),
        1_000,
        "zero-delta turn must not double-count previous `last`"
    );
    assert_eq!(state.usage_ledger.total_unreported_turns(), 1);

    // Turn 3: Codex thread reset (total < prev_thread_total) -> treat total as fresh delta & baseline.
    let reset_total = TokenTotals {
        input_tokens: 300,
        output_tokens: 50,
        cached_input_tokens: 100,
        cache_creation_input_tokens: 0,
    };
    let mut turn3_acc = TurnUsageAccumulator::default();
    turn3_acc.push(ContextUsage {
        input_tokens: 300,
        output_tokens: 50,
        cached_input_tokens: 100,
        cache_creation_input_tokens: 0,
        total_tokens: 350,
        window_tokens: Some(128_000),
        thread_total: Some(reset_total),
    });
    let (tx3, rx3) = mpsc::channel();
    state.worker_rx = Some(rx3);
    tx3.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
        acp_session_id: None,
        harness: "codex".into(),
        text: "turn 3 reset".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        usage: turn3_acc.finish(
            Some(&mut prev_thread_total),
            input_accounting_for_harness("codex"),
        ),
    })))
    .unwrap();
    state.poll_worker();
    assert_eq!(state.usage_ledger.total_effective_input_tokens(), 1_300);
    assert_eq!(state.usage_ledger.totals().output_tokens, 250);
    assert_eq!(prev_thread_total, reset_total);

    // INV-UA-5: Multi-step ACP turn with thread_total: None accumulates all steps via saturating_add.
    state.harness = "reasonix".into();
    state.model = "deepseek-v4".into();
    let mut acp_acc = TurnUsageAccumulator::default();
    acp_acc.push(ContextUsage {
        input_tokens: 1_200,
        output_tokens: 100,
        cached_input_tokens: 300,
        cache_creation_input_tokens: 0,
        total_tokens: 1_300,
        window_tokens: Some(200_000),
        thread_total: None,
    });
    acp_acc.push(ContextUsage {
        input_tokens: 1_800,
        output_tokens: 150,
        cached_input_tokens: 900,
        cache_creation_input_tokens: 0,
        total_tokens: 1_950,
        window_tokens: None,
        thread_total: None,
    });
    let (tx4, rx4) = mpsc::channel();
    state.worker_rx = Some(rx4);
    tx4.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
        acp_session_id: None,
        harness: "reasonix".into(),
        text: "acp multi-step".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        usage: acp_acc.finish(None, input_accounting_for_harness("reasonix")),
    })))
    .unwrap();
    state.poll_worker();
    let acp_bucket = state
        .usage_ledger
        .bucket_for("reasonix", "deepseek-v4")
        .expect("reasonix bucket");
    assert_eq!(acp_bucket.effective_input_tokens, 3_000);
    assert_eq!(acp_bucket.tokens.output_tokens, 250);
    assert_eq!(acp_bucket.tokens.cached_input_tokens, 1_200);
    assert_eq!(acp_bucket.last_context_used, Some(1_950));
    assert_eq!(acp_bucket.window_tokens, Some(200_000));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inv_ua_6_model_attribution_abandoned_switches_and_tab_scope_isolation() {
    let dir = std::env::temp_dir().join(format!("morpheus-inv-ua6-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.harness = "claude".into();
    state.model = "claude-sonnet-4-5".into();
    state.entries.push(EntryKind::User {
        text: "implement feature".into(),
        expanded: None,
    });

    // Switch A (claude) -> B (codex/gpt-5-custom) -> C (claude/claude-opus-4-1) before sending a turn.
    // First switch chooses an explicit non-default model on codex.
    state.apply_model_choice(model_choice("codex", "gpt-5-custom-explicit", None, true));
    assert_eq!(
        state
            .last_handoff
            .as_ref()
            .expect("queued handoff")
            .target_model,
        "gpt-5-custom-explicit",
        "apply_model_choice must record the actual chosen model, not default_model_for_harness"
    );
    assert_eq!(state.usage_ledger.switch_count(), 0);

    // Abandon B and switch to C (`gemini` with explicit custom model) before sending any prompt.
    state.apply_model_choice(model_choice("gemini", "gemini-2.5-custom", None, true));
    let snap = state.last_handoff.as_ref().expect("replaced handoff");
    assert_eq!(snap.target_model, "gemini-2.5-custom");
    assert_eq!(
        snap.audit.source_harness, "claude",
        "abandoned intermediate switch must preserve original source harness A -> C"
    );
    assert_eq!(snap.audit.target_harness, "gemini");
    assert_eq!(state.usage_ledger.switch_count(), 0);

    // Deliver on C -> exactly 1 switch attributed to (gemini, gemini-2.5-custom).
    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    tx.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
        acp_session_id: None,
        harness: "gemini".into(),
        text: "delivered".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        usage: Some(TurnUsage {
            tokens: TokenTotals {
                input_tokens: 500,
                output_tokens: 100,
                cached_input_tokens: 0,
                cache_creation_input_tokens: 0,
            },
            context_used: Some(600),
            window_tokens: Some(128_000),
            accounting: None,
        }),
    })))
    .unwrap();
    state.poll_worker();
    assert_eq!(state.usage_ledger.switch_count(), 1);
    let gemini_bucket = state
        .usage_ledger
        .bucket_for("gemini", "gemini-2.5-custom")
        .expect("handoff and turn attributed to exact chosen model");
    assert_eq!(gemini_bucket.handoff_count, 1);
    assert_eq!(gemini_bucket.turns, 1);
    assert!(
        state
            .usage_ledger
            .bucket_for("codex", "gpt-5-custom-explicit")
            .is_none(),
        "abandoned switch B must not create a bucket"
    );

    // `/swap claude` followed by same-harness model change before sending updates queued target_model.
    state.handle_slash("swap claude");
    state.apply_model_choice(model_choice("claude", "claude-opus-4-1", None, true));
    assert_eq!(
        state.last_handoff.as_ref().unwrap().target_model,
        "claude-opus-4-1"
    );

    // `/fork` and `switch_tree_branch` isolate usage_ledger per branch tab.
    state.handle_slash("fork alt");
    assert!(
        state.usage_ledger.is_empty(),
        "/fork must start new branch tab with clean usage_ledger"
    );
    assert!(state.last_handoff.is_none());
    switch_tree_branch(&mut state, 0);
    assert_eq!(
        state.usage_ledger.switch_count(),
        1,
        "switching back to original branch restores its usage_ledger"
    );

    // `switch_workspace_dir` isolates usage_ledger across workspace/tab switches.
    let other_dir = std::env::temp_dir().join(format!("morpheus-inv-ua6-wt-{}", new_req_id()));
    std::fs::create_dir_all(&other_dir).unwrap();
    state.switch_workspace_dir(other_dir.clone(), "wt-other".into());
    assert!(
        state.usage_ledger.is_empty(),
        "switch_workspace_dir must reset usage_ledger"
    );
    assert!(state.last_handoff.is_none());
    assert!(state.context_usage.is_none());

    // `apply_resume_session` isolates usage_ledger when resuming another session.
    state
        .usage_ledger
        .record_turn("claude", "claude-sonnet-4-5", None);
    assert!(!state.usage_ledger.is_empty());
    let transcript = dir.join("resume-tab.jsonl");
    std::fs::write(&transcript, "").unwrap();
    let session = morpheus_runtime::ResumableSession {
        is_child: false,
        id: "other-tab".into(),
        source: morpheus_runtime::SessionSource::MorpheusTab,
        source_label: "morpheus/other-tab".into(),
        title: "other".into(),
        excerpt: String::new(),
        path: transcript,
        updated_unix_ms: 0,
        turns: 0,
        lineage: None,
        workspace: None,
        opening_prompt: String::new(),
        latest_prompt: String::new(),
        verified_marks: 0,
    };
    state.apply_resume_session(session);
    assert!(
        state.usage_ledger.is_empty(),
        "/resume must isolate usage_ledger"
    );

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&other_dir);
}

#[test]
fn inv_hr_5_failed_cancelled_and_shell_turns_never_mark_handoff_delivered() {
    let dir = std::env::temp_dir().join(format!("morpheus-inv-hr5-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.harness = "claude".into();
    state.model = "claude-sonnet-4-5".into();
    state.entries.push(EntryKind::User {
        text: "preserve handoff on failure".into(),
        expanded: None,
    });

    state.handle_slash("swap codex");
    assert!(!state.last_handoff.as_ref().unwrap().delivered);
    let queued_payload = state.resumed_context.clone().expect("queued wire block");

    // 1) WorkerResult::Error with in-flight pending_handoff restores resumed_context and keeps delivered=false.
    state.pending_handoff = state.resumed_context.take();
    let (tx_err, rx_err) = mpsc::channel();
    state.worker_rx = Some(rx_err);
    tx_err
        .send(WorkerMsg::Finished(Box::new(WorkerResult::Error(
            "transport crashed".into(),
        ))))
        .unwrap();
    state.poll_worker();
    assert_eq!(
        state.resumed_context.as_deref(),
        Some(queued_payload.as_str())
    );
    assert!(!state.last_handoff.as_ref().unwrap().delivered);
    assert_eq!(state.usage_ledger.switch_count(), 0);

    // 2) Terminated footer (`terminated`) restores handoff and does not record switch.
    state.pending_handoff = state.resumed_context.take();
    let (tx_term, rx_term) = mpsc::channel();
    state.worker_rx = Some(rx_term);
    tx_term
        .send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
            acp_session_id: None,
            harness: "codex".into(),
            text: "killed".into(),
            tools: Vec::new(),
            footer: "terminated by signal".into(),
            usage: None,
        })))
        .unwrap();
    state.poll_worker();
    assert_eq!(
        state.resumed_context.as_deref(),
        Some(queued_payload.as_str())
    );
    assert!(!state.last_handoff.as_ref().unwrap().delivered);
    assert_eq!(state.usage_ledger.switch_count(), 0);

    // 3) Shell `!cmd` (`harness: "$ ls"`) must NOT mark queued agent handoff delivered.
    let (tx_sh, rx_sh) = mpsc::channel();
    state.worker_rx = Some(rx_sh);
    tx_sh
        .send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
            acp_session_id: None,
            harness: "$ ls".into(),
            text: "README.md".into(),
            tools: Vec::new(),
            footer: "ok".into(),
            usage: None,
        })))
        .unwrap();
    state.poll_worker();
    assert!(!state.last_handoff.as_ref().unwrap().delivered);
    assert_eq!(state.usage_ledger.switch_count(), 0);

    // 4) Cancelled active turn restores pending_handoff and keeps delivered=false.
    state.pending_handoff = state.resumed_context.take();
    let (_tx_c, rx_c) = mpsc::channel();
    state.worker_rx = Some(rx_c);
    state.cancel_active_turn(false, "user cancelled");
    assert_eq!(
        state.resumed_context.as_deref(),
        Some(queued_payload.as_str())
    );
    assert!(!state.last_handoff.as_ref().unwrap().delivered);
    assert_eq!(state.usage_ledger.switch_count(), 0);

    // 5) Successful agent turn delivers handoff once.
    state.pending_handoff = state.resumed_context.take();
    let (tx_ok, rx_ok) = mpsc::channel();
    state.worker_rx = Some(rx_ok);
    tx_ok
        .send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
            acp_session_id: None,
            harness: "codex".into(),
            text: "ok".into(),
            tools: Vec::new(),
            footer: "ok".into(),
            usage: None,
        })))
        .unwrap();
    state.poll_worker();
    assert!(state.last_handoff.as_ref().unwrap().delivered);
    assert_eq!(state.usage_ledger.switch_count(), 1);

    // 6a) Later unrelated Turn 2 refusal (with no pending_handoff and no respawn)
    // must NOT flip Turn 1's already-delivered handoff back to false.
    assert!(state.pending_handoff.is_none());
    let (tx_ref, rx_ref) = mpsc::channel();
    state.worker_rx = Some(rx_ref);
    tx_ref
        .send(WorkerMsg::Finished(Box::new(WorkerResult::Refused {
            reason: morpheus_core::RefusalReason::StalePolicy,
            detail: "stale epoch".into(),
            ledger: None,
        })))
        .unwrap();
    state.poll_worker();
    assert!(
        state.last_handoff.as_ref().unwrap().delivered,
        "unrelated later turn failure without respawn must not revert an already-delivered handoff"
    );
    assert_eq!(state.usage_ledger.switch_count(), 1);

    // 6b) Transport error on a dead warm Codex slot legitimately queues a fresh
    // codex -> codex respawn handoff (delivered == false) without inflating switch_count.
    let (tx_err2, rx_err2) = mpsc::channel();
    state.worker_rx = Some(rx_err2);
    tx_err2
        .send(WorkerMsg::Finished(Box::new(WorkerResult::Error(
            "later turn crashed warm codex".into(),
        ))))
        .unwrap();
    state.poll_worker();
    let respawn = state.last_handoff.as_ref().unwrap();
    assert_eq!(respawn.audit.source_harness, "codex");
    assert_eq!(respawn.audit.target_harness, "codex");
    assert!(!respawn.delivered);
    assert_eq!(state.usage_ledger.switch_count(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inv_ua_6_quota_failover_after_undelivered_switch_reattributes_to_target_c_normal_and_naked() {
    // Part A: normal handoff mode. Undelivered claude -> codex switch fails with quota
    // error, restore_pending_handoff puts the stale claude->codex block back into
    // resumed_context, and quota failover to C (morpheus) must re-queue claude -> morpheus
    // with morpheus's target model instead of reusing the stale codex handoff.
    let dir = std::env::temp_dir().join(format!("morpheus-inv-ua6-failover-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.auto_failover = true;
    state.naked_mode = false;
    state.harness = "claude".into();
    state.model = "claude-sonnet-4-6".into();
    state.entries.push(EntryKind::User {
        text: "implement parser fix".into(),
        expanded: None,
    });
    state.entries.push(EntryKind::Assistant {
        harness: "claude".into(),
        text: "working on parser".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });
    state.last_prompt = Some("continue fixing parser".into());

    state.handle_slash("swap codex");
    let before = state.last_handoff.as_ref().expect("queued codex handoff");
    assert_eq!(before.audit.source_harness, "claude");
    assert_eq!(before.audit.target_harness, "codex");
    assert!(!before.delivered);

    // Simulate in-flight turn on codex failing with quota error -> restore_pending_handoff.
    state.pending_handoff = state.resumed_context.take();
    state.restore_pending_handoff();
    assert!(state.resumed_context.is_some());

    // Fail over from codex to target C (morpheus).
    let dispatch = state.prepare_quota_failover_to("codex", "morpheus");
    assert!(dispatch.is_some(), "quota failover should prepare retry");
    assert_eq!(state.harness, "morpheus");
    let expected_model = state.model.clone();
    let re_queued = state
        .last_handoff
        .as_ref()
        .expect("re-queued handoff for target C");
    assert_eq!(
        re_queued.audit.source_harness, "claude",
        "original source_harness must be preserved across failover"
    );
    assert_eq!(re_queued.audit.target_harness, "morpheus");
    assert_eq!(re_queued.target_model, expected_model);
    assert!(!re_queued.delivered);
    assert!(
        state
            .resumed_context
            .as_deref()
            .is_some_and(|ctx| ctx.contains("morpheus")),
        "resumed_context must carry the re-queued handoff targeting morpheus"
    );

    // Deliver on morpheus: usage_ledger must attribute handoff + turn to (morpheus, expected_model)
    // and never to abandoned codex.
    state.pending_handoff = state.resumed_context.take();
    let (tx_ok, rx_ok) = mpsc::channel();
    state.worker_rx = Some(rx_ok);
    tx_ok
        .send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
            acp_session_id: None,
            harness: "morpheus".into(),
            text: "fixed".into(),
            tools: Vec::new(),
            footer: "ok · 0.3s · seq 1".into(),
            usage: Some(TurnUsage {
                tokens: TokenTotals {
                    input_tokens: 500,
                    output_tokens: 100,
                    cached_input_tokens: 0,
                    cache_creation_input_tokens: 0,
                },
                context_used: Some(600),
                window_tokens: Some(128_000),
                accounting: None,
            }),
        })))
        .unwrap();
    state.poll_worker();
    assert_eq!(state.usage_ledger.switch_count(), 1);
    assert_eq!(state.usage_ledger.buckets().len(), 1);
    let bucket = state
        .usage_ledger
        .bucket_for("morpheus", &expected_model)
        .expect("single bucket on target C");
    assert_eq!(bucket.turns, 1);
    assert_eq!(bucket.handoff_count, 1);
    assert!(
        state
            .usage_ledger
            .buckets()
            .iter()
            .all(|b| b.harness != "codex"),
        "abandoned codex harness must not receive handoff or usage attribution"
    );

    // Part B: naked_mode. Failover replaces resumed_context with a verbatim naked dump
    // and must clear any stale undelivered last_handoff so abandoned codex is never recorded.
    let dir_n = std::env::temp_dir().join(format!("morpheus-inv-ua6-naked-{}", new_req_id()));
    std::fs::create_dir_all(&dir_n).unwrap();
    let (_app_n, _engine_n, mut naked_state) = plan_test_state(&dir_n);
    naked_state.auto_failover = true;
    naked_state.harness = "claude".into();
    naked_state.model = "claude-sonnet-4-6".into();
    naked_state.entries.push(EntryKind::User {
        text: "debug flaky test".into(),
        expanded: None,
    });
    naked_state.entries.push(EntryKind::Assistant {
        harness: "claude".into(),
        text: "inspecting".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });
    naked_state.last_prompt = Some("finish debugging".into());

    naked_state.handle_slash("swap codex");
    assert!(naked_state.last_handoff.is_some());
    naked_state.naked_mode = true;
    naked_state.pending_handoff = naked_state.resumed_context.take();
    naked_state.restore_pending_handoff();

    let naked_dispatch = naked_state.prepare_quota_failover_to("codex", "morpheus");
    assert!(naked_dispatch.is_some());
    assert_eq!(naked_state.harness, "morpheus");
    assert!(
        naked_state.last_handoff.is_none(),
        "naked_mode failover must clear stale undelivered last_handoff"
    );
    assert!(
        naked_state
            .resumed_context
            .as_deref()
            .is_some_and(|ctx| ctx.contains("debug flaky test") && ctx.contains("morpheus")),
        "naked_mode failover must populate verbatim dump for target C"
    );

    naked_state.pending_handoff = naked_state.resumed_context.take();
    let (tx_n, rx_n) = mpsc::channel();
    naked_state.worker_rx = Some(rx_n);
    tx_n.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
        acp_session_id: None,
        harness: "morpheus".into(),
        text: "done".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        usage: Some(TurnUsage {
            tokens: TokenTotals {
                input_tokens: 300,
                output_tokens: 50,
                cached_input_tokens: 0,
                cache_creation_input_tokens: 0,
            },
            context_used: Some(350),
            window_tokens: None,
            accounting: None,
        }),
    })))
    .unwrap();
    naked_state.poll_worker();
    assert_eq!(
        naked_state.usage_ledger.switch_count(),
        0,
        "stale undelivered handoff must not be recorded after naked dump replacement"
    );
    assert!(naked_state
        .usage_ledger
        .buckets()
        .iter()
        .all(|b| b.harness != "codex"));

    // Also verify /swap in naked_mode clears undelivered last_handoff when replacing with a dump.
    naked_state.handle_slash("swap claude");
    assert!(
        naked_state.last_handoff.is_none(),
        "/swap in naked_mode must clear undelivered last_handoff after replacing with naked dump"
    );
    assert!(naked_state.resumed_context.is_some());

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir_n);
}

#[test]
fn inv_ua_1_draw_top_bar_renders_ctx_and_tok_spans_with_exact_alignment() {
    use ratatui::backend::TestBackend;

    let dir = std::env::temp_dir().join(format!("morpheus-inv-ua1-topbar-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.harness = "codex".into();
    state.model = "gpt-5-codex".into();
    state.context_usage = Some(morpheus_runtime::ContextUsage {
        input_tokens: 19_000,
        output_tokens: 0,
        cached_input_tokens: 0,
        cache_creation_input_tokens: 0,
        total_tokens: 19_000,
        window_tokens: Some(128_000),
        thread_total: None,
    });
    state.usage_ledger.record_turn(
        "codex",
        "gpt-5-codex",
        Some(TurnUsage {
            tokens: TokenTotals {
                input_tokens: 1_000,
                output_tokens: 200,
                cached_input_tokens: 0,
                cache_creation_input_tokens: 0,
            },
            context_used: Some(19_000),
            window_tokens: Some(128_000),
            accounting: Some(morpheus_runtime::InputTokenAccounting::CacheInclusive),
        }),
    );

    let p = TuiPalette::morpheus();
    let width: u16 = 160;
    let backend = TestBackend::new(width, 1);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|frame| {
        let area = frame.area();
        draw_top_bar(frame, area, &mut state, &p);
    })
    .unwrap();

    let buf = term.backend().buffer();
    let mut row = String::new();
    for x in 0..width {
        row.push_str(buf[(x, 0)].symbol());
    }
    let mark_glyph = match state.mark {
        MarkState::Marked => "✓",
        MarkState::Pending => "○",
        MarkState::VerificationFailed => "✗",
    };
    let expected_right = format!(
        "ctx 19.0k/128.0k · 1.2k tok · {mark_glyph} {} · {} ",
        theme::mark_label(state.mark),
        p.name,
    );
    assert!(
        row.contains("ctx 19.0k/128.0k"),
        "top bar must render context usage span:\n{row}"
    );
    assert!(
        row.contains("1.2k tok"),
        "top bar must render session token total span:\n{row}"
    );
    assert!(
        row.ends_with(&expected_right),
        "right-aligned top bar spans must align flush to the right edge.\nexpected suffix: {expected_right:?}\nactual row:      {row:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inv_hr_5_compact_turn_failure_preserves_prior_delivered_switch_handoff() {
    let dir = std::env::temp_dir().join(format!("morpheus-inv-hr5-compact-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.harness = "claude".into();
    state.model = "claude-sonnet-4-6".into();
    state.entries.push(EntryKind::User {
        text: "first user message".into(),
        expanded: None,
    });
    state.entries.push(EntryKind::Assistant {
        harness: "claude".into(),
        text: "first assistant reply".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });

    // 1) /swap codex -> successful turn delivers & records the switch handoff.
    state.handle_slash("swap codex");
    state.pending_handoff = state.resumed_context.take();
    let (tx_ok, rx_ok) = mpsc::channel();
    state.worker_rx = Some(rx_ok);
    tx_ok
        .send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
            acp_session_id: None,
            harness: "codex".into(),
            text: "codex reply".into(),
            tools: Vec::new(),
            footer: "ok".into(),
            usage: None,
        })))
        .unwrap();
    state.poll_worker();
    assert!(state.last_handoff.as_ref().unwrap().delivered);
    assert!(state.last_handoff.as_ref().unwrap().recorded_in_usage);
    assert_eq!(state.usage_ledger.switch_count(), 1);

    // 2) /compact arms a new compacted resumed_context while last_handoff stays delivered.
    state.handle_slash("compact focus on parser");
    let compacted = state
        .resumed_context
        .clone()
        .expect("/compact must queue compacted context");

    // 3) Later turn carrying compacted context fails or is cancelled.
    state.pending_handoff = state.resumed_context.take();
    let (_tx_c, rx_c) = mpsc::channel();
    state.worker_rx = Some(rx_c);
    state.cancel_active_turn(false, "user cancelled compacted turn");
    assert_eq!(
        state.resumed_context.as_deref(),
        Some(compacted.as_str()),
        "compacted context must still be restored for retry"
    );
    assert!(
        state.last_handoff.as_ref().unwrap().delivered,
        "failing/cancelling a later /compact turn must not revert prior delivered switch handoff"
    );
    assert_eq!(state.usage_ledger.switch_count(), 1);

    // Also test WorkerResult::Error path on the compacted turn.
    state.pending_handoff = state.resumed_context.take();
    let (tx_err, rx_err) = mpsc::channel();
    state.worker_rx = Some(rx_err);
    tx_err
        .send(WorkerMsg::Finished(Box::new(WorkerResult::Error(
            "compact turn failed".into(),
        ))))
        .unwrap();
    state.poll_worker();
    assert_eq!(state.resumed_context.as_deref(), Some(compacted.as_str()));
    assert!(
        state.last_handoff.as_ref().unwrap().delivered,
        "error on later /compact turn must keep prior switch handoff delivered == true"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inv_ua_6_apply_role_binding_updates_undelivered_handoff_target_model_on_same_harness() {
    let dir = std::env::temp_dir().join(format!("morpheus-inv-ua6-role-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.harness = "codex".into();
    state.model = "gpt-5-codex".into();
    state.entries.push(EntryKind::User {
        text: "review architecture".into(),
        expanded: None,
    });

    // Switch to claude (non-restarting on model change), creating an undelivered handoff.
    state.handle_slash("swap claude");
    let initial = state.last_handoff.as_ref().expect("queued claude handoff");
    assert_eq!(initial.audit.source_harness, "codex");
    assert_eq!(initial.audit.target_harness, "claude");
    assert!(!initial.delivered);

    // Before sending a turn, switch role binding to a different model on the same harness (claude).
    let binding = RoleBinding {
        harness: "claude".into(),
        model: "claude-opus-4-6".into(),
        model_tier: "frontier".into(),
        provider: None,
        base_url: None,
        api_key_env: None,
    };
    state.apply_role_binding(&binding);
    let updated = state.last_handoff.as_ref().expect("still queued");
    assert_eq!(updated.audit.source_harness, "codex");
    assert_eq!(updated.audit.target_harness, "claude");
    assert_eq!(
        updated.target_model, "claude-opus-4-6",
        "apply_role_binding on non-restarting same harness must sync undelivered handoff target_model"
    );
    assert!(!updated.delivered);

    // Complete the turn on claude: handoff and turn usage must land in one bucket.
    state.pending_handoff = state.resumed_context.take();
    let (tx_ok, rx_ok) = mpsc::channel();
    state.worker_rx = Some(rx_ok);
    tx_ok
        .send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
            acp_session_id: None,
            harness: "claude".into(),
            text: "looks good".into(),
            tools: Vec::new(),
            footer: "ok".into(),
            usage: Some(TurnUsage {
                tokens: TokenTotals {
                    input_tokens: 800,
                    output_tokens: 150,
                    cached_input_tokens: 0,
                    cache_creation_input_tokens: 0,
                },
                context_used: Some(950),
                window_tokens: Some(200_000),
                accounting: None,
            }),
        })))
        .unwrap();
    state.poll_worker();

    assert_eq!(state.usage_ledger.buckets().len(), 1);
    let bucket = state
        .usage_ledger
        .bucket_for("claude", "claude-opus-4-6")
        .expect("single combined bucket for handoff + turn");
    assert_eq!(bucket.turns, 1);
    assert_eq!(bucket.handoff_count, 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ask_and_btw_slash_commands_open_isolated_overlay_without_mutating_main_state() {
    let dir = std::env::temp_dir().join(format!("morpheus-ask-open-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    state.entries.push(EntryKind::User {
        text: "main conversation turn".into(),
        expanded: None,
    });
    state.last_prompt = Some("main conversation turn".into());
    let entries_before = state.entries.len();

    // `/ask` opens overlay without mutating main transcript or last_prompt.
    state.handle_slash("ask");
    assert!(state.ask_overlay.is_some());
    assert_eq!(state.entries.len(), entries_before);
    assert_eq!(state.last_prompt.as_deref(), Some("main conversation turn"));

    // Esc closes idle overlay.
    handle_key(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(state.ask_overlay.is_none());

    // `/btw` aliases to `/ask`.
    state.handle_slash("btw");
    assert!(state.ask_overlay.is_some());
    assert_eq!(state.entries.len(), entries_before);
    state.ask_overlay = None;

    // `alt+?` keybinding opens `/ask` overlay when bound to `app.ask`.
    state.keymap = morpheus_runtime::keybindings::Keymap::parse(
        r#"[{"key":"alt+?","command":"app.ask","when":"!modalOpen"}]"#,
    )
    .unwrap();
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('?'), KeyModifiers::ALT),
    );
    assert!(state.ask_overlay.is_some());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ask_overlay_proposal_card_renders_gates_fix_and_hands_off_to_bug_pane() {
    let dir = std::env::temp_dir().join(format!("morpheus-ask-proposal-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    state.handle_slash("ask");
    let raw_reply = "Found a bug in slash menu rendering.\n\n\
```morpheus-bug-proposal\n\
{\"title\":\"Fix slash menu crash\",\"summary\":\"Panics on empty query\",\"area\":\"tui\",\"repro\":\"Press / then Enter\",\"files\":[\"morpheus-cli/src/tui/mod.rs\"]}\n\
```\n";
    state
        .ask_overlay
        .as_mut()
        .expect("ask overlay should open")
        .apply_completed_reply(
            "why does slash menu crash?".into(),
            raw_reply.into(),
            Some("morpheus · read-only · 0.2s".into()),
            false,
        );

    let backend = ratatui::backend::TestBackend::new(110, 32);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| draw(frame, &mut state)).unwrap();
    let buf = terminal.backend().buffer();
    let rendered: String = (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered.contains("Fix slash menu crash"),
        "proposal card should render in TUI frame:\n{rendered}"
    );
    assert!(state.hit_map.modal_rect.is_some());

    // Pressing `f` opens the opt-in confirmation gate WITHOUT spawning any fix job.
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE),
    );
    assert!(state.ask_overlay.as_ref().unwrap().confirm_fix.is_some());
    assert!(state.ask_fix_job.is_none());

    // Pressing `Esc` cancels confirmation with zero side effects.
    handle_key(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(state.ask_overlay.as_ref().unwrap().confirm_fix.is_none());
    assert!(state.ask_fix_job.is_none());

    // Pressing `b` hands off cleanly to `state.report_pane` and closes `ask_overlay`.
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE),
    );
    assert!(state.ask_overlay.is_none());
    let report = state
        .report_pane
        .as_ref()
        .expect("report_pane should open on /bug handoff");
    assert!(
        report.body.contains("Fix slash menu crash")
            || report.title.contains("Fix slash menu crash"),
        "report pane should carry proposal details: title={} body={}",
        report.title,
        report.body
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn closing_ask_overlay_cancels_in_flight_flag_and_snapshot_bounds_turns() {
    let dir = std::env::temp_dir().join(format!("morpheus-ask-snap-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    // Seed 20 oversized main turns to verify AskSessionSnapshot enforces turn/byte caps.
    for i in 0..20 {
        state.entries.push(EntryKind::User {
            text: format!("user-turn-{i}-{}", "a".repeat(2500)),
            expanded: None,
        });
    }
    state.harness = "morpheus".into();
    state.model = "test-frontier".into();

    let snap = ask_ui::build_ask_snapshot(&state);
    let build = morpheus_runtime::BuildInfo::current();
    assert_eq!(snap.meta.version, build.version);
    assert_eq!(snap.meta.git_short_sha, build.git_short_sha);
    assert_eq!(snap.meta.harness.as_deref(), Some("morpheus"));
    assert_eq!(snap.meta.model.as_deref(), Some("test-frontier"));
    assert!(snap.turns_truncated);
    assert!(snap.recent_turns.len() <= morpheus_runtime::MAX_ASK_RECENT_TURNS);
    let total_bytes: usize = snap
        .recent_turns
        .iter()
        .map(|t| t.role.len() + t.text.len())
        .sum();
    assert!(total_bytes <= morpheus_runtime::MAX_ASK_TURNS_TOTAL_BYTES);

    // Closing AskOverlay cancels its cancel_flag immediately via Drop.
    state.handle_slash("ask");
    let flag = Arc::clone(&state.ask_overlay.as_ref().unwrap().cancel_flag);
    assert!(!flag.load(Ordering::Relaxed));
    state.ask_overlay = None;
    assert!(flag.load(Ordering::Relaxed));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn handle_mouse_respects_modal_z_order_above_ask_overlay() {
    let dir = std::env::temp_dir().join(format!("morpheus-ask-zorder-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    state.handle_slash("ask");
    {
        let overlay = state.ask_overlay.as_mut().expect("ask overlay should open");
        overlay.last_max_scroll = 50;
        overlay.scroll = 20;
        overlay.auto_scroll = false;
    }
    state.hit_map.modal_rect = Some(Rect::new(10, 5, 40, 20));

    let click_outside = crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };
    let scroll_up = crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::ScrollUp,
        column: 20,
        row: 10,
        modifiers: KeyModifiers::NONE,
    };

    // 1. With approval_modal open on top, clicks and scrolls must NOT dismiss or scroll ask_overlay.
    state.approval_modal = Some(ApprovalModal {
        request: morpheus_runtime::AcpPermissionRequest {
            title: "Run tool".into(),
            tool_name: Some("bash".into()),
            tool_kind: Some("execute".into()),
            options: Vec::new(),
        },
        selected: 0,
        reply: None,
    });
    assert!(!handle_mouse(&mut state, click_outside));
    assert!(state.ask_overlay.is_some());
    assert!(!handle_mouse(&mut state, scroll_up));
    assert_eq!(state.ask_overlay.as_ref().unwrap().scroll, 20);
    state.approval_modal = None;

    // 2. With report_pane open on top, clicks and scrolls must NOT dismiss or scroll ask_overlay.
    state.open_issue_report(IssueKind::Bug, "test report above ask");
    assert!(state.report_pane.is_some());
    assert!(!handle_mouse(&mut state, click_outside));
    assert!(state.ask_overlay.is_some());
    assert!(!handle_mouse(&mut state, scroll_up));
    assert_eq!(state.ask_overlay.as_ref().unwrap().scroll, 20);
    state.report_pane = None;

    // 3. Once higher-priority modals close, ask_overlay receives scroll and outside-click dismiss.
    assert!(handle_mouse(&mut state, scroll_up));
    assert_eq!(state.ask_overlay.as_ref().unwrap().scroll, 17);
    assert!(handle_mouse(&mut state, click_outside));
    assert!(state.ask_overlay.is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

fn rename_test_state(workspace_dir: &Path, state_dir: &Path, tab: &str, harness: &str) -> TuiState {
    let app = App {
        dir: workspace_dir.to_path_buf(),
        tab: tab.to_string(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: Some(PermissionPosture::Ask),
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open(state_dir, "testhost", tab).unwrap();
    let mut state = TuiState::new(
        &app,
        &engine,
        Some("free".to_string()),
        Some(harness.to_string()),
        None,
        None,
    )
    .unwrap();
    state.state_dir = state_dir.to_path_buf();
    state.host = "testhost".into();
    state.tab = tab.to_string();
    state.harness = harness.to_string();
    state.clear_entries();
    state
}

fn append_test_ledger_row(state_dir: &Path, host: &str, tab: &str, req_id: &str) {
    let ledger = morpheus_runtime::SightLedger::open(state_dir.join("logs"), host, tab).unwrap();
    ledger
        .append(morpheus_runtime::LedgerRow::response_observed(
            req_id, "claude", 1,
        ))
        .unwrap();
}

fn init_test_git_repo(dir: &Path) {
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init"]);
    run(&["config", "user.name", "Morpheus Test"]);
    run(&["config", "user.email", "test@morpheus.local"]);
    std::fs::write(dir.join("README.md"), "initial\n").unwrap();
    run(&["add", "README.md"]);
    run(&["commit", "-m", "initial"]);
}

#[test]
fn tab_rename_preserves_full_history_acp_id_ledger_chain_and_removes_ghost() {
    let root = std::env::temp_dir().join(format!("morpheus-rename-full-{}", new_req_id()));
    let workspace = root.join("workspace");
    let state_dir = root.join("state");
    let home = root.join("home");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    let mut state = rename_test_state(&workspace, &state_dir, "alpha", "claude");
    state.drafts.insert(
        draft_key(&workspace, "alpha"),
        DraftState {
            text: "unsent draft".into(),
            images: Vec::new(),
            pasted_blocks: Vec::new(),
        },
    );

    // Pre-rename ledger row + async visual transcript turns (with acp_session_id).
    // Flush the user turn before recording the assistant reply (matching real
    // turn sequencing), while leaving the assistant write in-flight across `/name`.
    append_test_ledger_row(&state_dir, "testhost", "alpha", "req-pre");
    state.record_visual_transcript(
        PreviewRole::User,
        None,
        None,
        "pre-rename prompt 1".into(),
        Vec::new(),
        None,
        None,
    );
    flush_transcript_writes();
    state.record_visual_transcript(
        PreviewRole::Assistant,
        Some("claude".into()),
        Some("acp-conv-42".into()),
        "pre-rename reply 1".into(),
        Vec::new(),
        Some("ok".into()),
        None,
    );

    // Rename without manually flushing the assistant write first: `/name` must flush.
    state.handle_slash("name beta");
    assert_eq!(state.tab, "beta");
    assert_eq!(
        state
            .drafts
            .get(&draft_key(&workspace, "beta"))
            .map(|d| d.text.as_str()),
        Some("unsent draft")
    );
    assert!(!state.drafts.contains_key(&draft_key(&workspace, "alpha")));

    // Post-rename ledger row + async visual transcript turns.
    append_test_ledger_row(&state_dir, "testhost", "beta", "req-post");
    state.record_visual_transcript(
        PreviewRole::User,
        None,
        None,
        "post-rename prompt 2".into(),
        Vec::new(),
        None,
        None,
    );
    flush_transcript_writes();
    state.record_visual_transcript(
        PreviewRole::Assistant,
        Some("claude".into()),
        Some("acp-conv-42".into()),
        "post-rename reply 2".into(),
        Vec::new(),
        Some("ok".into()),
        None,
    );
    flush_transcript_writes();

    // Old files must be gone; discovery must show `beta` and no ghost `alpha`.
    assert!(!morpheus_runtime::morpheus_transcript_path(&state_dir, "testhost", "alpha").exists());
    assert!(!morpheus_ledger_path(&state_dir, "testhost", "alpha").exists());
    let mut discovered = Vec::new();
    morpheus_runtime::discover_resumable_sessions_streaming_with_home(
        &state_dir,
        "testhost",
        Some(&home),
        |s| {
            discovered.push(s);
            true
        },
    );
    assert!(discovered
        .iter()
        .any(|s| s.source == SessionSource::MorpheusTab && s.id == "beta"));
    assert!(!discovered
        .iter()
        .any(|s| s.source == SessionSource::MorpheusTab && s.id == "alpha"));

    // SightLedger hash chain must remain valid across pre + post rename rows.
    let ledger =
        morpheus_runtime::SightLedger::open(state_dir.join("logs"), "testhost", "beta").unwrap();
    let chain = ledger.verify_chain().unwrap();
    assert!(chain.verified);
    assert_eq!(chain.rows, 2);

    // Reopen via restore_tab_history -> all 4 turns replayed in exact order.
    let mut reopened = rename_test_state(&workspace, &state_dir, "beta", "claude");
    reopened.restore_tab_history();
    let replayed: Vec<(&str, &str)> = reopened
        .entries
        .iter()
        .filter_map(|e| match e {
            EntryKind::ReplayedUser { text, .. } => Some(("user", text.as_str())),
            EntryKind::ReplayedAssistant { text, .. } => Some(("assistant", text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        replayed,
        vec![
            ("user", "pre-rename prompt 1"),
            ("assistant", "pre-rename reply 1"),
            ("user", "post-rename prompt 2"),
            ("assistant", "post-rename reply 2"),
        ]
    );

    // Reopen via apply_resume_session -> replays all 4 turns and preserves acp_session_id.
    let beta_session = discovered
        .into_iter()
        .find(|s| s.source == SessionSource::MorpheusTab && s.id == "beta")
        .unwrap();
    let replay =
        extract_conversation_replay(&beta_session.path, SessionSource::MorpheusTab).unwrap();
    assert_eq!(
        beta_session.acp_session_id("claude", replay.messages.last()),
        Some("acp-conv-42")
    );

    let mut resumed = rename_test_state(&workspace, &state_dir, "other", "claude");
    resumed.apply_resume_session(beta_session);
    assert_eq!(resumed.tab, "beta");
    assert_eq!(
        resumed
            .resumed_meta
            .as_ref()
            .map(|m| m.session_label.as_str()),
        Some("morpheus/beta")
    );

    // A second `/rename gamma` must update resumed_meta and ContextBoundary labels & file_path.
    resumed.handle_slash("rename gamma");
    assert_eq!(resumed.tab, "gamma");
    assert_eq!(
        resumed
            .resumed_meta
            .as_ref()
            .map(|m| m.session_label.as_str()),
        Some("morpheus/gamma")
    );
    let expected_gamma_path = morpheus_ledger_path(&state_dir, "testhost", "gamma")
        .display()
        .to_string();
    let boundary = resumed.entries.iter().find_map(|e| match e {
        EntryKind::ContextBoundary {
            session_label,
            file_path,
            ..
        } => Some((session_label.as_str(), file_path.as_str())),
        _ => None,
    });
    assert_eq!(
        boundary,
        Some(("morpheus/gamma", expected_gamma_path.as_str()))
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn tab_rename_with_no_subsequent_turns_replays_pre_rename_turns_and_acp_id() {
    let root = std::env::temp_dir().join(format!("morpheus-rename-noturns-{}", new_req_id()));
    let workspace = root.join("workspace");
    let state_dir = root.join("state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();

    let mut state = rename_test_state(&workspace, &state_dir, "before", "claude");
    state.record_visual_transcript(
        PreviewRole::User,
        None,
        None,
        "only pre-rename prompt".into(),
        Vec::new(),
        None,
        None,
    );
    flush_transcript_writes();
    state.record_visual_transcript(
        PreviewRole::Assistant,
        Some("claude".into()),
        Some("acp-keep-99".into()),
        "only pre-rename reply".into(),
        Vec::new(),
        Some("done".into()),
        None,
    );

    state.handle_slash("name after");
    assert_eq!(state.tab, "after");

    // No subsequent turns at all; reopening `after` must replay everything + acp_session_id.
    let mut reopened = rename_test_state(&workspace, &state_dir, "after", "claude");
    let session = reopened.current_tab_resume_session();
    let replay = extract_conversation_replay(&session.path, SessionSource::MorpheusTab).unwrap();
    assert_eq!(replay.messages.len(), 2);
    assert_eq!(replay.messages[0].text, "only pre-rename prompt");
    assert_eq!(replay.messages[1].text, "only pre-rename reply");
    assert_eq!(
        session.acp_session_id("claude", replay.messages.last()),
        Some("acp-keep-99")
    );

    reopened.restore_tab_history();
    assert!(reopened.entries.iter().any(|e| matches!(
        e,
        EntryKind::ReplayedUser { text, .. } if text == "only pre-rename prompt"
    )));
    assert!(reopened.entries.iter().any(|e| matches!(
        e,
        EntryKind::ReplayedAssistant { text, .. } if text == "only pre-rename reply"
    )));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn tab_rename_refuses_collisions_and_handles_noop_and_busy_guard() {
    let root = std::env::temp_dir().join(format!("morpheus-rename-guards-{}", new_req_id()));
    let workspace = root.join("workspace");
    let state_dir = root.join("state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();

    let mut state = rename_test_state(&workspace, &state_dir, "alpha", "claude");
    state.drafts.insert(
        draft_key(&workspace, "alpha"),
        DraftState {
            text: "keep me".into(),
            images: Vec::new(),
            pasted_blocks: Vec::new(),
        },
    );
    morpheus_runtime::append_morpheus_transcript_turn(
        &state_dir,
        "testhost",
        "alpha",
        PreviewRole::User,
        None,
        "alpha turn",
    )
    .unwrap();

    // 1. No-op rename to same name.
    state.handle_slash("name alpha");
    assert_eq!(state.tab, "alpha");
    assert!(state
        .role_toast
        .as_deref()
        .is_some_and(|t| t.contains("already named alpha")));

    // 2. Collision against existing transcript on disk.
    morpheus_runtime::append_morpheus_transcript_turn(
        &state_dir,
        "testhost",
        "existing-tx",
        PreviewRole::User,
        None,
        "existing tx turn",
    )
    .unwrap();
    state.handle_slash("name existing-tx");
    assert_eq!(state.tab, "alpha");
    assert_eq!(
        state
            .drafts
            .get(&draft_key(&workspace, "alpha"))
            .map(|d| d.text.as_str()),
        Some("keep me")
    );
    assert!(morpheus_runtime::morpheus_transcript_path(&state_dir, "testhost", "alpha").is_file());
    assert!(
        std::fs::read_to_string(morpheus_runtime::morpheus_transcript_path(
            &state_dir,
            "testhost",
            "existing-tx"
        ))
        .unwrap()
        .contains("existing tx turn")
    );

    // 3. Collision against existing ledger-only tab on disk.
    append_test_ledger_row(&state_dir, "testhost", "existing-log", "req-existing");
    state.handle_slash("name existing-log");
    assert_eq!(state.tab, "alpha");
    assert!(morpheus_runtime::morpheus_transcript_path(&state_dir, "testhost", "alpha").is_file());
    assert!(
        !morpheus_runtime::morpheus_transcript_path(&state_dir, "testhost", "existing-log")
            .exists()
    );

    // 4. Collision against existing saved /tree branch.
    state.branches.push(SavedBranch {
        tab: "saved-branch".into(),
        entries: Vec::new(),
        archived_turns: 0,
        builtin_history_start: 0,
        builtin_delivered_context: None,
        usage_ledger: SessionUsageLedger::default(),
        context_usage: None,
        last_handoff: None,
        triage: TabTriageMeta::default(),
    });
    state.handle_slash("name saved-branch");
    assert_eq!(state.tab, "alpha");
    assert!(morpheus_runtime::morpheus_transcript_path(&state_dir, "testhost", "alpha").is_file());

    // 5. Busy guard refuses while is_busy().
    let (_tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    assert!(state.is_busy());
    state.handle_slash("name while-busy");
    assert_eq!(state.tab, "alpha");
    assert!(state.entries.iter().any(|e| matches!(
        e,
        EntryKind::System { body, .. }
            if body.contains("Finish or cancel the current request before renaming.")
    )));
    assert!(morpheus_runtime::morpheus_transcript_path(&state_dir, "testhost", "alpha").is_file());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn tab_rename_migrates_git_checkpoints() {
    let root = std::env::temp_dir().join(format!("morpheus-rename-gitcp-{}", new_req_id()));
    let repo = root.join("repo");
    let state_dir = root.join("state");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    init_test_git_repo(&repo);

    std::fs::write(repo.join("README.md"), "after edit\n").unwrap();
    let cp = morpheus_runtime::create_checkpoint(&repo, "alpha", "pre-rename edit").unwrap();

    let mut state = rename_test_state(&repo, &state_dir, "alpha", "claude");
    state.handle_slash("name beta");
    assert_eq!(state.tab, "beta");

    assert!(morpheus_runtime::list_checkpoints(&repo, "alpha")
        .unwrap()
        .is_empty());
    let moved = morpheus_runtime::list_checkpoints(&repo, "beta").unwrap();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].commit_oid, cp.commit_oid);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn foreign_resume_then_rename_seeds_full_history_without_clobbering_prior_tab() {
    let root = std::env::temp_dir().join(format!("morpheus-rename-foreign-{}", new_req_id()));
    let repo = root.join("repo");
    let state_dir = root.join("state");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    init_test_git_repo(&repo);

    // Unrelated prior Morpheus tab `main` has transcript, ledger, and git checkpoint.
    append_test_ledger_row(&state_dir, "testhost", "main", "req-main");
    morpheus_runtime::append_morpheus_transcript_turn(
        &state_dir,
        "testhost",
        "main",
        PreviewRole::User,
        None,
        "unrelated main turn",
    )
    .unwrap();
    std::fs::write(repo.join("README.md"), "main tab work\n").unwrap();
    let main_cp = morpheus_runtime::create_checkpoint(&repo, "main", "main cp").unwrap();

    // Create a foreign Claude session on disk and resume it in the TUI.
    let foreign_path = root.join("foreign-claude.jsonl");
    std::fs::write(
        &foreign_path,
        concat!(
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"foreign question 1\"}}\n",
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"foreign answer 1\"}]}}\n",
        ),
    )
    .unwrap();
    let foreign_session = ResumableSession {
        is_child: false,
        id: "claude-abc".into(),
        source: SessionSource::Claude,
        source_label: "claude-abc".into(),
        title: "foreign question 1".into(),
        excerpt: String::new(),
        path: foreign_path,
        updated_unix_ms: 0,
        turns: 2,
        lineage: None,
        workspace: None,
        opening_prompt: String::new(),
        latest_prompt: String::new(),
        verified_marks: 0,
    };

    let mut state = rename_test_state(&repo, &state_dir, "main", "claude");
    state.apply_resume_session(foreign_session);
    assert_eq!(state.tab, "main");
    assert!(state.is_foreign_resumed());

    // Simulate a live follow-up turn added after the foreign resume.
    state.push_entry(EntryKind::User {
        text: "live follow-up 2".into(),
        expanded: None,
    });
    state.push_entry(EntryKind::Assistant {
        harness: "claude".into(),
        text: "live answer 2".into(),
        tools: Vec::new(),
        footer: "done".into(),
        thought: None,
    });

    // Collision check on foreign rename must also refuse existing target tab.
    morpheus_runtime::append_morpheus_transcript_turn(
        &state_dir,
        "testhost",
        "taken",
        PreviewRole::User,
        None,
        "taken content",
    )
    .unwrap();
    state.handle_slash("name taken");
    assert_eq!(state.tab, "main");

    // Rename foreign-resumed conversation into a new tab `claude-work`.
    state.handle_slash("name claude-work");
    assert_eq!(state.tab, "claude-work");

    // Unrelated `main` files and git checkpoint must be completely untouched.
    assert!(morpheus_ledger_path(&state_dir, "testhost", "main").is_file());
    assert!(
        std::fs::read_to_string(morpheus_runtime::morpheus_transcript_path(
            &state_dir, "testhost", "main"
        ))
        .unwrap()
        .contains("unrelated main turn")
    );
    let main_cps = morpheus_runtime::list_checkpoints(&repo, "main").unwrap();
    assert_eq!(main_cps.len(), 1);
    assert_eq!(main_cps[0].commit_oid, main_cp.commit_oid);
    assert!(morpheus_runtime::list_checkpoints(&repo, "claude-work")
        .unwrap()
        .is_empty());

    // Reopening `claude-work` must replay the full foreign + live conversation.
    let mut reopened = rename_test_state(&repo, &state_dir, "claude-work", "claude");
    reopened.restore_tab_history();
    let replayed: Vec<(&str, &str)> = reopened
        .entries
        .iter()
        .filter_map(|e| match e {
            EntryKind::ReplayedUser { text, .. } => Some(("user", text.as_str())),
            EntryKind::ReplayedAssistant { text, .. } => Some(("assistant", text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        replayed,
        vec![
            ("user", "foreign question 1"),
            ("assistant", "foreign answer 1"),
            ("user", "live follow-up 2"),
            ("assistant", "live answer 2"),
        ]
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fork_copies_prefork_history_without_parent_acp_id_and_refuses_collisions() {
    let root = std::env::temp_dir().join(format!("morpheus-fork-history-{}", new_req_id()));
    let workspace = root.join("workspace");
    let state_dir = root.join("state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();

    let mut state = rename_test_state(&workspace, &state_dir, "origin", "claude");
    morpheus_runtime::record_session_lineage(
        &state_dir,
        "testhost",
        "origin",
        &morpheus_runtime::SessionLineage {
            parent_conversation_id: Some("root-tab".into()),
            agent_id: Some("origin".into()),
            task_id: None,
            run_id: None,
            role: Some("worker".into()),
        },
    )
    .unwrap();
    state.record_visual_transcript(
        PreviewRole::User,
        None,
        None,
        "shared pre-fork question".into(),
        Vec::new(),
        None,
        None,
    );
    flush_transcript_writes();
    state.record_visual_transcript(
        PreviewRole::Assistant,
        Some("claude".into()),
        Some("acp-parent-secret".into()),
        "shared pre-fork answer".into(),
        Vec::new(),
        Some("ok".into()),
        None,
    );
    state.push_entry(EntryKind::User {
        text: "shared pre-fork question".into(),
        expanded: None,
    });
    state.push_entry(EntryKind::Assistant {
        harness: "claude".into(),
        text: "shared pre-fork answer".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });

    // Collision against active tab name -> refused.
    state.handle_slash("fork origin");
    assert_eq!(state.tab, "origin");
    assert!(state.branches.is_empty());

    // Collision against existing tab on disk -> refused, existing tab untouched.
    morpheus_runtime::append_morpheus_transcript_turn(
        &state_dir,
        "testhost",
        "already-exists",
        PreviewRole::User,
        None,
        "do not append here",
    )
    .unwrap();
    state.handle_slash("fork already-exists");
    assert_eq!(state.tab, "origin");
    assert!(state.branches.is_empty());
    let existing_replay = extract_conversation_replay(
        &morpheus_ledger_path(&state_dir, "testhost", "already-exists"),
        SessionSource::MorpheusTab,
    )
    .unwrap();
    assert_eq!(existing_replay.messages.len(), 1);
    assert_eq!(existing_replay.messages[0].text, "do not append here");

    // Valid fork copies pre-fork transcript with acp_session_id cleared.
    state.handle_slash("fork branch-a");
    assert_eq!(state.tab, "branch-a");
    assert_eq!(state.branches.len(), 1);
    assert_eq!(state.branches[0].tab, "origin");

    // Collision against saved branch in self.branches -> refused.
    state.handle_slash("fork origin");
    assert_eq!(state.tab, "branch-a");

    // Verify forked transcript has pre-fork turns, NO parent acp_session_id, and NO child lineage.
    let fork_replay = extract_conversation_replay(
        &morpheus_ledger_path(&state_dir, "testhost", "branch-a"),
        SessionSource::MorpheusTab,
    )
    .unwrap();
    assert_eq!(fork_replay.messages.len(), 2);
    assert_eq!(fork_replay.messages[0].text, "shared pre-fork question");
    assert_eq!(fork_replay.messages[1].text, "shared pre-fork answer");
    assert_eq!(fork_replay.messages[1].acp_session_id, None);
    let raw_fork = std::fs::read_to_string(morpheus_runtime::morpheus_transcript_path(
        &state_dir, "testhost", "branch-a",
    ))
    .unwrap();
    assert!(!raw_fork.contains("session_lineage"));
    assert!(!raw_fork.contains("acp-parent-secret"));

    // Parent transcript remains untouched with its acp_session_id.
    let origin_replay = extract_conversation_replay(
        &morpheus_ledger_path(&state_dir, "testhost", "origin"),
        SessionSource::MorpheusTab,
    )
    .unwrap();
    assert_eq!(
        origin_replay.messages[1].acp_session_id.as_deref(),
        Some("acp-parent-secret")
    );

    let _ = std::fs::remove_dir_all(&root);
}

fn spawn_mock_acp_for_binding_test(
    dir: &Path,
    name: &str,
    supports_load_session: bool,
    new_session_id: &str,
) -> AcpSession {
    let script = dir.join(format!("{name}.py"));
    let caps = if supports_load_session {
        r#"{"loadSession": True}"#
    } else {
        "{}"
    };
    let body = format!(
        r#"import json, sys

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    method = req.get("method")
    if method == "initialize":
        emit({{"jsonrpc": "2.0", "id": rid, "result": {{"protocolVersion": 1, "agentCapabilities": {caps}}}}})
    elif method == "session/new":
        emit({{"jsonrpc": "2.0", "id": rid, "result": {{"sessionId": "{new_session_id}"}}}})
    elif method == "session/load":
        emit({{"jsonrpc": "2.0", "id": rid, "result": {{}}}})
"#
    );
    std::fs::write(&script, body).unwrap();
    AcpSession::spawn("python3", &[script.to_string_lossy().into_owned()], dir).unwrap()
}

#[test]
fn warm_acp_binding_blocks_empty_fallback_and_undelivered_non_native_but_stamps_loaded() {
    let root = std::env::temp_dir().join(format!("morpheus-acp-binding-{}", new_req_id()));
    let workspace = root.join("workspace");
    let state_dir = root.join("state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();

    // 1. Empty prewarmed WarmAcp (has_history = false) must NOT leak acp_session_id on !moved_transcript /name.
    let mut prewarm_state = rename_test_state(&workspace, &state_dir, "alpha", "agy");
    let prewarm_session =
        spawn_mock_acp_for_binding_test(&root, "mock_prewarm", false, "acp-prewarm-empty");
    *prewarm_state.warm_acp.lock().unwrap() = Some(WarmAcp {
        harness: "agy".into(),
        model: prewarm_state.model.clone(),
        needs_model: false,
        has_history: false,
        effort: None,
        permission: prewarm_state.permission,
        auth_epoch: 0,
        session: prewarm_session,
        last_thread_total: TokenTotals::default(),
    });
    prewarm_state.push_entry(EntryKind::User {
        text: "hello prewarm".into(),
        expanded: None,
    });
    prewarm_state.push_entry(EntryKind::Assistant {
        harness: "agy".into(),
        text: "hi prewarm".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });
    assert_eq!(prewarm_state.active_warm_acp_binding(), None);
    prewarm_state.handle_slash("name prewarm-renamed");
    assert_eq!(prewarm_state.tab, "prewarm-renamed");
    let prewarm_replay = extract_conversation_replay(
        &morpheus_ledger_path(&state_dir, "testhost", "prewarm-renamed"),
        SessionSource::MorpheusTab,
    )
    .unwrap();
    assert_eq!(prewarm_replay.messages.len(), 2);
    assert!(prewarm_replay
        .messages
        .iter()
        .all(|m| m.acp_session_id.is_none()));

    // 2. AcpResume::Unsupported fallback via WarmAcp::resume sets has_history = false and must NOT leak on foreign /name.
    let prev_unsupported = WarmAcp {
        harness: "agy".into(),
        model: prewarm_state.model.clone(),
        needs_model: false,
        has_history: true,
        effort: None,
        permission: prewarm_state.permission,
        auth_epoch: 0,
        session: spawn_mock_acp_for_binding_test(
            &root,
            "mock_unsupported",
            false,
            "acp-fallback-empty",
        ),
        last_thread_total: TokenTotals::default(),
    };
    let (unsupported_warm, outcome) = WarmAcp::resume(
        Some(prev_unsupported),
        "agy".into(),
        prewarm_state.model.clone(),
        prewarm_state.permission,
        None,
        &workspace,
        "acp-old-target",
    )
    .unwrap();
    assert_eq!(outcome, AcpResume::Unsupported);
    assert!(!unsupported_warm.has_history);

    let mut unsupported_state = rename_test_state(&workspace, &state_dir, "main", "agy");
    unsupported_state.resumed_meta = Some(ResumedSessionMeta {
        session_label: "agy/foreign-1".into(),
        turns: 2,
        tools: 0,
        source_bytes: 64,
        mode_label: "handoff fallback".into(),
        wire_payload_chars: 120,
        is_native: false,
        delivered: true,
    });
    *unsupported_state.warm_acp.lock().unwrap() = Some(unsupported_warm);
    unsupported_state.push_entry(EntryKind::ReplayedUser {
        text: "foreign q".into(),
        in_handoff: true,
    });
    unsupported_state.push_entry(EntryKind::ReplayedAssistant {
        harness: "agy".into(),
        text: "foreign a".into(),
        tools: Vec::new(),
        footer: String::new(),
        thought: None,
    });
    assert_eq!(unsupported_state.active_warm_acp_binding(), None);
    unsupported_state.handle_slash("name foreign-unsupported");
    assert_eq!(unsupported_state.tab, "foreign-unsupported");
    let unsupported_replay = extract_conversation_replay(
        &morpheus_ledger_path(&state_dir, "testhost", "foreign-unsupported"),
        SessionSource::MorpheusTab,
    )
    .unwrap();
    assert_eq!(unsupported_replay.messages.len(), 2);
    assert!(unsupported_replay
        .messages
        .iter()
        .all(|m| m.acp_session_id.is_none()));

    // 3. Undelivered non-native resumed_meta must block binding even if WarmAcp has_history = true.
    let mut undelivered_state = rename_test_state(&workspace, &state_dir, "main", "agy");
    undelivered_state.resumed_meta = Some(ResumedSessionMeta {
        session_label: "agy/foreign-2".into(),
        turns: 2,
        tools: 0,
        source_bytes: 64,
        mode_label: "sealed handoff".into(),
        wire_payload_chars: 120,
        is_native: false,
        delivered: false,
    });
    *undelivered_state.warm_acp.lock().unwrap() = Some(WarmAcp {
        harness: "agy".into(),
        model: undelivered_state.model.clone(),
        needs_model: false,
        has_history: true,
        effort: None,
        permission: undelivered_state.permission,
        auth_epoch: 0,
        session: spawn_mock_acp_for_binding_test(
            &root,
            "mock_undelivered",
            true,
            "acp-stale-history",
        ),
        last_thread_total: TokenTotals::default(),
    });
    undelivered_state.push_entry(EntryKind::ReplayedUser {
        text: "undelivered q".into(),
        in_handoff: true,
    });
    undelivered_state.push_entry(EntryKind::ReplayedAssistant {
        harness: "agy".into(),
        text: "undelivered a".into(),
        tools: Vec::new(),
        footer: String::new(),
        thought: None,
    });
    assert_eq!(undelivered_state.active_warm_acp_binding(), None);
    undelivered_state.handle_slash("name foreign-undelivered");
    assert_eq!(undelivered_state.tab, "foreign-undelivered");
    let undelivered_replay = extract_conversation_replay(
        &morpheus_ledger_path(&state_dir, "testhost", "foreign-undelivered"),
        SessionSource::MorpheusTab,
    )
    .unwrap();
    assert_eq!(undelivered_replay.messages.len(), 2);
    assert!(undelivered_replay
        .messages
        .iter()
        .all(|m| m.acp_session_id.is_none()));

    // 4. Loaded WarmAcp (has_history = true via AcpResume::Loaded) DOES stamp acp_session_id
    //    when the last entry is a matching Assistant turn (both foreign native resume and !moved_transcript /name).
    let prev_loaded = WarmAcp {
        harness: "agy".into(),
        model: prewarm_state.model.clone(),
        needs_model: false,
        has_history: false,
        effort: None,
        permission: prewarm_state.permission,
        auth_epoch: 0,
        session: spawn_mock_acp_for_binding_test(&root, "mock_loaded", true, "acp-initial-unused"),
        last_thread_total: TokenTotals::default(),
    };
    let (loaded_warm, loaded_outcome) = WarmAcp::resume(
        Some(prev_loaded),
        "agy".into(),
        prewarm_state.model.clone(),
        prewarm_state.permission,
        None,
        &workspace,
        "acp-loaded-77",
    )
    .unwrap();
    assert_eq!(loaded_outcome, AcpResume::Loaded);
    assert!(loaded_warm.has_history);

    let mut loaded_state = rename_test_state(&workspace, &state_dir, "main", "agy");
    loaded_state.resumed_meta = Some(ResumedSessionMeta {
        session_label: "agy/acp-loaded-77".into(),
        turns: 2,
        tools: 0,
        source_bytes: 64,
        mode_label: "native ACP reload".into(),
        wire_payload_chars: 120,
        is_native: true,
        delivered: false,
    });
    *loaded_state.warm_acp.lock().unwrap() = Some(loaded_warm);
    loaded_state.push_entry(EntryKind::ReplayedUser {
        text: "loaded q".into(),
        in_handoff: true,
    });
    loaded_state.push_entry(EntryKind::ReplayedAssistant {
        harness: "agy".into(),
        text: "loaded a".into(),
        tools: Vec::new(),
        footer: String::new(),
        thought: None,
    });
    assert_eq!(
        loaded_state.active_warm_acp_binding(),
        Some(("agy".to_string(), "acp-loaded-77".to_string()))
    );
    loaded_state.handle_slash("name native-loaded");
    assert_eq!(loaded_state.tab, "native-loaded");
    let loaded_session = loaded_state.current_tab_resume_session();
    let loaded_replay =
        extract_conversation_replay(&loaded_session.path, SessionSource::MorpheusTab).unwrap();
    assert_eq!(loaded_replay.messages.len(), 2);
    assert_eq!(loaded_replay.messages[0].acp_session_id, None);
    assert_eq!(
        loaded_replay.messages[1].acp_session_id.as_deref(),
        Some("acp-loaded-77")
    );
    assert_eq!(
        loaded_session.acp_session_id("agy", loaded_replay.messages.last()),
        Some("acp-loaded-77")
    );

    // 5. Non-foreign !moved_transcript /name with has_history = true WarmAcp also stamps acp_session_id.
    let mut local_loaded_state = rename_test_state(&workspace, &state_dir, "local-no-tx", "agy");
    *local_loaded_state.warm_acp.lock().unwrap() = Some(WarmAcp {
        harness: "agy".into(),
        model: local_loaded_state.model.clone(),
        needs_model: false,
        has_history: true,
        effort: None,
        permission: local_loaded_state.permission,
        auth_epoch: 0,
        session: spawn_mock_acp_for_binding_test(&root, "mock_local_loaded", true, "acp-live-88"),
        last_thread_total: TokenTotals::default(),
    });
    local_loaded_state.push_entry(EntryKind::User {
        text: "local q".into(),
        expanded: None,
    });
    local_loaded_state.push_entry(EntryKind::Assistant {
        harness: "agy".into(),
        text: "local a".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });
    local_loaded_state.handle_slash("name local-renamed");
    assert_eq!(local_loaded_state.tab, "local-renamed");
    let local_session = local_loaded_state.current_tab_resume_session();
    let local_replay =
        extract_conversation_replay(&local_session.path, SessionSource::MorpheusTab).unwrap();
    assert_eq!(local_replay.messages.len(), 2);
    assert_eq!(
        local_session.acp_session_id("agy", local_replay.messages.last()),
        Some("acp-live-88")
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn entries_as_preview_messages_only_stamps_trailing_matching_assistant() {
    let root = std::env::temp_dir().join(format!("morpheus-preview-stamp-{}", new_req_id()));
    let workspace = root.join("workspace");
    let state_dir = root.join("state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();

    let mut state = rename_test_state(&workspace, &state_dir, "alpha", "agy");
    *state.warm_acp.lock().unwrap() = Some(WarmAcp {
        harness: "agy".into(),
        model: state.model.clone(),
        needs_model: false,
        has_history: true,
        effort: None,
        permission: state.permission,
        auth_epoch: 0,
        session: spawn_mock_acp_for_binding_test(&root, "mock_preview", true, "acp-valid-55"),
        last_thread_total: TokenTotals::default(),
    });

    // Case 1: trailing User turn must NOT walk backwards and stamp earlier Assistant("agy").
    state.push_entry(EntryKind::User {
        text: "q1".into(),
        expanded: None,
    });
    state.push_entry(EntryKind::Assistant {
        harness: "agy".into(),
        text: "a1".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });
    state.push_entry(EntryKind::User {
        text: "trailing unanswered q2".into(),
        expanded: None,
    });
    let trailing_user = state.entries_as_preview_messages(true);
    assert_eq!(trailing_user.len(), 3);
    assert!(trailing_user.iter().all(|m| m.acp_session_id.is_none()));

    // Case 2: trailing Assistant from a different harness must NOT stamp earlier Assistant("agy").
    state.push_entry(EntryKind::Assistant {
        harness: "claude".into(),
        text: "a2 from claude".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });
    let trailing_other = state.entries_as_preview_messages(true);
    assert_eq!(trailing_other.len(), 4);
    assert!(trailing_other.iter().all(|m| m.acp_session_id.is_none()));

    // Case 3: trailing Assistant from matching harness stamps ONLY the last message.
    state.push_entry(EntryKind::User {
        text: "q3".into(),
        expanded: None,
    });
    state.push_entry(EntryKind::Assistant {
        harness: "agy".into(),
        text: "a3 from agy".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });
    let trailing_match = state.entries_as_preview_messages(true);
    assert_eq!(trailing_match.len(), 6);
    assert!(trailing_match[..5]
        .iter()
        .all(|m| m.acp_session_id.is_none()));
    assert_eq!(
        trailing_match[5].acp_session_id.as_deref(),
        Some("acp-valid-55")
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fork_collision_while_worker_active_is_side_effect_free() {
    let root = std::env::temp_dir().join(format!("morpheus-fork-busy-coll-{}", new_req_id()));
    let workspace = root.join("workspace");
    let state_dir = root.join("state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();

    let mut state = rename_test_state(&workspace, &state_dir, "origin", "claude");
    state.branches.push(SavedBranch {
        tab: "saved-branch".into(),
        entries: Vec::new(),
        archived_turns: 0,
        builtin_history_start: 0,
        builtin_delivered_context: None,
        usage_ledger: SessionUsageLedger::default(),
        context_usage: None,
        last_handoff: None,
        triage: TabTriageMeta::default(),
    });
    morpheus_runtime::append_morpheus_transcript_turn(
        &state_dir,
        "testhost",
        "existing-disk",
        PreviewRole::User,
        None,
        "disk turn",
    )
    .unwrap();

    let (_tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    state.live_text = "partial streamed reply".into();

    for cmd in ["fork existing-disk", "fork origin", "fork saved-branch"] {
        state.handle_slash(cmd);
        assert!(
            state.worker_rx.is_some(),
            "{cmd} collision must not cancel active worker_rx"
        );
        assert_eq!(
            state.live_text, "partial streamed reply",
            "{cmd} collision must leave live_text untouched"
        );
        assert_eq!(state.tab, "origin");
        assert_eq!(state.branches.len(), 1);
        assert_eq!(state.branches[0].tab, "saved-branch");
    }

    let existing_replay = extract_conversation_replay(
        &morpheus_ledger_path(&state_dir, "testhost", "existing-disk"),
        SessionSource::MorpheusTab,
    )
    .unwrap();
    assert_eq!(existing_replay.messages.len(), 1);
    assert_eq!(existing_replay.messages[0].text, "disk turn");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fork_refuses_while_plan_thread_or_acp_resume_is_active() {
    let root = std::env::temp_dir().join(format!("morpheus-fork-plan-acp-{}", new_req_id()));
    let workspace = root.join("workspace");
    let state_dir = root.join("state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();

    // 1. Active plan_thread must refuse both bare /fork and named /fork without mutating state or creating transcripts.
    let mut plan_state = rename_test_state(&workspace, &state_dir, "origin", "claude");
    plan_state.push_entry(EntryKind::User {
        text: "plan prompt".into(),
        expanded: None,
    });
    let (gate_tx, gate_rx) = mpsc::channel::<()>();
    plan_state.plan_thread = Some(std::thread::spawn(move || {
        let _ = gate_rx.recv();
    }));

    plan_state.handle_slash("fork");
    plan_state.handle_slash("fork plan-fork");
    assert_eq!(plan_state.tab, "origin");
    assert!(plan_state.branches.is_empty());
    assert!(plan_state
        .plan_thread
        .as_ref()
        .is_some_and(|handle| !handle.is_finished()));
    assert!(
        !morpheus_runtime::morpheus_transcript_path(&state_dir, "testhost", "plan-fork").exists()
    );
    let tx_dir = state_dir.join("transcripts");
    assert!(
        !tx_dir.exists() || std::fs::read_dir(&tx_dir).unwrap().count() == 0,
        "refused /fork during plan_thread must not create any transcript file"
    );
    assert!(plan_state.entries.iter().any(|e| matches!(
        e,
        EntryKind::System { title, .. } if title == "busy"
    )));
    drop(gate_tx);
    plan_state.finish_plan_thread();

    // 2. Active acp_resume must refuse both bare /fork and named /fork without mutating state or creating transcripts.
    let mut acp_state = rename_test_state(&workspace, &state_dir, "origin", "agy");
    acp_state.push_entry(EntryKind::User {
        text: "acp prompt".into(),
        expanded: None,
    });
    let (_tx, rx) = mpsc::channel();
    acp_state.worker_rx = Some(rx);
    acp_state.acp_resume = Some(Box::new(PendingAcpResume {
        session: acp_state.current_tab_resume_session(),
        replay: ResumeReplay {
            turns: 1,
            tools: 0,
            source_bytes: 32,
            acp_session_id: Some("acp-pending-1".into()),
        },
        generation: 1,
        harness: "agy".into(),
        tab: "origin".into(),
    }));

    acp_state.handle_slash("fork");
    acp_state.handle_slash("fork acp-fork");
    assert_eq!(acp_state.tab, "origin");
    assert!(acp_state.branches.is_empty());
    assert!(acp_state.acp_resume.is_some());
    assert!(acp_state.worker_rx.is_some());
    assert!(
        !morpheus_runtime::morpheus_transcript_path(&state_dir, "testhost", "acp-fork").exists()
    );
    assert!(
        !tx_dir.exists() || std::fs::read_dir(&tx_dir).unwrap().count() == 0,
        "refused /fork during acp_resume must not create any transcript file"
    );
    assert!(acp_state.entries.iter().any(|e| matches!(
        e,
        EntryKind::System { title, .. } if title == "busy"
    )));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn tui_handles_builtin_thinking_delta_and_propagates_team_base_url() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-thinking-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    tx.send(WorkerMsg::BuiltinEvent(BuiltinEvent::ThinkingDelta {
        turn: 1,
        text: "analyzing module ".into(),
    }))
    .unwrap();
    tx.send(WorkerMsg::BuiltinEvent(BuiltinEvent::AssistantDelta {
        turn: 1,
        text: "done".into(),
    }))
    .unwrap();
    assert!(state.poll_worker());
    assert_eq!(state.live_thought, "analyzing module ");
    assert_eq!(state.turn_thought, "analyzing module ");
    assert_eq!(state.live_text, "done");

    let binding = RoleBinding {
        harness: "morpheus".into(),
        model: "qwen2.5-coder:32b".into(),
        model_tier: "frontier".into(),
        provider: Some("ollama".into()),
        base_url: Some("http://192.168.1.50:11434/v1".into()),
        api_key_env: Some("LAN_OLLAMA_KEY".into()),
    };
    let member: morpheus_runtime::TeamMember = (&binding).into();
    assert_eq!(
        member.base_url.as_deref(),
        Some("http://192.168.1.50:11434/v1")
    );
    assert_eq!(member.api_key_env.as_deref(), Some("LAN_OLLAMA_KEY"));
    let roundtrip: RoleBinding = (&member).into();
    assert_eq!(roundtrip.base_url, binding.base_url);
    assert_eq!(roundtrip.api_key_env, binding.api_key_env);

    let team = OrchestratorTeam {
        implementer: Some(binding.clone()),
        ..OrchestratorTeam::default()
    };
    let cfg = dispatch_config_for_team(
        &team,
        &morpheus_runtime::profiles::default_profiles(),
        "main",
        PermissionPosture::Ask,
        &dir,
        None,
    );
    let imp = cfg.implementer.expect("implementer target");
    assert_eq!(
        imp.base_url.as_deref(),
        Some("http://192.168.1.50:11434/v1")
    );
    assert_eq!(imp.api_key_env.as_deref(), Some("LAN_OLLAMA_KEY"));

    state.apply_role_binding(&binding);
    assert_eq!(
        state.base_url.as_deref(),
        Some("http://192.168.1.50:11434/v1")
    );
    assert_eq!(state.api_key_env.as_deref(), Some("LAN_OLLAMA_KEY"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn compatible_model_choice_reconciles_unavailable_cloud_placeholder_to_live_local_model() {
    let unavailable_cloud = model_choice("morpheus", "kimi-k2.6:cloud", Some("ollama"), false);
    let mut live_unsloth = model_choice(
        "morpheus",
        "unsloth/Qwen3.6-27B-GGUF",
        Some("unsloth · local"),
        true,
    );
    live_unsloth.provider = Some("unsloth".into());
    live_unsloth.base_url = Some("http://localhost:8888/v1".into());
    let choices = vec![live_unsloth.clone(), unavailable_cloud.clone()];

    // Unavailable `kimi-k2.6:cloud` must reconcile to the available Unsloth Studio model.
    let picked = compatible_model_choice(&choices, "kimi-k2.6:cloud")
        .expect("unavailable cloud placeholder should reconcile to available local model");
    assert_eq!(picked.model_id, "unsloth/Qwen3.6-27B-GGUF");
    assert_eq!(picked.provider.as_deref(), Some("unsloth"));
    assert_eq!(picked.base_url.as_deref(), Some("http://localhost:8888/v1"));

    // If every listed model is unavailable, keep the current listed model rather than churning.
    let all_unavailable = vec![
        model_choice("morpheus", "deepseek-v4.1-pro", Some("deepseek"), false),
        unavailable_cloud,
    ];
    assert!(compatible_model_choice(&all_unavailable, "kimi-k2.6:cloud").is_none());
}

#[test]
fn resolve_worker_provider_config_precedence_does_not_leak_profile_on_override() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "morpheus-tui-worker-precedence-{}-{nonce}",
        std::process::id()
    ));
    let home = root.join("home");
    std::fs::create_dir_all(home.join(".config/morpheus")).unwrap();
    std::fs::write(
        home.join(".config/morpheus/models.toml"),
        r#"
[[models]]
id = "deepseek-v4.1-pro"
provider = "deepseek"
base_url = "https://models-toml.example/v1"
api_key_env = "MODELS_TOML_KEY"
"#,
    )
    .unwrap();

    let mut profile = morpheus_runtime::profiles::default_profiles()
        .into_iter()
        .find(|p| p.role == "implementer")
        .unwrap();
    profile.provider = "deepseek".into();
    profile.model = "deepseek-v4.1-pro".into();
    profile.base_url = Some("https://profile-proxy.example/v1".into());
    profile.api_key_env = Some("PROFILE_PROXY_KEY".into());

    // 1) Selecting a live-discovered local model in TUI `/model` must never inherit
    // `profile.base_url` or `profile.api_key_env` from a different RoleProfile.
    let cfg_local = resolve_worker_provider_config(
        &profile,
        "unsloth",
        "unsloth/Qwen3.6-27B-GGUF",
        None,
        None,
        None,
        Some(&home),
    )
    .unwrap();
    assert_ne!(cfg_local.base_url, "https://profile-proxy.example/v1");
    assert_ne!(cfg_local.api_key_env, "PROFILE_PROXY_KEY");

    // 2) models.toml beats profile when (provider, model) matches.
    let cfg_routed = resolve_worker_provider_config(
        &profile,
        "deepseek",
        "deepseek-v4.1-pro",
        None,
        None,
        None,
        Some(&home),
    )
    .unwrap();
    assert_eq!(cfg_routed.base_url, "https://models-toml.example/v1");
    assert_eq!(cfg_routed.api_key_env, "MODELS_TOML_KEY");

    // 3) Explicit TUI active choice beats models.toml and profile.
    let cfg_explicit = resolve_worker_provider_config(
        &profile,
        "deepseek",
        "deepseek-v4.1-pro",
        Some("https://explicit-tui.example/v1"),
        Some("EXPLICIT_TUI_KEY"),
        None,
        Some(&home),
    )
    .unwrap();
    assert_eq!(cfg_explicit.base_url, "https://explicit-tui.example/v1");
    assert_eq!(cfg_explicit.api_key_env, "EXPLICIT_TUI_KEY");

    // 4) Without models.toml, matching (provider, model) still uses profile.
    let empty_home = root.join("empty-home");
    std::fs::create_dir_all(&empty_home).unwrap();
    let cfg_profile = resolve_worker_provider_config(
        &profile,
        "deepseek",
        "deepseek-v4.1-pro",
        None,
        None,
        None,
        Some(&empty_home),
    )
    .unwrap();
    assert_eq!(cfg_profile.base_url, "https://profile-proxy.example/v1");
    assert_eq!(cfg_profile.api_key_env, "PROFILE_PROXY_KEY");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn harness_swap_clears_stale_base_url_and_api_key_env() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "morpheus-tui-swap-stale-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.base_url = Some("http://stale-proxy:9999/v1".into());
    state.api_key_env = Some("STALE_KEY".into());

    state.handle_slash("swap morpheus");
    assert_eq!(state.harness, "morpheus");
    assert_ne!(
        state.base_url.as_deref(),
        Some("http://stale-proxy:9999/v1"),
        "/swap must not leave stale base_url behind"
    );
    assert_ne!(
        state.api_key_env.as_deref(),
        Some("STALE_KEY"),
        "/swap must not leave stale api_key_env behind"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn builtin_multiturn_thinking_tool_call_turn_started_advances_live_steps() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "morpheus-tui-multiturn-thought-{}-{nonce}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    let (tx, rx) = std::sync::mpsc::channel();
    state.worker_rx = Some(rx);

    tx.send(WorkerMsg::BuiltinEvent(BuiltinEvent::ThinkingDelta {
        turn: 1,
        text: "first thought".into(),
    }))
    .unwrap();
    assert!(state.poll_worker());
    assert_eq!(state.live_steps, 1);
    assert!(state.live_phase_thought);

    tx.send(WorkerMsg::BuiltinEvent(BuiltinEvent::ToolCall {
        turn: 1,
        call_id: "call-1".into(),
        tool: "read_file".into(),
        arguments: serde_json::json!({"path": "Cargo.toml"}),
    }))
    .unwrap();
    assert!(state.poll_worker());
    assert!(
        !state.live_phase_thought,
        "BuiltinEvent::ToolCall must reset live_phase_thought"
    );

    tx.send(WorkerMsg::BuiltinEvent(BuiltinEvent::ToolResult {
        turn: 1,
        call_id: "call-1".into(),
        tool: "read_file".into(),
        is_error: false,
        elided: None,
        bytes: 12,
        preview: "ok".into(),
    }))
    .unwrap();
    tx.send(WorkerMsg::BuiltinEvent(BuiltinEvent::TurnStarted {
        turn: 2,
    }))
    .unwrap();
    assert!(state.poll_worker());
    assert!(
        !state.live_phase_thought,
        "BuiltinEvent::TurnStarted must reset live_phase_thought"
    );

    tx.send(WorkerMsg::BuiltinEvent(BuiltinEvent::ThinkingDelta {
        turn: 2,
        text: "second thought".into(),
    }))
    .unwrap();
    assert!(state.poll_worker());
    assert_eq!(
        state.live_steps, 2,
        "second turn thinking after ToolCall/TurnStarted must advance live_steps"
    );
    assert_eq!(state.live_thought, "second thought");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn emblem_intro_settles_to_static_pose_after_intro_duration() {
    // IntroThenStatic animates briefly during launch, then stops ticking so
    // the idle welcome screen drops to ~0.0% CPU.
    assert!(should_animate_emblem(
        Duration::from_millis(500),
        true,
        false,
        EmblemAnimMode::IntroThenStatic,
    ));
    assert!(!should_animate_emblem(
        EMBLEM_INTRO_DURATION,
        true,
        false,
        EmblemAnimMode::IntroThenStatic,
    ));
    assert!(!should_animate_emblem(
        Duration::from_secs(60),
        true,
        false,
        EmblemAnimMode::IntroThenStatic,
    ));
    // Off-screen emblem never animates when voice is inactive.
    assert!(!should_animate_emblem(
        Duration::from_millis(100),
        false,
        false,
        EmblemAnimMode::IntroThenStatic,
    ));
    // Voice overlay always animates reactively; Static mode never animates
    // when idle; Continuous mode stays opt-in.
    assert!(should_animate_emblem(
        Duration::from_secs(60),
        false,
        true,
        EmblemAnimMode::Static,
    ));
    assert!(!should_animate_emblem(
        Duration::from_millis(100),
        true,
        false,
        EmblemAnimMode::Static,
    ));
    assert!(should_animate_emblem(
        Duration::from_secs(60),
        true,
        false,
        EmblemAnimMode::Continuous,
    ));
    // Settled pose clamps cleanly so later typing/resizes do not jump angles.
    assert_eq!(
        emblem_pose_secs(Duration::from_secs(120), EmblemAnimMode::IntroThenStatic),
        EMBLEM_INTRO_DURATION.as_secs_f64()
    );
}

#[test]
fn pentachoron_defaults_to_continuous_spin_while_in_frame_and_resets_on_new_tab() {
    use super::emblem::parse_emblem_anim_mode;

    assert_eq!(parse_emblem_anim_mode(None), EmblemAnimMode::Continuous);
    assert_eq!(parse_emblem_anim_mode(Some("")), EmblemAnimMode::Continuous);
    assert_eq!(
        parse_emblem_anim_mode(Some("intro")),
        EmblemAnimMode::IntroThenStatic
    );
    assert_eq!(
        parse_emblem_anim_mode(Some("static")),
        EmblemAnimMode::Static
    );

    // Default Continuous mode keeps spinning past 1.5s whenever visible in frame,
    // and stops ticking when scrolled above the viewport.
    assert!(should_animate_emblem(
        Duration::from_secs(300),
        true,
        false,
        parse_emblem_anim_mode(None),
    ));
    assert!(!should_animate_emblem(
        Duration::from_secs(300),
        false,
        false,
        parse_emblem_anim_mode(None),
    ));

    // Switching to a `/new` tab resets `emblem_visible` and `emblem_started_at`
    // so even an `IntroThenStatic` session spins fresh on a new tab.
    let dir = std::env::temp_dir().join(format!("morpheus-emblem-newtab-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.emblem_visible = false;
    state.emblem_started_at = Instant::now() - Duration::from_secs(60);
    state.handle_slash("new fresh-tab");
    assert!(state.emblem_visible, "/new must restore emblem_visible");
    assert!(
        state.emblem_started_at.elapsed() < EMBLEM_INTRO_DURATION,
        "/new must reset emblem_started_at for the new tab"
    );
    assert!(should_animate_emblem(
        state.emblem_started_at.elapsed(),
        state.emblem_visible,
        false,
        state.emblem_anim_mode,
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn builtin_conversation_history_extracts_alternating_completed_turns() {
    let entries = vec![
        EntryKind::User {
            text: "turn 1 display".into(),
            expanded: Some("turn 1 expanded payload".into()),
        },
        EntryKind::Assistant {
            harness: "morpheus".into(),
            text: "answer 1".into(),
            tools: Vec::new(),
            footer: String::new(),
            thought: None,
        },
        EntryKind::User {
            text: "errored turn".into(),
            expanded: None,
        },
        EntryKind::System {
            title: "error".into(),
            body: "transient error".into(),
            tone: SystemTone::Error,
        },
        EntryKind::User {
            text: "turn 2".into(),
            expanded: None,
        },
        EntryKind::Assistant {
            harness: "morpheus".into(),
            text: "answer 2".into(),
            tools: Vec::new(),
            footer: String::new(),
            thought: None,
        },
        // Unpaired trailing user prompt (e.g., cancelled turn) must not break
        // user/assistant alternation before the new prompt.
        EntryKind::User {
            text: "cancelled turn".into(),
            expanded: None,
        },
    ];
    let history = builtin_conversation_history(&entries);
    assert_eq!(
        history.len(),
        4,
        "expected 2 completed (user, assistant) pairs"
    );
    assert_eq!(history[0], Message::user_text("turn 1 expanded payload"));
    assert_eq!(history[1], Message::assistant_text("answer 1"));
    assert_eq!(history[2], Message::user_text("turn 2"));
    assert_eq!(history[3], Message::assistant_text("answer 2"));
}

#[test]
fn missing_harness_binary_preflight_is_plain_english_without_third_party_setup() {
    let msg = missing_harness_binary_message("reasonix", "reasonix");
    assert!(msg.contains("not installed on PATH"), "{msg}");
    assert!(msg.contains("Ctrl+P"), "{msg}");
    assert!(msg.contains("/auth"), "{msg}");
    assert!(!msg.contains("reasonix setup"), "{msg}");
    assert!(!program_on_path(
        "morpheus-definitely-nonexistent-binary-xyz"
    ));
}

fn write_test_workspace_skills(dir: &Path) -> morpheus_runtime::SkillRegistry {
    let skills_root = dir.join(".morpheus").join("skills");

    let deploy = skills_root.join("deploy-check");
    std::fs::create_dir_all(&deploy).unwrap();
    std::fs::write(
        deploy.join("SKILL.md"),
        "---\nname: deploy-check\ndescription: Verify deployment readiness\nargument-hint: \"<env> [--dry]\"\n---\nRun pre-deploy checks for $ARGUMENTS.\n",
    )
    .unwrap();

    let hidden = skills_root.join("hidden-helper");
    std::fs::create_dir_all(&hidden).unwrap();
    std::fs::write(
        hidden.join("SKILL.md"),
        "---\nname: hidden-helper\ndescription: Internal helper not exposed as slash command\ndisable-slash-command: true\n---\nInternal rules.\n",
    )
    .unwrap();

    let dag_dir = skills_root.join("dag-check");
    std::fs::create_dir_all(&dag_dir).unwrap();
    std::fs::write(
        dag_dir.join("skill.dag.json"),
        r#"{
  "version": 1,
  "name": "dag-check",
  "description": "Compiled deterministic check",
  "nodes": [
    { "id": "echo", "kind": "exec", "argv": ["echo", "ok"] }
  ]
}"#,
    )
    .unwrap();

    morpheus_runtime::SkillRegistry::discover_with_trust(Some(dir), None, true)
}

#[test]
fn slash_argument_autocomplete_works_after_spaces() {
    let dir = std::env::temp_dir().join(format!("morpheus-slash-args-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let registry = write_test_workspace_skills(&dir);
    let pinned = vec!["deploy-check".to_string()];
    let models = vec!["claude-sonnet-4-6".to_string(), "deepseek-chat".to_string()];
    let mcp_servers = vec!["github".to_string(), "postgres".to_string()];
    let themes = vec!["morpheus".to_string(), "tokyo-night".to_string()];
    let ctx = SlashCompleteCtx {
        skills: registry.skills(),
        pinned_skills: &pinned,
        models: &models,
        mcp_servers: &mcp_servers,
        themes: &themes,
    };

    // `/skills ` lists subcommands.
    let skills_subs = matching_slash_commands_with_ctx("/skills ", "morpheus", &[], &[], &ctx);
    assert!(
        skills_subs.iter().any(|m| m.cmd == "/skills pin")
            && skills_subs.iter().any(|m| m.cmd == "/skills unpin")
            && skills_subs.iter().any(|m| m.cmd == "/skills run")
            && skills_subs.iter().any(|m| m.cmd == "/skills reload"),
        "expected /skills subcommands: {skills_subs:?}"
    );

    // `/skills pin ` lists discovered skills; `/skills unpin ` lists only pinned skills;
    // `/skills run ` lists only compiled DAG skills.
    let pin_matches = matching_slash_commands_with_ctx("/skills pin ", "morpheus", &[], &[], &ctx);
    assert!(
        pin_matches
            .iter()
            .any(|m| m.cmd == "/skills pin deploy-check"),
        "expected deploy-check in /skills pin completions: {pin_matches:?}"
    );
    let unpin_matches =
        matching_slash_commands_with_ctx("/skills unpin ", "morpheus", &[], &[], &ctx);
    assert_eq!(unpin_matches.len(), 1, "{unpin_matches:?}");
    assert_eq!(unpin_matches[0].cmd, "/skills unpin deploy-check");
    let run_matches = matching_slash_commands_with_ctx("/skills run ", "morpheus", &[], &[], &ctx);
    assert_eq!(run_matches.len(), 1, "{run_matches:?}");
    assert_eq!(run_matches[0].cmd, "/skills run dag-check");

    // `/model `, `/swap `, `/mcp `, `/mcp show `, `/theme ` complete after spaces.
    let model_matches = matching_slash_commands_with_ctx("/model deep", "morpheus", &[], &[], &ctx);
    assert_eq!(model_matches.len(), 1, "{model_matches:?}");
    assert_eq!(model_matches[0].cmd, "/model deepseek-chat");

    let swap_matches = matching_slash_commands_with_ctx("/swap ag", "morpheus", &[], &[], &ctx);
    assert!(
        swap_matches.iter().any(|m| m.cmd == "/swap agy"),
        "expected /swap agy: {swap_matches:?}"
    );

    let mcp_show = matching_slash_commands_with_ctx("/mcp show git", "morpheus", &[], &[], &ctx);
    assert_eq!(mcp_show.len(), 1, "{mcp_show:?}");
    assert_eq!(mcp_show[0].cmd, "/mcp show github");

    let theme_matches =
        matching_slash_commands_with_ctx("/theme tokyo", "morpheus", &[], &[], &ctx);
    assert_eq!(theme_matches.len(), 1, "{theme_matches:?}");
    assert_eq!(theme_matches[0].cmd, "/theme tokyo-night");

    // `/<skill-name> ` surfaces the skill's `argument-hint`.
    let skill_hint = matching_slash_commands_with_ctx("/deploy-check ", "morpheus", &[], &[], &ctx);
    assert_eq!(skill_hint.len(), 1, "{skill_hint:?}");
    assert_eq!(skill_hint[0].cmd, "/deploy-check");
    assert!(
        skill_hint[0].desc.contains("<env> [--dry]"),
        "expected argument-hint in description: {:?}",
        skill_hint[0]
    );

    // Skills with `disable-slash-command: true` do not show argument hints or slash entries.
    assert!(
        matching_slash_commands_with_ctx("/hidden-helper ", "morpheus", &[], &[], &ctx).is_empty()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn harness_colon_passthrough_bypasses_morpheus_command_shadowing() {
    assert_eq!(
        parse_harness_passthrough_command("agy:plan"),
        Some(("agy", "plan"))
    );
    assert_eq!(
        parse_harness_passthrough_command("claude:mcp"),
        Some(("claude", "mcp"))
    );
    assert_eq!(
        parse_harness_passthrough_command("codex:diff"),
        Some(("codex", "diff"))
    );
    assert_eq!(
        parse_harness_passthrough_command("opencode:undo"),
        Some(("opencode", "undo"))
    );
    assert_eq!(parse_harness_passthrough_command("morpheus:plan"), None);
    assert_eq!(parse_harness_passthrough_command("unknown:plan"), None);

    // Autocomplete surfaces `/<harness>:<cmd>` for shadowed native commands.
    let agy_matches = matching_slash_commands("/agy:", "agy", &[], &[]);
    assert!(
        agy_matches.iter().any(|m| m.cmd == "/agy:plan"),
        "expected /agy:plan in autocomplete: {agy_matches:?}"
    );
    let claude_matches = matching_slash_commands("/claude:m", "claude", &[], &[]);
    assert!(
        claude_matches.iter().any(|m| m.cmd == "/claude:mcp"),
        "expected /claude:mcp in autocomplete: {claude_matches:?}"
    );

    // Dispatch forwards `/<cmd> [args]` verbatim when targeting the active harness,
    // bypassing Morpheus's own `/plan` and `/mcp` commands.
    let dir = std::env::temp_dir().join(format!("morpheus-passthrough-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.dry_run = true;
    state.harness = "agy".into();

    state.handle_slash("agy:plan refactor auth");
    assert_eq!(
        state.last_prompt.as_deref(),
        Some("/plan refactor auth"),
        "/agy:plan must bypass Morpheus /plan and forward /plan refactor auth"
    );

    // Targeting a different harness warns and does not dispatch.
    state.last_prompt = None;
    state.handle_slash("claude:mcp");
    assert!(
        state.last_prompt.is_none(),
        "mismatched harness passthrough must not dispatch"
    );
    match state.entries.last() {
        Some(EntryKind::System { title, body, tone }) => {
            assert_eq!(title, "harness passthrough");
            assert!(body.contains("/swap claude"), "{body}");
            assert!(matches!(tone, SystemTone::Warning));
        }
        other => panic!("expected harness passthrough warning, got {other:?}"),
    }

    // Switching active harness to `claude` allows `/claude:mcp` passthrough.
    state.worker_rx = None;
    state.busy_since = None;
    state.harness = "claude".into();
    state.handle_slash("claude:mcp");
    assert_eq!(
        state.last_prompt.as_deref(),
        Some("/mcp"),
        "/claude:mcp must bypass Morpheus /mcp and forward /mcp"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn skill_slash_commands_auto_register_expand_arguments_and_respect_disable_flag() {
    let dir = std::env::temp_dir().join(format!("morpheus-skill-slash-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let registry = write_test_workspace_skills(&dir);
    let ctx = SlashCompleteCtx {
        skills: registry.skills(),
        ..SlashCompleteCtx::default()
    };

    let matches = matching_slash_commands_with_ctx("/deploy", "morpheus", &[], &[], &ctx);
    assert!(
        matches
            .iter()
            .any(|m| m.cmd == "/deploy-check" && m.harness.as_deref() == Some("skill")),
        "expected auto-registered /deploy-check skill: {matches:?}"
    );
    let hidden = matching_slash_commands_with_ctx("/hidden", "morpheus", &[], &[], &ctx);
    assert!(
        hidden.is_empty(),
        "disable-slash-command skill must be excluded from autocomplete: {hidden:?}"
    );

    // Verify `$ARGUMENTS` expansion in the skill body helper.
    let skill = registry.get("deploy-check").unwrap();
    let (block, prompt_body) = build_skill_slash_invocation(skill, "staging --dry");
    assert!(
        block.contains("Run pre-deploy checks for staging --dry."),
        "expected $ARGUMENTS expansion in skill block:\n{block}"
    );
    assert_eq!(prompt_body, "staging --dry");

    // Dispatching `/deploy-check staging` via handle_slash invokes the skill cleanly.
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.dry_run = true;
    state.cached_skills = registry;
    state.handle_slash("deploy-check staging");
    assert_eq!(state.last_prompt.as_deref(), Some("staging"));
    assert_eq!(
        state.skill_for_turn.as_ref().map(|(n, _)| n.as_str()),
        Some("deploy-check")
    );
    assert!(
        state
            .skill_for_turn
            .as_ref()
            .is_some_and(|(_, b)| b.contains("Run pre-deploy checks for staging.")),
        "expected expanded skill block in skill_for_turn"
    );

    // Dispatching a `disable-slash-command: true` skill returns unknown command.
    state.last_prompt = None;
    state.handle_slash("hidden-helper");
    assert!(state.last_prompt.is_none());
    assert!(matches!(
        state.entries.last(),
        Some(EntryKind::System { title, tone: SystemTone::Warning, .. }) if title == "unknown command"
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn multi_skill_session_pinning_and_interactive_skills_modal() {
    let dir = std::env::temp_dir().join(format!("morpheus-skills-modal-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let registry = write_test_workspace_skills(&dir);
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.dry_run = true;
    state.cached_skills = registry;

    // Multi-skill session pinning via `/skills pin` and `/skills unpin`.
    state.handle_slash("skills pin deploy-check");
    state.handle_slash("skills pin dag-check");
    assert_eq!(
        state.pinned_skills,
        vec!["deploy-check".to_string(), "dag-check".to_string()]
    );
    state.handle_slash("skills unpin deploy-check");
    assert_eq!(state.pinned_skills, vec!["dag-check".to_string()]);

    // Bare `/skills` opens the interactive fuzzy modal instead of dumping static text.
    let entries_before = state.entries.len();
    state.handle_slash("skills");
    assert!(
        state.skills_modal.is_some(),
        "bare /skills must open interactive SkillsModalState"
    );
    assert_eq!(
        state.entries.len(),
        entries_before,
        "bare /skills must not emit a static text dump entry"
    );

    // Typing filters the modal; Space toggles session pin and syncs `state.pinned_skills`.
    for ch in "deploy".chars() {
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
        );
    }
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
    );
    assert!(
        state.pinned_skills.iter().any(|p| p == "deploy-check"),
        "Space in /skills modal must pin selected skill: {:?}",
        state.pinned_skills
    );

    // Enter queues the skill once and closes the modal.
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    );
    assert!(state.skills_modal.is_none());
    assert_eq!(
        state.pending_skill.as_ref().map(|(n, _)| n.as_str()),
        Some("deploy-check")
    );

    // Reopen and close with Esc.
    state.handle_slash("skills");
    assert!(state.skills_modal.is_some());
    handle_key(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(state.skills_modal.is_none());

    // `/skills clear` clears both pending and pinned skills.
    state.handle_slash("skills clear");
    assert!(state.pending_skill.is_none());
    assert!(state.pinned_skills.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn compact_uses_structured_llm_provider_and_preserves_marks_handles_and_focus() {
    struct MockCompactionProvider {
        captured_tools_empty: std::sync::Mutex<Option<bool>>,
        captured_user_prompt: std::sync::Mutex<String>,
    }

    impl morpheus_runtime::providers::Provider for MockCompactionProvider {
        fn name(&self) -> &str {
            "mock-compactor"
        }

        fn complete(
            &self,
            request: &morpheus_runtime::providers::ProviderRequest,
        ) -> morpheus_runtime::Result<morpheus_runtime::providers::ProviderResponse> {
            *self.captured_tools_empty.lock().unwrap() = Some(request.tools.is_empty());
            let prompt = request
                .messages
                .iter()
                .flat_map(|m| m.content.iter())
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            *self.captured_user_prompt.lock().unwrap() = prompt;
            // Deliberately omit the verified mark and receipt handle from the LLM
            // reply to prove verbatim preservation appends them deterministically.
            Ok(morpheus_runtime::providers::ProviderResponse::final_text(
                "## Goal\n- Fix JWT refresh rotation.\n\n## Key Decisions\n- Keep clock skew tolerance at 30s.\n\n## Modified Files & Symbols\n- Modified: `src/auth/jwt.rs`\n\n## Open Errors / Blockers\n- None.\n\n## Verified Marks & Receipt Handles\n- (omitted by mock llm)\n\n## Next Steps\n- Add regression tests for expired refresh tokens.",
                320,
                95,
            ))
        }
    }

    let handle = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let mark =
        "task-jwt-1 [Marked] verifier=cargo_test artifact=src/auth/jwt.rs sha256:fedcba9876543210";
    let entries = vec![
        EntryKind::User {
            text: "Fix JWT refresh rotation in src/auth/jwt.rs and keep clock skew at 30s.".into(),
            expanded: None,
        },
        EntryKind::Assistant {
            harness: "morpheus".into(),
            text: format!("Edited src/auth/jwt.rs and archived test output under {handle}."),
            tools: vec![ToolPill {
                call_id: None,
                tool: "edit".into(),
                summary: "src/auth/jwt.rs".into(),
                elided: Some(handle.into()),
                is_error: false,
                running: false,
                started_at: None,
                duration_ms: Some(14),
            }],
            footer: "ok".into(),
            thought: None,
        },
    ];

    let provider = MockCompactionProvider {
        captured_tools_empty: std::sync::Mutex::new(None),
        captured_user_prompt: std::sync::Mutex::new(String::new()),
    };

    let res = build_compacted_context_with_provider(
        &entries,
        "morpheus",
        "preserve JWT refresh rotation edge cases",
        &[mark.to_string()],
        &[handle.to_string()],
        Some((&provider, "mock-model")),
    )
    .expect("compaction result");

    assert!(res.output.used_llm, "expected LLM compaction path");
    assert_eq!(res.turns, 2);
    assert_eq!(*provider.captured_tools_empty.lock().unwrap(), Some(true));
    let sent = provider.captured_user_prompt.lock().unwrap().clone();
    assert!(
        sent.contains("preserve JWT refresh rotation edge cases"),
        "focus must be forwarded to LLM compactor: {sent}"
    );
    assert!(res.compacted.contains("llm"));
    assert!(res.compacted.contains("Fix JWT refresh rotation."));
    assert!(
        res.compacted.contains(mark),
        "verified Mark must survive verbatim:\n{}",
        res.compacted
    );
    assert!(
        res.compacted.contains(handle),
        "sha256 receipt handle must survive verbatim:\n{}",
        res.compacted
    );
}

#[test]
fn compact_deterministic_fallback_and_compact_continue_syntax() {
    assert!(build_compacted_context(&[], "morpheus", "").is_none());
    assert_eq!(parse_compact_command(""), (String::new(), None));
    assert_eq!(
        parse_compact_command("auth bug details"),
        ("auth bug details".into(), None)
    );
    assert_eq!(
        parse_compact_command("--continue fix the failing unit test"),
        (
            "fix the failing unit test".into(),
            Some("fix the failing unit test".into())
        )
    );
    assert_eq!(
        parse_compact_command("=> ship the patch"),
        ("ship the patch".into(), Some("ship the patch".into()))
    );
    assert_eq!(
        parse_compact_command("keep auth decisions -- run cargo test"),
        ("keep auth decisions".into(), Some("run cargo test".into()))
    );

    let handle = "sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    let mark =
        "task-auth [Marked] verifier=cargo_test artifact=src/auth.rs sha256:1122334455667788";
    let long_tail_marker = "IMPORTANT_LATE_REQUIREMENT_PAST_240_CHARS";
    let long_user_msg = format!(
        "Refactor session auth handling. {} {long_tail_marker}",
        "background details ".repeat(18)
    );
    let entries = vec![
        EntryKind::User {
            text: long_user_msg,
            expanded: None,
        },
        EntryKind::Assistant {
            harness: "morpheus".into(),
            text: "Updated src/auth.rs and hit one failing integration test.".into(),
            tools: vec![
                ToolPill {
                    call_id: None,
                    tool: "edit".into(),
                    summary: "src/auth.rs".into(),
                    elided: None,
                    is_error: false,
                    running: false,
                    started_at: None,
                    duration_ms: Some(10),
                },
                ToolPill {
                    call_id: None,
                    tool: "bash".into(),
                    summary: "cargo test auth_refresh failed: exit status 101".into(),
                    elided: Some(handle.into()),
                    is_error: true,
                    running: false,
                    started_at: None,
                    duration_ms: Some(50),
                },
            ],
            footer: "ok".into(),
            thought: None,
        },
    ];

    let res = build_compacted_context_with_provider(
        &entries,
        "morpheus",
        "focus on auth_refresh failure",
        &[mark.to_string()],
        &[handle.to_string()],
        None,
    )
    .expect("deterministic compaction result");

    assert!(!res.output.used_llm);
    for section in [
        "## Goal",
        "## Key Decisions",
        "## Modified Files & Symbols",
        "## Open Errors / Blockers",
        "## Verified Marks & Receipt Handles",
        "## Next Steps",
    ] {
        assert!(
            res.compacted.contains(section),
            "deterministic checkpoint missing section {section}:\n{}",
            res.compacted
        );
    }
    assert!(
        res.compacted.contains(long_tail_marker),
        "must not blindly truncate user goal at 240 chars:\n{}",
        res.compacted
    );
    assert!(res.compacted.contains("src/auth.rs"));
    assert!(res.compacted.contains("auth_refresh failed"));
    assert!(res.compacted.contains("focus on auth_refresh failure"));
    assert!(res.compacted.contains(mark));
    assert!(res.compacted.contains(handle));

    // TUI `/compact` sets `resumed_context` without dispatching; `/compact --continue <next>`
    // compacts AND immediately dispatches `<next>`.
    let dir = std::env::temp_dir().join(format!("morpheus-compact-tui-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.dry_run = true;
    state.entries = entries;

    state.handle_slash("compact focus on auth_refresh failure");
    assert!(state.resumed_context.is_some());
    assert!(state.last_prompt.is_none());

    state.handle_slash("compact --continue now fix auth_refresh");
    assert_eq!(state.last_prompt.as_deref(), Some("now fix auth_refresh"));
    assert!(
        state
            .pending_handoff
            .as_deref()
            .is_some_and(|h| h.contains("src/auth.rs")),
        "compact-and-continue must carry the compacted checkpoint into the dispatched turn"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rules_report_surfaces_global_and_workspace_rules_with_trust_status() {
    let root = std::env::temp_dir().join(format!("morpheus-rules-report-{}", new_req_id()));
    let repo = root.join("repo");
    let sub = repo.join("packages").join("app");
    let home = root.join("home");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(home.join(".config").join("morpheus").join("rules")).unwrap();

    std::fs::write(repo.join("AGENTS.md"), "Workspace ancestor rule\n").unwrap();
    std::fs::write(
        home.join(".config").join("morpheus").join("AGENTS.md"),
        "Global morpheus rule\n",
    )
    .unwrap();
    std::fs::write(
        home.join(".config")
            .join("morpheus")
            .join("rules")
            .join("style.md"),
        "Global style rule\n",
    )
    .unwrap();

    let files = morpheus_runtime::discover_all_instructions(Some(&sub), Some(&home), true);
    assert_eq!(files.len(), 3, "{files:?}");

    let (title_untrusted, body_untrusted, tone_untrusted) = format_rules_report(&files, false);
    assert_eq!(title_untrusted, "rules (3)");
    assert!(matches!(tone_untrusted, SystemTone::Warning));
    assert!(
        body_untrusted.contains("~/.config/morpheus/AGENTS.md"),
        "{body_untrusted}"
    );
    assert!(
        body_untrusted.contains("~/.config/morpheus/rules/style.md"),
        "{body_untrusted}"
    );
    assert!(body_untrusted.contains("untrusted"), "{body_untrusted}");
    assert!(
        body_untrusted.contains("2 global user rule(s) remain active"),
        "{body_untrusted}"
    );

    let (title_trusted, body_trusted, tone_trusted) = format_rules_report(&files, true);
    assert_eq!(title_trusted, "rules (3)");
    assert!(matches!(tone_trusted, SystemTone::Success));
    assert!(body_trusted.contains("active: injected"), "{body_trusted}");

    let _ = std::fs::remove_dir_all(&root);
}

fn test_skill(
    name: &str,
    description: &str,
    body: &str,
    argument_hint: Option<&str>,
    disable_slash_command: bool,
) -> morpheus_runtime::Skill {
    morpheus_runtime::Skill {
        name: name.into(),
        description: description.into(),
        body: body.into(),
        source: "workspace".into(),
        path: PathBuf::from(format!(".morpheus/skills/{name}/SKILL.md")),
        root_dir: PathBuf::from(format!(".morpheus/skills/{name}")),
        sha256: "0".repeat(64),
        allowed_tools: None,
        disable_slash_command,
        argument_hint: argument_hint.map(str::to_string),
        triggers: Vec::new(),
        globs: Vec::new(),
        bundled_files: Vec::new(),
        compiled: None,
        dag_path: None,
        dag_sha256: None,
        is_flat_file: false,
        is_external_symlink: false,
    }
}

#[test]
fn slash_argument_autocomplete_works_after_spaces_for_core_commands_and_skills() {
    let skills = vec![
        test_skill(
            "deploy-check",
            "Verify deployment readiness",
            "Check $ARGUMENTS",
            Some("<env> [--dry]"),
            false,
        ),
        test_skill(
            "hidden-internal",
            "Hidden helper",
            "Internal body",
            None,
            true,
        ),
    ];
    let pinned = vec!["deploy-check".to_string()];
    let models = vec!["claude-opus-4-6".to_string(), "deepseek-chat".to_string()];
    let mcp_servers = vec!["github".to_string(), "postgres".to_string()];
    let themes = vec!["morpheus".to_string(), "tokyo-night".to_string()];
    let ctx = SlashCompleteCtx {
        skills: &skills,
        pinned_skills: &pinned,
        models: &models,
        mcp_servers: &mcp_servers,
        themes: &themes,
    };

    // `/skills ` lists subcommands after the space.
    let sub = matching_slash_commands_with_ctx("/skills ", "morpheus", &[], &[], &ctx);
    assert!(sub.iter().any(|m| m.cmd == "/skills pin"), "{sub:?}");
    assert!(sub.iter().any(|m| m.cmd == "/skills unpin"), "{sub:?}");
    assert!(sub.iter().any(|m| m.cmd == "/skills reload"), "{sub:?}");

    // `/skills pin dep` completes matching skills; `/skills unpin ` only shows pinned skills.
    let pin = matching_slash_commands_with_ctx("/skills pin dep", "morpheus", &[], &[], &ctx);
    assert_eq!(pin.len(), 1, "{pin:?}");
    assert_eq!(pin[0].cmd, "/skills pin deploy-check");
    let unpin = matching_slash_commands_with_ctx("/skills unpin ", "morpheus", &[], &[], &ctx);
    assert_eq!(unpin.len(), 1, "{unpin:?}");
    assert_eq!(unpin[0].cmd, "/skills unpin deploy-check");

    // `/model `, `/swap `, `/mcp `, `/theme ` complete arguments after spaces.
    let model = matching_slash_commands_with_ctx("/model opus", "morpheus", &[], &[], &ctx);
    assert_eq!(model.len(), 1, "{model:?}");
    assert_eq!(model[0].cmd, "/model claude-opus-4-6");

    let swap = matching_slash_commands_with_ctx("/swap cl", "morpheus", &[], &[], &ctx);
    assert!(swap.iter().any(|m| m.cmd == "/swap claude"), "{swap:?}");

    let mcp = matching_slash_commands_with_ctx("/mcp show gi", "morpheus", &[], &[], &ctx);
    assert_eq!(mcp.len(), 1, "{mcp:?}");
    assert_eq!(mcp[0].cmd, "/mcp show github");

    let theme = matching_slash_commands_with_ctx("/theme to", "morpheus", &[], &[], &ctx);
    assert_eq!(theme.len(), 1, "{theme:?}");
    assert_eq!(theme[0].cmd, "/theme tokyo-night");

    // Auto-registered `/<skill-name>` skips `disable_slash_command == true`
    // and shows `argument-hint` both in command list and after a trailing space.
    let skill_cmds = matching_slash_commands_with_ctx("/deploy", "morpheus", &[], &[], &ctx);
    assert_eq!(skill_cmds.len(), 1, "{skill_cmds:?}");
    assert_eq!(skill_cmds[0].cmd, "/deploy-check");
    assert!(
        skill_cmds[0].desc.contains("<env> [--dry]"),
        "{skill_cmds:?}"
    );

    let hidden = matching_slash_commands_with_ctx("/hidden", "morpheus", &[], &[], &ctx);
    assert!(
        hidden.is_empty(),
        "disable_slash_command must hide skill: {hidden:?}"
    );

    let hint = matching_slash_commands_with_ctx("/deploy-check ", "morpheus", &[], &[], &ctx);
    assert_eq!(hint.len(), 1, "{hint:?}");
    assert_eq!(hint[0].cmd, "/deploy-check");
    assert!(hint[0].desc.contains("<env> [--dry]"), "{hint:?}");
}

#[test]
fn harness_colon_passthrough_bypasses_morpheus_shadowing_in_autocomplete_and_dispatch() {
    let ctx = SlashCompleteCtx::default();

    // Autocomplete exposes shadowed native commands under `/<harness>:<cmd>`.
    let agy = matching_slash_commands_with_ctx("/agy:p", "agy", &[], &[], &ctx);
    assert!(agy.iter().any(|m| m.cmd == "/agy:plan"), "{agy:?}");

    let claude = matching_slash_commands_with_ctx("/claude:m", "claude", &[], &[], &ctx);
    assert!(claude.iter().any(|m| m.cmd == "/claude:mcp"), "{claude:?}");

    let codex = matching_slash_commands_with_ctx("/codex:d", "codex", &[], &[], &ctx);
    assert!(codex.iter().any(|m| m.cmd == "/codex:diff"), "{codex:?}");

    let opencode = matching_slash_commands_with_ctx("/opencode:u", "opencode", &[], &[], &ctx);
    assert!(
        opencode.iter().any(|m| m.cmd == "/opencode:undo"),
        "{opencode:?}"
    );

    // Dispatch strips `<harness>:` and forwards `/<cmd> [args]` verbatim.
    let dir = std::env::temp_dir().join(format!("morpheus-passthrough-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.dry_run = true;
    state.harness = "agy".into();

    state.handle_slash("agy:plan tighten auth flow");
    assert_eq!(
        state.last_prompt.as_deref(),
        Some("/plan tighten auth flow"),
        "/agy:plan must bypass Morpheus's /plan and forward /plan to agy"
    );

    // Targeting a different harness warns and does not dispatch.
    state.last_prompt = None;
    state.handle_slash("claude:mcp list");
    assert!(state.last_prompt.is_none());
    match state.entries.last() {
        Some(EntryKind::System { title, body, tone }) => {
            assert_eq!(title, "harness passthrough");
            assert!(body.contains("/swap claude"), "{body}");
            assert!(matches!(tone, SystemTone::Warning));
        }
        other => panic!("expected mismatch warning, got {other:?}"),
    }

    // Swapping active harness to claude allows `/claude:mcp` passthrough.
    state.worker_rx = None;
    state.harness = "claude".into();
    state.handle_slash("claude:mcp list");
    assert_eq!(state.last_prompt.as_deref(), Some("/mcp list"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn skill_slash_dispatch_multi_skill_pinning_and_interactive_skills_modal() {
    let dir = std::env::temp_dir().join(format!("morpheus-skills-ux-{}", new_req_id()));
    std::fs::create_dir_all(dir.join(".morpheus/skills/alpha-review")).unwrap();
    std::fs::create_dir_all(dir.join(".morpheus/skills/beta-audit")).unwrap();
    std::fs::create_dir_all(dir.join(".morpheus/skills/secret-only")).unwrap();
    std::fs::write(
        dir.join(".morpheus/skills/alpha-review/SKILL.md"),
        "---\nname: alpha-review\ndescription: Review target path\nargument-hint: <path>\n---\nInspect $ARGUMENTS carefully.\n",
    )
    .unwrap();
    std::fs::write(
        dir.join(".morpheus/skills/beta-audit/SKILL.md"),
        "---\nname: beta-audit\ndescription: Audit invariants\n---\nCheck all safety invariants.\n",
    )
    .unwrap();
    std::fs::write(
        dir.join(".morpheus/skills/secret-only/SKILL.md"),
        "---\nname: secret-only\ndescription: Model-only skill\ndisable-slash-command: true\n---\nHidden body.\n",
    )
    .unwrap();
    let _env_guard = TestXdgConfigGuard::new(&dir);
    morpheus_runtime::trust_workspace(&dir).unwrap();

    let (_app, engine, mut state) = plan_test_state(&dir);
    state.dry_run = true;
    state.cached_skills = engine.reload_skills();
    assert!(state.cached_skills.get("alpha-review").is_some());
    assert!(state.cached_skills.get("beta-audit").is_some());

    // 1) `/<skill-name> [args]` expands `$ARGUMENTS` inside the skill block and dispatches.
    state.handle_slash("alpha-review src/auth.rs");
    assert_eq!(state.last_prompt.as_deref(), Some("src/auth.rs"));
    let (skill_name, skill_block) = state
        .skill_for_turn
        .as_ref()
        .expect("dispatched skill block must be recorded for the turn");
    assert_eq!(skill_name, "alpha-review");
    assert!(
        skill_block.contains("Inspect src/auth.rs carefully."),
        "$ARGUMENTS must be expanded inside the skill block:\n{skill_block}"
    );
    match state.entries.last() {
        Some(EntryKind::User { text, .. }) => assert_eq!(text, "/alpha-review src/auth.rs"),
        other => panic!("expected /alpha-review user entry, got {other:?}"),
    }

    // 2) `disable_slash_command: true` blocks direct `/<skill-name>` dispatch.
    state.last_prompt = None;
    state.handle_slash("secret-only");
    assert!(state.last_prompt.is_none());

    // 3) Multi-skill session pinning: pin two skills, deduplicate, unpin one, clear all.
    state.handle_slash("skills pin alpha-review");
    state.handle_slash("skills pin beta-audit");
    state.handle_slash("skills pin alpha-review");
    assert_eq!(state.pinned_skills, vec!["alpha-review", "beta-audit"]);

    state.handle_slash("skills unpin alpha-review");
    assert_eq!(state.pinned_skills, vec!["beta-audit"]);

    state.handle_slash("skills clear");
    assert!(state.pinned_skills.is_empty());
    assert!(state.pending_skill.is_none());

    // 4) Interactive `/skills` modal: bare `/skills` opens modal, Space pins, Enter queues once & closes, Esc closes.
    state.handle_slash("skills");
    assert!(
        state.skills_modal.is_some(),
        "bare /skills must open the interactive skills modal"
    );
    let selected_name = state
        .skills_modal
        .as_ref()
        .and_then(|m| m.selected_item())
        .map(|item| item.name.clone())
        .expect("modal must select a discovered skill");

    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
    );
    assert!(
        state
            .pinned_skills
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&selected_name)),
        "Space in /skills modal must pin the selected skill in TuiState"
    );

    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    );
    assert!(
        state.skills_modal.is_none(),
        "Enter in /skills modal must close modal"
    );
    assert_eq!(
        state.pending_skill.as_ref().map(|(n, _)| n.as_str()),
        Some(selected_name.as_str()),
        "Enter in /skills modal must queue the selected skill once"
    );

    state.handle_slash("skills");
    assert!(state.skills_modal.is_some());
    handle_key(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        state.skills_modal.is_none(),
        "Esc in /skills modal must close modal"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

struct MockCompactProvider {
    reply: String,
    seen_tools_count: std::sync::Mutex<Option<usize>>,
    seen_prompt: std::sync::Mutex<Option<String>>,
}

impl Provider for MockCompactProvider {
    fn name(&self) -> &str {
        "mock-compact"
    }

    fn complete(
        &self,
        request: &morpheus_runtime::providers::ProviderRequest,
    ) -> morpheus_runtime::Result<morpheus_runtime::providers::ProviderResponse> {
        *self.seen_tools_count.lock().unwrap() = Some(request.tools.len());
        let joined = request
            .messages
            .iter()
            .flat_map(|m| m.content.iter())
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        *self.seen_prompt.lock().unwrap() = Some(joined);
        Ok(morpheus_runtime::providers::ProviderResponse::final_text(
            self.reply.clone(),
            120,
            60,
        ))
    }
}

#[test]
fn real_compact_uses_llm_provider_preserves_marks_handles_and_supports_continue() {
    let long_goal = format!(
        "Refactor session authentication and preserve every invariant {}",
        "with detailed requirements ".repeat(15)
    );
    let handle = "sha256:abcdef0123456789abcdef0123456789";
    let mark =
        "task-auth [Marked] verifier=cargo-test artifact=src/auth.rs sha256:1111222233334444";
    let entries = vec![
        EntryKind::User {
            text: long_goal.clone(),
            expanded: None,
        },
        EntryKind::Assistant {
            harness: "morpheus".into(),
            text: "Updated token validation in src/auth.rs and ran tests.".into(),
            tools: vec![
                ToolPill {
                    call_id: None,
                    tool: "edit".into(),
                    summary: "src/auth.rs".into(),
                    elided: None,
                    is_error: false,
                    running: false,
                    started_at: None,
                    duration_ms: Some(15),
                },
                ToolPill {
                    call_id: None,
                    tool: "bash".into(),
                    summary: "cargo test auth_refresh_failed".into(),
                    elided: Some(handle.into()),
                    is_error: true,
                    running: false,
                    started_at: None,
                    duration_ms: Some(42),
                },
            ],
            footer: "ok".into(),
            thought: None,
        },
    ];

    // 1) LLM provider compaction: zero tools sent, focus passed, marks & handles preserved verbatim even if LLM omits them.
    let provider = MockCompactProvider {
        reply: "## Goal\nFix auth refresh.\n\n## Key Decisions\n- Keep token rotation atomic.\n\n## Modified Files & Symbols\n- `src/auth.rs`\n\n## Open Errors / Blockers\n- `auth_refresh_failed`\n\n## Verified Marks & Receipt Handles\n- (omitted by mock)\n\n## Next Steps\n- Fix refresh test.".into(),
        seen_tools_count: std::sync::Mutex::new(None),
        seen_prompt: std::sync::Mutex::new(None),
    };
    let res = build_compacted_context_with_provider(
        &entries,
        "morpheus",
        "preserve auth refresh error",
        &[mark.to_string()],
        &[handle.to_string()],
        Some((&provider, "mock-model")),
    )
    .expect("LLM compaction must succeed");
    assert!(res.output.used_llm);
    assert_eq!(*provider.seen_tools_count.lock().unwrap(), Some(0));
    assert!(
        provider
            .seen_prompt
            .lock()
            .unwrap()
            .as_deref()
            .unwrap_or("")
            .contains("preserve auth refresh error"),
        "focus must reach the compaction provider"
    );
    assert!(
        res.compacted.contains("Fix auth refresh."),
        "{}",
        res.compacted
    );
    assert!(
        res.compacted.contains(mark),
        "verified Mark must survive verbatim:\n{}",
        res.compacted
    );
    assert!(
        res.compacted.contains(handle),
        "sha256 receipt handle must survive verbatim:\n{}",
        res.compacted
    );

    // 2) Structured deterministic fallback (dry-run / offline / no-key): no 240-char stub,
    // preserves modified files, open errors, focus, Marks, and handles.
    let det = build_compacted_context_with_provider(
        &entries,
        "morpheus",
        "focus on token rotation",
        &[mark.to_string()],
        &[handle.to_string()],
        None,
    )
    .expect("deterministic compaction must succeed");
    assert!(!det.output.used_llm);
    assert!(det.compacted.contains("## Goal"), "{}", det.compacted);
    assert!(
        det.compacted.contains("focus on token rotation"),
        "{}",
        det.compacted
    );
    assert!(det.compacted.contains("src/auth.rs"), "{}", det.compacted);
    assert!(
        det.compacted.contains("auth_refresh_failed"),
        "{}",
        det.compacted
    );
    assert!(det.compacted.contains(mark), "{}", det.compacted);
    assert!(det.compacted.contains(handle), "{}", det.compacted);

    // 3) `/compact --continue <next instruction>` compacts context and immediately dispatches the next turn.
    let dir = std::env::temp_dir().join(format!("morpheus-compact-continue-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.dry_run = true;
    state.entries = entries;

    state.handle_slash("compact --continue fix the failing auth test");
    assert_eq!(
        state.last_prompt.as_deref(),
        Some("fix the failing auth test"),
        "/compact --continue must immediately dispatch the next instruction"
    );
    assert!(
        state
            .pending_handoff
            .as_deref()
            .is_some_and(|ctx| ctx.contains("## Goal") && ctx.contains("src/auth.rs")),
        "the dispatched turn must carry the structured compacted checkpoint: {:?}",
        state.pending_handoff
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn welcome_ui_absorption_receipt_renders_wide_and_narrow_with_zero_jargon() {
    use ratatui::backend::TestBackend;

    let p = TuiPalette::morpheus();
    let instructions = vec![
        morpheus_runtime::ProjectInstruction {
            path: PathBuf::from("/repo/AGENTS.md"),
            relative_path: "AGENTS.md".into(),
            source: "agents",
            sha256: "a".repeat(64),
            bytes: 1200,
            truncated: false,
            body: "workspace rules".into(),
            description: None,
            globs: Vec::new(),
            stream_patterns: Vec::new(),
            is_global: false,
            trigger: morpheus_runtime::RuleTrigger::AlwaysOn,
        },
        morpheus_runtime::ProjectInstruction {
            path: PathBuf::from("/repo/CLAUDE.md"),
            relative_path: "CLAUDE.md".into(),
            source: "claude",
            sha256: "b".repeat(64),
            bytes: 800,
            truncated: false,
            body: "claude rules".into(),
            description: None,
            globs: Vec::new(),
            stream_patterns: Vec::new(),
            is_global: false,
            trigger: morpheus_runtime::RuleTrigger::AlwaysOn,
        },
        morpheus_runtime::ProjectInstruction {
            path: PathBuf::from("/home/u/.config/morpheus/AGENTS.md"),
            relative_path: "~/.config/morpheus/AGENTS.md".into(),
            source: "morpheus-global",
            sha256: "c".repeat(64),
            bytes: 400,
            truncated: false,
            body: "global rules".into(),
            description: None,
            globs: Vec::new(),
            stream_patterns: Vec::new(),
            is_global: true,
            trigger: morpheus_runtime::RuleTrigger::AlwaysOn,
        },
    ];
    let receipt = AbsorptionReceipt::from_discovered(
        14,
        vec![
            "claude".into(),
            "codex".into(),
            "agy".into(),
            "opencode".into(),
            "pi".into(),
            "ollama".into(),
        ],
        &instructions,
        42,
        5,
        Some(19),
    );
    assert_eq!(receipt.elapsed_ms, 14);
    assert_eq!(receipt.rules_total, 3);
    assert_eq!(receipt.rules_workspace, 2);
    assert_eq!(receipt.rules_global, 1);
    assert_eq!(
        receipt.rule_labels,
        vec!["AGENTS.md", "CLAUDE.md", "global"]
    );
    assert_eq!(receipt.skills_count, 42);
    assert_eq!(receipt.mcp_servers_count, 5);
    assert_eq!(receipt.sessions_count, Some(19));

    let render_screen = |width: u16, height: u16| -> String {
        let lines = welcome_lines_with_receipt(&receipt, 1.5, width, height, &p);
        let backend = TestBackend::new(width, height);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| {
            let area = f.area();
            let para = if width < 96 {
                Paragraph::new(lines.clone()).wrap(Wrap { trim: false })
            } else {
                Paragraph::new(lines.clone())
            };
            f.render_widget(para, area);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let mut screen = String::new();
        for y in 0..height {
            for x in 0..width {
                screen.push_str(buf[(x, y)].symbol());
            }
            screen.push('\n');
        }
        screen
    };

    // Wide terminal (120x42): full block wordmark + single-line receipt + full quickstart.
    let wide = render_screen(120, 42);
    assert!(
        wide.contains("Absorbed from your machine in 14 ms (read-only, zero configs modified)"),
        "wide welcome must render the full absorption receipt header:\n{wide}"
    );
    assert!(
        wide.contains("claude · codex · agy · opencode · pi · ollama"),
        "wide welcome must list detected ready harnesses:\n{wide}"
    );
    assert!(
        wide.contains("3 rules (AGENTS.md, CLAUDE.md, global)"),
        "wide welcome must render exact rules count and labels:\n{wide}"
    );
    assert!(
        wide.contains("42 skills")
            && wide.contains("5 MCP servers")
            && wide.contains("19 sessions"),
        "wide welcome must render exact skills, MCP servers, and cached sessions counts:\n{wide}"
    );
    assert!(
        wide.contains("Ctrl+P hotswap mid-thread · /skills browse · /resume search all tools · /undo safe git rollback"),
        "wide welcome must render the plain-English quickstart footer:\n{wide}"
    );
    assert!(
        !wide.contains("P A R E T O") && !wide.contains("Tab to cycle roles"),
        "welcome screen must not contain legacy insider jargon:\n{wide}"
    );

    // Narrow terminal (46x42): graceful compact degradation without losing key receipt facts.
    let narrow = render_screen(46, 42);
    assert!(
        narrow.contains("M O R P H E U S"),
        "narrow welcome must fall back to compact wordmark:\n{narrow}"
    );
    assert!(
        narrow.contains("Absorbed from your machine in 14 ms"),
        "narrow welcome must preserve absorption timing headline:\n{narrow}"
    );
    assert!(
        narrow.contains("(read-only, zero configs modified)"),
        "narrow welcome must preserve read-only assurance:\n{narrow}"
    );
    assert!(
        narrow.contains("42 skills")
            && narrow.contains("5 MCP servers")
            && narrow.contains("19 sessions")
            && narrow.contains("3 rules"),
        "narrow welcome must preserve exact counts:\n{narrow}"
    );
    assert!(
        narrow.contains("Ctrl+P hotswap mid-thread") && narrow.contains("/undo safe git rollback"),
        "narrow welcome must preserve plain-English quickstart lines:\n{narrow}"
    );
    assert!(
        !narrow.contains("P A R E T O") && !narrow.contains("Tab to cycle roles"),
        "narrow welcome must not contain legacy insider jargon:\n{narrow}"
    );
}

#[test]
fn welcome_ui_hermetic_path_detection_orders_ready_harnesses() {
    let dir = std::env::temp_dir().join(format!("morpheus-welcome-path-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    for bin in ["pi", "claude", "codex", "ollama"] {
        let p = dir.join(bin);
        std::fs::write(&p, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
        }
    }
    let found = detect_ready_harnesses_in_path(Some(dir.as_os_str()), false);
    assert_eq!(found, vec!["claude", "codex", "pi", "ollama"]);

    // Empty PATH with OLLAMA_HOST set still reports ollama ready.
    let ollama_only = detect_ready_harnesses_in_path(None, true);
    assert_eq!(ollama_only, vec!["ollama"]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn harness_tax_telemetry_formats_wide_pill_elides_narrow_and_renders_inspector_breakdown() {
    use ratatui::backend::TestBackend;

    // Lazy MCP inventory parser counts cached tools cleanly and ignores uncached `(lazy)` entries.
    let inv = "<mcp_servers>\nMCP tools are loaded lazily.\n- github (18 tools)\n- linear (1 tool)\n- postgres (lazy)\n</mcp_servers>";
    assert_eq!(parse_lazy_inventory_tool_count(inv), 19);

    let mut tax = HarnessTaxTelemetry {
        rules_tokens_est: 420,
        skills_tokens_est: 280,
        tool_schema_tokens_est: 700,
        active_tools_count: 8,
        mcp_lazy_active: false,
        mcp_servers_enabled: 1,
        mcp_deferred_tools: 0,
        mcp_lazy_saved_tokens_est: 0,
        last_turn_cached_input_tokens: 0,
        last_turn_uncached_input_tokens: 0,
        last_turn_cache_creation_tokens: 0,
        has_provider_cache_report: false,
    };

    // Narrow terminals (<100 cols) hide the extra pill completely.
    assert_eq!(tax.format_status_pill(80), None);
    assert_eq!(tax.format_status_pill(99), None);

    // Wide terminal (>=100 cols) shows compact overhead estimate.
    assert_eq!(tax.format_status_pill(100).as_deref(), Some("tax 1.4k tok"));

    // Deferred MCP lazy mode surfaces schema token savings cleanly.
    tax.mcp_lazy_active = true;
    tax.mcp_servers_enabled = 3;
    tax.mcp_deferred_tools = 46;
    tax.mcp_lazy_saved_tokens_est = 18_000;
    assert_eq!(
        tax.format_status_pill(110).as_deref(),
        Some("MCP lazy -18.0k tok")
    );
    assert_eq!(
        tax.format_status_pill(140).as_deref(),
        Some("tax 1.4k · MCP lazy -18.0k tok")
    );

    // Provider cached vs uncached breakdown appears on wide terminals and in the inspector.
    tax.record_turn_usage(
        "claude",
        Some(TurnUsage {
            tokens: TokenTotals {
                input_tokens: 1_800,
                output_tokens: 450,
                cached_input_tokens: 12_400,
                cache_creation_input_tokens: 600,
            },
            context_used: None,
            window_tokens: None,
            accounting: Some(morpheus_runtime::InputTokenAccounting::UncachedOnly),
        }),
    );
    assert!(tax.has_provider_cache_report);
    assert_eq!(tax.last_turn_cached_input_tokens, 12_400);
    assert_eq!(tax.last_turn_uncached_input_tokens, 1_800);
    assert_eq!(tax.last_turn_cache_creation_tokens, 600);
    let wide_pill = tax
        .format_status_pill(150)
        .expect("wide terminal must format harness tax pill");
    assert!(
        wide_pill.contains("MCP lazy -18.0k tok") && wide_pill.contains("12.4kc/1.8ku"),
        "wide pill must include lazy MCP savings and cached/uncached ratio: {wide_pill}"
    );
    assert_eq!(tax.format_status_pill(99), None);

    // Render top bar at narrow (90 cols) vs wide (160 cols) and verify graceful elision.
    let dir = std::env::temp_dir().join(format!("morpheus-harness-tax-ui-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.harness_tax = tax.clone();
    let p = TuiPalette::morpheus();

    let render_bar = |state: &mut TuiState, width: u16| -> String {
        let backend = TestBackend::new(width, 1);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| draw_top_bar(f, f.area(), state, &p)).unwrap();
        let buf = term.backend().buffer();
        (0..width).map(|x| buf[(x, 0)].symbol()).collect()
    };

    let narrow_bar = render_bar(&mut state, 90);
    assert!(
        !narrow_bar.contains("MCP lazy") && !narrow_bar.contains("tax "),
        "narrow (<100 col) top bar must elide harness tax pill:\n{narrow_bar}"
    );
    let wide_bar = render_bar(&mut state, 160);
    assert!(
        wide_bar.contains("MCP lazy -18.0k tok"),
        "wide top bar must render harness tax pill:\n{wide_bar}"
    );

    // Inspector drawer renders the full HARNESS TAX breakdown.
    let backend = TestBackend::new(56, 36);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| draw_inspector(f, f.area(), &state, &p))
        .unwrap();
    let buf = term.backend().buffer();
    let mut inspector_screen = String::new();
    for y in 0..36 {
        for x in 0..56 {
            inspector_screen.push_str(buf[(x, y)].symbol());
        }
        inspector_screen.push('\n');
    }
    assert!(
        inspector_screen.contains("HARNESS TAX"),
        "inspector must render HARNESS TAX section:\n{inspector_screen}"
    );
    assert!(
        inspector_screen.contains("~1.4k tok")
            && inspector_screen.contains("rules 420")
            && inspector_screen.contains("skills 280")
            && inspector_screen.contains("8 active (~700 tok)"),
        "inspector must show detailed prompt/rules/skills/tools overhead breakdown:\n{inspector_screen}"
    );
    assert!(
        inspector_screen.contains("lazy · 3 srv · 46 deferred (-18.0k tok)"),
        "inspector must show lazy MCP savings:\n{inspector_screen}"
    );
    assert!(
        inspector_screen.contains("12.4k cached · 1.8k uncached")
            && inspector_screen.contains("600 write"),
        "inspector must show provider cached vs uncached breakdown:\n{inspector_screen}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn compact_uses_deterministic_zero_llm_blackhole_by_default_with_stats_and_llm_opt_in() {
    // 1) Argument parsing: zero-LLM blackhole by default, `--llm` explicit opt-in.
    assert_eq!(
        parse_compact_args(""),
        CompactCommandArgs {
            focus: String::new(),
            continue_prompt: None,
            use_llm: false,
        }
    );
    assert_eq!(
        parse_compact_args("preserve parser invariants"),
        CompactCommandArgs {
            focus: "preserve parser invariants".into(),
            continue_prompt: None,
            use_llm: false,
        }
    );
    assert_eq!(
        parse_compact_args("--next run cargo test"),
        CompactCommandArgs {
            focus: "run cargo test".into(),
            continue_prompt: Some("run cargo test".into()),
            use_llm: false,
        }
    );
    assert_eq!(
        parse_compact_args("--llm"),
        CompactCommandArgs {
            focus: String::new(),
            continue_prompt: None,
            use_llm: true,
        }
    );
    assert_eq!(
        parse_compact_args("--llm --continue ship the fix"),
        CompactCommandArgs {
            focus: "ship the fix".into(),
            continue_prompt: Some("ship the fix".into()),
            use_llm: true,
        }
    );
    assert_eq!(
        parse_compact_args("focus on jwt --llm -- run auth tests"),
        CompactCommandArgs {
            focus: "focus on jwt".into(),
            continue_prompt: Some("run auth tests".into()),
            use_llm: true,
        }
    );

    // 2) Build a multi-turn transcript with superseded file reads, errors, verified marks,
    //    and sha256 receipt handles. Verify 0 LLM provider calls on the default path.
    struct PanicIfCalledProvider {
        calls: std::sync::atomic::AtomicUsize,
    }
    impl morpheus_runtime::providers::Provider for PanicIfCalledProvider {
        fn name(&self) -> &str {
            "forbidden-llm"
        }
        fn complete(
            &self,
            _request: &morpheus_runtime::providers::ProviderRequest,
        ) -> morpheus_runtime::Result<morpheus_runtime::providers::ProviderResponse> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            panic!("default /compact must make 0 LLM calls");
        }
    }

    let handle = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let mark =
        "task-parser-7 [Marked] verifier=cargo_test artifact=src/parser.rs sha256:fedcba9876543210";
    let entries = vec![
        EntryKind::User {
            text: "Fix parser escape handling in src/parser.rs without breaking streaming.".into(),
            expanded: None,
        },
        EntryKind::Assistant {
            harness: "morpheus".into(),
            text: format!(
                "<think>internal noisy scratchpad {}</think>Read src/parser.rs first.",
                "scratch ".repeat(60)
            ),
            tools: vec![ToolPill {
                call_id: None,
                tool: "read".into(),
                summary: "src/parser.rs".into(),
                elided: Some(handle.into()),
                is_error: false,
                running: false,
                started_at: None,
                duration_ms: Some(4),
            }],
            footer: "ok".into(),
            thought: None,
        },
        EntryKind::User {
            text: "Now patch src/parser.rs and re-run the failing test.".into(),
            expanded: None,
        },
        EntryKind::Assistant {
            harness: "morpheus".into(),
            text: "Edited src/parser.rs and hit one remaining parse_token_failed error.".into(),
            tools: vec![
                ToolPill {
                    call_id: None,
                    tool: "edit".into(),
                    summary: "src/parser.rs".into(),
                    elided: None,
                    is_error: false,
                    running: false,
                    started_at: None,
                    duration_ms: Some(9),
                },
                ToolPill {
                    call_id: None,
                    tool: "bash".into(),
                    summary: "cargo test parse_token_failed".into(),
                    elided: Some(handle.into()),
                    is_error: true,
                    running: false,
                    started_at: None,
                    duration_ms: Some(120),
                },
            ],
            footer: "ok".into(),
            thought: None,
        },
    ];

    let forbidden = PanicIfCalledProvider {
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let parsed_default = parse_compact_args("focus on escape handling");
    let provider_arg: Option<(&dyn morpheus_runtime::providers::Provider, &str)> =
        if parsed_default.use_llm {
            Some((&forbidden, "forbidden-model"))
        } else {
            None
        };
    let res = build_compacted_context_with_provider(
        &entries,
        "morpheus",
        &parsed_default.focus,
        &[mark.to_string()],
        &[handle.to_string()],
        provider_arg,
    )
    .expect("blackhole compaction result");

    assert_eq!(
        forbidden.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "default /compact must make zero LLM calls"
    );
    assert!(!res.output.used_llm);
    assert!(
        res.compacted.contains("blackhole"),
        "compacted header must tag blackhole mode:\n{}",
        res.compacted
    );
    assert!(
        res.compacted.contains("focus on escape handling"),
        "focus must survive verbatim:\n{}",
        res.compacted
    );
    assert!(
        res.compacted.contains("src/parser.rs"),
        "file path must survive verbatim:\n{}",
        res.compacted
    );
    assert!(
        res.compacted.contains("parse_token_failed"),
        "unresolved error must survive verbatim:\n{}",
        res.compacted
    );
    assert!(
        res.compacted.contains(mark),
        "verified Mark must survive verbatim:\n{}",
        res.compacted
    );
    assert!(
        res.compacted.contains(handle),
        "sha256 receipt handle must survive verbatim:\n{}",
        res.compacted
    );
    assert!(
        res.output.deduped_reads >= 1,
        "stale read of src/parser.rs before edit must be collapsed (deduped_reads={})",
        res.output.deduped_reads
    );

    let stats = format_compaction_stats_line(&res);
    assert!(
        stats.starts_with("blackhole compacted: ")
            && stats.contains("0 LLM tokens")
            && stats.contains("stale read collapsed")
            && stats.contains("% saved"),
        "stats line must report blackhole compression metrics:\n{stats}"
    );

    // 3) End-to-end `/compact` slash handler reports blackhole stats & supports `--next`.
    let dir = std::env::temp_dir().join(format!("morpheus-compact-blackhole-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.entries = entries;

    state.handle_slash("compact focus on escape handling");
    let compacted_ctx = state
        .resumed_context
        .as_deref()
        .expect("/compact must arm resumed_context");
    assert!(compacted_ctx.contains("blackhole"));
    assert!(compacted_ctx.contains("src/parser.rs"));
    assert!(compacted_ctx.contains(handle));

    let notice_body = state
        .entries
        .iter()
        .rev()
        .find_map(|e| match e {
            EntryKind::System { title, body, .. } if title == "context compacted" => Some(body),
            _ => None,
        })
        .expect("/compact must emit a context compacted system notice");
    assert!(
        notice_body.contains("blackhole compacted:") && notice_body.contains("0 LLM tokens"),
        "system notice must display deterministic blackhole stats:\n{notice_body}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

fn buffer_text(buf: &ratatui::buffer::Buffer) -> String {
    let area = buf.area;
    let mut out = String::new();
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn failover_ui_429_trigger_tab_cycle_esc_dismiss_and_enter_hotswap() {
    use morpheus_runtime::failover::{
        detect_failover_trigger, extract_http_status, FailoverCandidate, FailoverPlan,
        FailoverReason, FailoverSuggestion,
    };

    let err_text = "HTTP 429 rate_limit_error: too many requests on claude";
    let status = extract_http_status(err_text);
    assert_eq!(status, Some(429));
    let reason = detect_failover_trigger(err_text, status).expect("429 triggers failover");
    assert_eq!(reason, FailoverReason::RateLimit429);
    assert_eq!(
        detect_failover_trigger("5-hour usage limit reached on claude", None),
        Some(FailoverReason::QuotaExceeded)
    );

    let c1 = FailoverCandidate {
        harness: "codex".into(),
        provider: "openai".into(),
        model: "gpt-5.4".into(),
        api_key_env: None,
        readiness: "codex CLI on PATH".into(),
        auth_ready: true,
    };
    let c2 = FailoverCandidate {
        harness: "agy".into(),
        provider: "google".into(),
        model: "gemini-3.1-pro".into(),
        api_key_env: None,
        readiness: "agy CLI on PATH".into(),
        auth_ready: true,
    };
    let c3 = FailoverCandidate {
        harness: "morpheus".into(),
        provider: "anthropic".into(),
        model: "claude-sonnet-4-6".into(),
        api_key_env: Some("ANTHROPIC_API_KEY".into()),
        readiness: "ANTHROPIC_API_KEY set".into(),
        auth_ready: true,
    };
    let plan = FailoverPlan {
        failed_harness: "claude".into(),
        failed_provider: None,
        reason,
        suggestion: FailoverSuggestion {
            primary: c1.clone(),
            candidates: vec![c1.clone(), c2.clone(), c3.clone()],
        },
        selected_index: 0,
    };
    let mut banner =
        FailoverBanner::from_plan(plan, "fix the auth retry loop".into(), false, Vec::new());

    let summary = banner.summary_text();
    assert!(
        summary.contains("⚡ Rate limit / quota hit on claude"),
        "{summary}"
    );
    assert!(summary.contains("[Enter] hotswap to codex"), "{summary}");
    assert!(summary.contains("(sealed handoff + retry)"), "{summary}");
    assert!(summary.contains("[Tab] next option (1/3)"), "{summary}");
    assert!(summary.contains("[Esc] dismiss"), "{summary}");

    // Render into a TestBackend buffer and verify visible banner text.
    let backend = ratatui::backend::TestBackend::new(130, 1);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    let palette = TuiPalette::builtin("morpheus").unwrap();
    terminal
        .draw(|f| {
            let area = f.area();
            draw_failover_banner(f, area, &banner, &palette);
        })
        .unwrap();
    let rendered = buffer_text(terminal.backend().buffer());
    assert!(rendered.contains("Rate limit / quota hit"), "{rendered}");
    assert!(rendered.contains("hotswap to codex"), "{rendered}");
    assert!(rendered.contains("[Enter]"), "{rendered}");
    assert!(rendered.contains("[Tab]"), "{rendered}");
    assert!(rendered.contains("[Esc]"), "{rendered}");

    // Non-blocking when user is typing in composer: Enter and Tab pass through; Esc still dismisses.
    assert!(matches!(
        banner.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), false),
        FailoverBannerAction::None
    ));
    assert!(matches!(
        banner.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), false),
        FailoverBannerAction::None
    ));
    assert!(matches!(
        banner.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), false),
        FailoverBannerAction::Dismissed
    ));

    // Tab cycles candidate harnesses when composer is empty.
    assert_eq!(banner.selected().harness, "codex");
    assert!(matches!(
        banner.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), true),
        FailoverBannerAction::Cycled
    ));
    assert_eq!(banner.selected().harness, "agy");
    assert!(matches!(
        banner.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), true),
        FailoverBannerAction::Cycled
    ));
    assert_eq!(banner.selected().harness, "morpheus");
    assert!(matches!(
        banner.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), true),
        FailoverBannerAction::Cycled
    ));
    assert_eq!(banner.selected().harness, "codex");

    // Enter triggers 1-keystroke HotswapAndRetry with the exact interrupted prompt.
    let action = banner.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), true);
    match action {
        FailoverBannerAction::HotswapAndRetry(req) => {
            assert_eq!(req.failed_harness, "claude");
            assert_eq!(req.target.harness, "codex");
            assert_eq!(req.reason, FailoverReason::RateLimit429);
            assert_eq!(req.prompt, "fix the auth retry loop");
            assert!(!req.internal);
        }
        other => panic!("expected HotswapAndRetry, got {other:?}"),
    }

    // Wire into TuiState: Esc dismisses cleanly; hotswap seals HandoffPacket and switches harness.
    let dir = std::env::temp_dir().join(format!("morpheus-failover-ui-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.harness = "claude".into();
    state.entries.push(EntryKind::User {
        text: "fix the auth retry loop".into(),
        expanded: None,
    });
    state.failover_banner = Some(banner.clone());

    handle_key(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        state.failover_banner.is_none(),
        "Esc must dismiss failover banner"
    );

    state.failover_banner = Some(banner);
    assert!(state.prepare_failover_candidate_hotswap("claude", &c1, reason));
    assert!(state.failover_banner.is_none());
    assert_eq!(state.harness, "codex");
    assert!(state.failover_tried.iter().any(|h| h == "claude"));
    let handoff = state
        .resumed_context
        .as_deref()
        .expect("failover hotswap must seal a HandoffPacket");
    assert!(
        handoff.contains("fix the auth retry loop"),
        "sealed handoff must carry prior intent:\n{handoff}"
    );
    assert!(state.entries.iter().any(|e| matches!(
        e,
        EntryKind::System { title, body, .. }
            if title.contains("failover hotswap") && body.contains("claude ->")
    )));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slash_hooks_goal_and_sandbox_pills_render_cleanly() {
    use morpheus_runtime::{SandboxBackend, SandboxMode, SandboxProbe};

    let dir = std::env::temp_dir().join(format!("morpheus-hooks-goal-tui-{}", new_req_id()));
    std::fs::create_dir_all(dir.join(".agents")).unwrap();
    std::fs::write(
        dir.join(".agents").join("hooks.json"),
        r#"{"PreToolUse":[{"matcher":"bash","command":"echo","args":["ok"]}]}"#,
    )
    .unwrap();

    let (_app, _engine, mut state) = plan_test_state(&dir);

    // Hermetic untrusted check: workspace hooks are skipped and surfaced clearly.
    let untrusted_report =
        crate::commands::format_hooks_report(&HookRegistry::discover_for(&dir, false));
    assert!(
        untrusted_report.contains("workspace trust: untrusted"),
        "{untrusted_report}"
    );
    assert!(
        untrusted_report.contains("hooks.json"),
        "{untrusted_report}"
    );

    // `/hooks` slash command renders the live discovered hooks report.
    state.handle_slash("hooks");
    let hooks_body = state
        .entries
        .iter()
        .rev()
        .find_map(|e| match e {
            EntryKind::System { title, body, .. } if title == "hooks" => Some(body.as_str()),
            _ => None,
        })
        .expect("/hooks must emit a system entry");
    assert!(hooks_body.contains("workspace trust:"), "{hooks_body}");
    assert!(hooks_body.contains("hooks.json"), "{hooks_body}");

    // `/goal <objective>` activates goal mode and surfaces indicator in top bar + composer + bottom bar.
    state.handle_slash("goal ship phase 3 with zero warnings");
    assert_eq!(
        state.goal_mode.as_deref(),
        Some("ship phase 3 with zero warnings")
    );

    // Active `--sandbox` pill renders `sandbox:bwrap` (and `sandbox:sbpl` on macOS).
    state.sandbox_mode = SandboxMode::Auto;
    state.sandbox_probe = SandboxProbe {
        backend: SandboxBackend::Bwrap,
        executable: Some(PathBuf::from("/usr/bin/bwrap")),
        landlock_available: true,
        userns_available: true,
        detail: "bubblewrap ready".into(),
    };

    let backend = ratatui::backend::TestBackend::new(140, 20);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|f| draw(f, &mut state)).unwrap();
    let screen = buffer_text(terminal.backend().buffer());
    assert!(
        screen.contains("sandbox:bwrap"),
        "top bar must show sandbox:bwrap:\n{screen}"
    );
    assert!(
        screen.contains("◎ goal"),
        "top bar must show ◎ goal pill:\n{screen}"
    );
    assert!(
        screen.contains("goal: ship phase 3"),
        "composer must indicate active goal:\n{screen}"
    );

    // Verify SBPL pill label rendering too.
    state.sandbox_probe.backend = SandboxBackend::SandboxExec;
    terminal.draw(|f| draw(f, &mut state)).unwrap();
    let screen_sbpl = buffer_text(terminal.backend().buffer());
    assert!(
        screen_sbpl.contains("sandbox:sbpl"),
        "top bar must show sandbox:sbpl:\n{screen_sbpl}"
    );

    // `/goal off` clears goal mode cleanly.
    state.handle_slash("goal off");
    assert!(state.goal_mode.is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slash_complete_extraction_regressions() {
    assert!(is_morpheus_command("/hooks"));
    assert!(is_morpheus_command("/goal"));
    assert!(SLASH_COMMANDS.iter().any(|(c, _)| *c == "/hooks"));
    assert!(SLASH_COMMANDS.iter().any(|(c, _)| *c == "/goal"));

    let ctx = SlashCompleteCtx::default();
    let goal_args = matching_slash_commands_with_ctx("/goal ", "morpheus", &[], &[], &ctx);
    assert!(
        goal_args.iter().any(|m| m.cmd == "/goal off"),
        "expected /goal off completion: {goal_args:?}"
    );

    // Native passthrough `/agy:goal` remains accessible even though `/goal` is now a Morpheus builtin.
    assert_eq!(
        parse_harness_passthrough_command("agy:goal"),
        Some(("agy", "goal"))
    );
    let agy_goal = matching_slash_commands_with_ctx("/agy:g", "agy", &[], &[], &ctx);
    assert!(
        agy_goal.iter().any(|m| m.cmd == "/agy:goal"),
        "expected /agy:goal passthrough completion: {agy_goal:?}"
    );

    // Discovered harness commands never shadow `/hooks` or `/goal`.
    let dir = std::env::temp_dir().join(format!("morpheus-slash-extract-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let discovered = discover_harness_commands(&dir, "agy");
    assert!(
        !discovered
            .iter()
            .any(|(name, _)| name == "goal" || name == "hooks"),
        "Morpheus builtins must not be shadowed by harness discovery: {discovered:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bug_4c_failover_hotswap_isolates_base_url_and_api_key_env_across_providers() {
    use morpheus_runtime::failover::{FailoverCandidate, FailoverReason};
    use morpheus_runtime::models::DiscoveredModel;

    let dir = std::env::temp_dir().join(format!("morpheus-bug4c-failover-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, engine, mut state) = plan_test_state(&dir);

    // Seed active state on Provider A (Anthropic with custom proxy URL & key).
    state.harness = "morpheus".into();
    state.provider = Some("anthropic".into());
    state.model = "claude-sonnet-4-6".into();
    state.base_url = Some("https://anthropic-proxy.example/v1".into());
    state.api_key_env = Some("ANTHROPIC_CUSTOM_KEY".into());

    // Unrelated default_model for "morpheus" belongs to Provider A.
    let provider_a_default = DiscoveredModel {
        id: "claude-sonnet-4-6".into(),
        display_name: None,
        provider: Some("anthropic".into()),
        tier: ModelTier::Frontier,
        source: "models.toml".into(),
        available: true,
        note: None,
        base_url: Some("https://anthropic-proxy.example/v1".into()),
        api_key_env: Some("ANTHROPIC_CUSTOM_KEY".into()),
        is_default: true,
    };

    // Case 1: Cross-provider failover to OpenAI with explicit api_key_env.
    let openai_target = FailoverCandidate {
        harness: "morpheus".into(),
        provider: "openai".into(),
        model: "gpt-4o".into(),
        api_key_env: Some("OPENAI_API_KEY".into()),
        readiness: "OPENAI_API_KEY".into(),
        auth_ready: true,
    };
    assert!(state.prepare_failover_candidate_hotswap_with_default(
        "morpheus",
        &openai_target,
        FailoverReason::RateLimit429,
        Some(provider_a_default.clone()),
    ));
    assert_eq!(state.provider.as_deref(), Some("openai"));
    assert_eq!(state.model, "gpt-4o");
    assert_eq!(
        state.base_url, None,
        "Provider A base_url must NEVER leak onto Provider B during failover"
    );
    assert_eq!(state.api_key_env.as_deref(), Some("OPENAI_API_KEY"));

    let profile = engine.profile(&state.role).unwrap().clone();
    let resolved_openai = resolve_worker_provider_config(
        &profile,
        state.provider.as_deref().unwrap(),
        &state.model,
        state.base_url.as_deref(),
        state.api_key_env.as_deref(),
        None,
        None,
    )
    .expect("resolve openai failover config");
    assert!(
        resolved_openai.base_url.contains("api.openai.com"),
        "expected canonical OpenAI base_url, got {}",
        resolved_openai.base_url
    );
    assert_eq!(resolved_openai.api_key_env, "OPENAI_API_KEY");

    // Case 2: Cross-provider failover to Ollama where target.api_key_env is None.
    // Must NEVER copy Provider A's base_url OR fallback api_key_env!
    let ollama_target = FailoverCandidate {
        harness: "morpheus".into(),
        provider: "ollama".into(),
        model: "kimi-k2.6:cloud".into(),
        api_key_env: None,
        readiness: "local ollama".into(),
        auth_ready: true,
    };
    assert!(state.prepare_failover_candidate_hotswap_with_default(
        "morpheus",
        &ollama_target,
        FailoverReason::QuotaExceeded,
        Some(provider_a_default.clone()),
    ));
    assert_eq!(state.provider.as_deref(), Some("ollama"));
    assert_eq!(state.model, "kimi-k2.6:cloud");
    assert_eq!(
        state.base_url, None,
        "Anthropic base_url must not leak to Ollama"
    );
    assert_eq!(
        state.api_key_env, None,
        "Anthropic api_key_env must not leak as fallback to Ollama"
    );

    // Case 3: Same-provider matching (provider, model) DOES preserve its own endpoint/key.
    let same_provider_target = FailoverCandidate {
        harness: "morpheus".into(),
        provider: "anthropic".into(),
        model: "claude-sonnet-4-6".into(),
        api_key_env: None,
        readiness: "ANTHROPIC_CUSTOM_KEY".into(),
        auth_ready: true,
    };
    assert!(state.prepare_failover_candidate_hotswap_with_default(
        "claude",
        &same_provider_target,
        FailoverReason::Overloaded529,
        Some(provider_a_default),
    ));
    assert_eq!(state.provider.as_deref(), Some("anthropic"));
    assert_eq!(
        state.base_url.as_deref(),
        Some("https://anthropic-proxy.example/v1")
    );
    assert_eq!(state.api_key_env.as_deref(), Some("ANTHROPIC_CUSTOM_KEY"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bug_5e_tui_compact_reduces_wire_context_and_preserves_across_turn_2_plus() {
    let dir = std::env::temp_dir().join(format!("morpheus-bug5e-compact-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.harness = "morpheus".into();

    let noise_b = format!(
        "{} UNIQUE_TAIL_BLOAT_99999",
        "verbose diagnostic filler line with ordinary prose text. ".repeat(160)
    );
    state.push_entry(EntryKind::User {
        text: "Investigate src/auth_token.rs bug.".into(),
        expanded: None,
    });
    state.push_entry(EntryKind::Assistant {
        harness: "morpheus".into(),
        text: format!("Found issue in src/auth_token.rs.\n\nVerbose trace dump:\n{noise_b}"),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });
    state.push_entry(EntryKind::User {
        text: "Check retry backoff in src/retry_loop.rs.".into(),
        expanded: None,
    });
    state.push_entry(EntryKind::Assistant {
        harness: "morpheus".into(),
        text: format!("Checked src/retry_loop.rs.\n\nVerbose trace dump:\n{noise_b}"),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });

    let msg_text = |m: &Message| -> String {
        m.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let pre_compact_history = builtin_conversation_history(&state.entries);
    let pre_compact_wire_bytes: usize = pre_compact_history
        .iter()
        .map(|m| msg_text(m).len())
        .sum::<usize>()
        + "follow up 1".len();
    assert!(
        pre_compact_wire_bytes > 10_000,
        "pre-compact wire context should be substantial: {pre_compact_wire_bytes}"
    );

    // Run `/compact`.
    state.handle_slash("compact focus on auth_token");
    let compacted_snapshot = state
        .resumed_context
        .clone()
        .expect("/compact must arm resumed_context");
    assert!(compacted_snapshot.contains("MORPHEUS COMPACTED CONTEXT"));
    assert!(compacted_snapshot.contains("src/auth_token.rs"));

    // Turn 1 after `/compact`: must NOT double context by including pre-compact entries!
    let (t1_history, t1_prompt, _) =
        state.prepare_turn_wire_inputs("follow up 1".into(), "follow up 1", &[], false);
    assert!(
        t1_history.is_empty(),
        "Turn 1 after /compact must not replay pre-compact history alongside compacted context (got {} msgs)",
        t1_history.len()
    );
    assert!(t1_prompt.contains("MORPHEUS COMPACTED CONTEXT"));
    assert!(t1_prompt.contains("src/auth_token.rs"));
    assert!(t1_prompt.contains("follow up 1"));
    assert!(!t1_prompt.contains("UNIQUE_TAIL_BLOAT_99999"));
    assert!(
        t1_prompt.len() * 2 < pre_compact_wire_bytes,
        "Turn 1 wire size ({}) must be strictly reduced (< half of pre-compact wire size {pre_compact_wire_bytes})",
        t1_prompt.len()
    );

    // If Turn 1 is cancelled / errors before completing, restore_pending_handoff must recover cleanly.
    state.restore_pending_handoff();
    assert_eq!(
        state.resumed_context.as_deref(),
        Some(compacted_snapshot.as_str()),
        "cancelled Turn 1 must restore compacted resumed_context"
    );
    let (t1_retry_history, t1_retry_prompt, _) =
        state.prepare_turn_wire_inputs("follow up 1 retry".into(), "follow up 1 retry", &[], false);
    assert!(
        t1_retry_history.is_empty(),
        "retry of Turn 1 must still not replay pre-compact history"
    );
    assert!(t1_retry_prompt.contains("MORPHEUS COMPACTED CONTEXT"));

    // Simulate Turn 1 succeeding via poll_worker.
    let (tx1, rx1) = mpsc::channel();
    state.worker_rx = Some(rx1);
    tx1.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
        acp_session_id: None,
        harness: "morpheus".into(),
        text: "Turn 1 finished auth_token fix".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        usage: None,
    })))
    .unwrap();
    state.poll_worker();
    assert!(state.resumed_context.is_none());
    assert!(state.pending_handoff.is_none());

    // Turn 2 after `/compact`: must preserve compacted context AND Turn 1 without resurrecting pre-compact bloat!
    let (t2_history, t2_prompt, _) =
        state.prepare_turn_wire_inputs("follow up 2".into(), "follow up 2", &[], false);
    assert_eq!(
        t2_history.len(),
        2,
        "Turn 2 must carry only post-compact Turn 1 pair (got {} msgs)",
        t2_history.len()
    );
    assert_eq!(
        msg_text(&t2_history[0]),
        t1_retry_prompt,
        "Turn 2 message[0] must preserve compacted context byte-identically to Turn 1 for KV cache stability"
    );
    assert_eq!(msg_text(&t2_history[1]), "Turn 1 finished auth_token fix");
    assert_eq!(t2_prompt, "follow up 2");
    assert!(
        t2_history
            .iter()
            .all(|m| !msg_text(m).contains("UNIQUE_TAIL_BLOAT_99999")),
        "Turn 2 must never resurrect pre-compact bloat"
    );

    // Complete Turn 2 and check Turn 3 preserves compacted context as well.
    let (tx2, rx2) = mpsc::channel();
    state.worker_rx = Some(rx2);
    tx2.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
        acp_session_id: None,
        harness: "morpheus".into(),
        text: "Turn 2 verified tests".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        usage: None,
    })))
    .unwrap();
    state.poll_worker();

    let (t3_history, t3_prompt, _) =
        state.prepare_turn_wire_inputs("follow up 3".into(), "follow up 3", &[], false);
    assert_eq!(t3_history.len(), 4);
    assert!(msg_text(&t3_history[0]).contains("MORPHEUS COMPACTED CONTEXT"));
    assert!(msg_text(&t3_history[0]).contains("src/auth_token.rs"));
    assert_eq!(t3_prompt, "follow up 3");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bug_7a_draw_handles_tiny_terminal_sizes_without_panicking() {
    use morpheus_runtime::acp::{AcpPermissionOption, AcpPermissionRequest};
    use morpheus_runtime::failover::{
        FailoverCandidate, FailoverPlan, FailoverReason, FailoverSuggestion,
    };
    use ratatui::backend::TestBackend;

    let dir = std::env::temp_dir().join(format!("morpheus-bug7-tiny-draw-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    let tiny_sizes: &[(u16, u16)] = &[
        (0, 0),
        (1, 1),
        (2, 2),
        (5, 2),
        (10, 3),
        (10, 4),
        (10, 5),
        (10, 6),
        (10, 7),
        (20, 4),
    ];

    // 1) Empty welcome screen across all tiny sizes.
    for &(w, h) in tiny_sizes {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &mut state)).unwrap();
    }

    // 2) Populated transcript + multiline input + slash hints + orchestrator + failover banner + inspector.
    state.role = "orchestrator".into();
    state.show_inspector = true;
    state.push_entry(EntryKind::User {
        text: "first line\nsecond line".into(),
        expanded: None,
    });
    state.push_entry(EntryKind::Assistant {
        harness: "morpheus".into(),
        text: "some response text with **markdown**".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: Some("thinking".into()),
    });
    state.input = "/co".into();
    state.cursor = state.input.len();
    state.role_toast = Some("toast message".into());
    for &(w, h) in tiny_sizes {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &mut state)).unwrap();
    }

    // Switch input to multiline non-slash text and add failover banner.
    state.input = "line one\nline two\nline three\nline four".into();
    state.cursor = state.input.len();
    let cand = FailoverCandidate {
        harness: "codex".into(),
        provider: "openai".into(),
        model: "gpt-6-luna".into(),
        api_key_env: None,
        readiness: "OPENAI_API_KEY".into(),
        auth_ready: true,
    };
    state.failover_banner = Some(FailoverBanner::from_plan(
        FailoverPlan {
            failed_harness: "claude".into(),
            failed_provider: Some("anthropic".into()),
            reason: FailoverReason::RateLimit429,
            suggestion: FailoverSuggestion {
                primary: cand.clone(),
                candidates: vec![cand],
            },
            selected_index: 0,
        },
        "retry me".into(),
        false,
        Vec::new(),
    ));
    for &(w, h) in tiny_sizes {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &mut state)).unwrap();
    }
    state.failover_banner = None;

    // 3) Every modal/overlay open across all tiny sizes.
    // Approval modal
    let (tx, _rx) = mpsc::channel();
    state.approval_modal = Some(ApprovalModal {
        request: AcpPermissionRequest {
            title: "Run cargo test?".into(),
            tool_name: Some("bash".into()),
            tool_kind: Some("execute".into()),
            options: vec![AcpPermissionOption {
                option_id: "allow".into(),
                name: "Allow once".into(),
                kind: Some("allow_once".into()),
            }],
        },
        selected: 0,
        reply: Some(tx),
    });
    for &(w, h) in tiny_sizes {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &mut state)).unwrap();
    }
    state.approval_modal = None;

    // Auth modal & API key subview
    state.auth_modal = Some(AuthModal::open_for("morpheus"));
    for &(w, h) in tiny_sizes {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &mut state)).unwrap();
    }
    if let Some(m) = state.auth_modal.as_mut() {
        m.api_key_prompt = Some(ApiKeyPrompt {
            env_idx: 0,
            value: "sk-test".into(),
        });
    }
    for &(w, h) in tiny_sizes {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &mut state)).unwrap();
    }
    state.auth_modal = None;

    // Model picker
    state.model_picker = Some(ModelPicker::open_from(&state.model_catalog, String::new()));
    for &(w, h) in tiny_sizes {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &mut state)).unwrap();
    }
    state.model_picker = None;

    // Resume picker
    state.resume_picker = Some(ResumePicker::open(String::new()));
    for &(w, h) in tiny_sizes {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &mut state)).unwrap();
    }
    state.resume_picker = None;

    // Team modal
    state.team_modal = Some(TeamModal::open());
    for &(w, h) in tiny_sizes {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &mut state)).unwrap();
    }
    state.team_modal = None;

    // Tree modal
    let rows = build_tree_rows_from(&state.entries, &state.branches);
    state.tree_modal = Some(TreeModal::open(&rows, ""));
    for &(w, h) in tiny_sizes {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &mut state)).unwrap();
    }
    state.tree_modal = None;

    // Settings modal
    state.settings_modal = Some(SettingsModal { selected: 0 });
    for &(w, h) in tiny_sizes {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &mut state)).unwrap();
    }
    state.settings_modal = None;

    // Onboard modal across all 4 steps + inline API key prompt
    for step in OnboardStep::ALL {
        state.onboard_modal = Some(OnboardModal::open(step));
        for &(w, h) in tiny_sizes {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal.draw(|f| draw(f, &mut state)).unwrap();
        }
    }
    let mut key_modal = OnboardModal::open(OnboardStep::Backends);
    key_modal.key_draft = Some(OnboardKeyDraft {
        env_idx: 0,
        value: "sk-test-secret-1234".into(),
    });
    state.onboard_modal = Some(key_modal);
    for &(w, h) in tiny_sizes {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &mut state)).unwrap();
    }
    state.onboard_modal = None;

    // Agents pane
    state.agents_pane.open = true;
    for &(w, h) in tiny_sizes {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &mut state)).unwrap();
    }
    state.agents_pane.open = false;

    // Stash modal
    state.stash_modal = Some(StashModal::open(&dir));
    for &(w, h) in tiny_sizes {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &mut state)).unwrap();
    }
    state.stash_modal = None;

    // GitView modal
    state.gitview_modal = Some(GitViewModal::open(&dir));
    for &(w, h) in tiny_sizes {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| draw(f, &mut state)).unwrap();
    }
    state.gitview_modal = None;

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn evolve_slash_command_works_cleanly_and_fuel_command_is_removed() {
    let dir = std::env::temp_dir().join(format!("morpheus-evolve-slash-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    assert!(!SLASH_COMMANDS.iter().any(|(c, _)| *c == "/fuel"));

    // `/evolve` must show CRSI CLI usage instead of erroring with `unknown /sim`.
    state.handle_slash("evolve --suite tasks.json");
    let evolve_body = match state.entries.last() {
        Some(EntryKind::System { body, .. }) => body.clone(),
        other => panic!("expected System entry for /evolve, got {other:?}"),
    };
    assert!(
        evolve_body.contains("morpheus evolve"),
        "expected /evolve guidance, got: {evolve_body}"
    );
    assert!(
        !evolve_body.contains("unknown `/sim"),
        "/evolve must not fall through to unknown /sim error: {evolve_body}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

const EXECUTIVE_BENCHMARK_MARKDOWN: &str = concat!(
    "## Executive Performance Profile (gemini-decision-2, v1beta, $0.10 / 1M input, $0 output)\n\n",
    "| Workload | N | Accuracy | Symbol F1 | Precision @ `>=0.90` (Cov) | `FalseVER` @ `>=0.90` | Latency | Cost / Item | Verdict |\n",
    "|---|---|---|---|---|---|---|---|---|\n",
    "| **Exp 1A: Tight 48 px archival crops** | 95 | 48.4% | 15.8% | 58.3% (50.5%) | 41.7% | 535 ms | ~$0.00016 | **Unusable** (no context) |\n",
    "| **Exp 1B: `320x320` Red-Box archival crops** | 95 | **86.3%** | **81.3%** | **98.5%** (70.5%) | **1.5%** (`0.0%` @ `>=0.95`) | 1,224 ms | ~$0.00017 | **Genuine Upgrade** (beats supervised `pySigLib` zero-shot!) |\n",
    "| **Exp 1C: `320x320` Red-Box modern CAD** | 57 | **91.2%** | **78.1%** | **100.0%** (87.7%) | **0.0%** | 1,128 ms | ~$0.00018 | **Genuine Upgrade** (`0% FalseVER @ >=0.90`) |\n",
    "| **Exp 2: Full-sheet pre-flight triage** | 6 sheets | **6/6** macro | -- | -- | -- | 1.1-3.0 s | ~$0.00016 | **Genuine Upgrade** (`EXISTING/FUTURE = 0.983`, transformers 6/6) |\n",
    "| **Exp 3: Breaker/Switch `Open`/`Closed` state** | 27 | **3.7%** | -- | **0.0%** (33.3%) | **100.0%** | 604 ms | ~$0.00016 | **Hard Ceiling / Forbidden** (legend-dependent) |\n",
    "| **Exp 4: NEC Site-Condition Spec Checklist** | 12 docs (72 dec) | **100.0%** (72/72) | -- | **100.0%** (100.0%) | **0.0%** | 225 ms/doc | $0.00009/doc | **Blowout Win** (Steve Hoskins Problem #1) |\n\n",
    "---\n\n",
    "> [!IMPORTANT]\n",
    "> Objective $\\mathcal{L}(\\theta) = \\frac{1}{N} \\sum_{i=1}^{N} (f_\\theta(x_i) - y_i)^2 + \\lambda \\|\\theta\\|_2^2$ holds for \\(x_i \\in \\mathbb{R}^d\\).\n\n",
    "$$\n",
    "g(x) = \\begin{cases} x^2 & \\text{if } x \\ge 0 \\\\ -x & \\text{otherwise} \\end{cases}\n",
    "$$\n\n",
    "- [x] Validate `snake_case_var`, `_private_ident`, `foo.__init__()`, and `2 * 3 * 4`\n",
    "- [ ] Replace ~~raw pipe wrapping~~ with *native* _responsive_ `` `Ratatui` `` tables\n"
);

#[test]
fn rich_markdown_renders_tables_math_alerts_and_preserves_code_identifiers() {
    let p = TuiPalette::morpheus();
    for width in [48u16, 80, 120, 160] {
        let mut rows = Vec::new();
        Markdown {
            palette: &p,
            width,
            details: false,
        }
        .render(&mut rows, EXECUTIVE_BENCHMARK_MARKDOWN);

        let screen = rows
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");

        // Heading keeps exact currency text intact without false-positive math capture.
        assert!(
            screen.contains("Executive Performance Profile (gemini-decision-2, v1beta, $0.10 / 1M input, $0 output)"),
            "width {width}:\n{screen}"
        );
        // Raw table separator never leaks; Unicode table box is rendered and fits width.
        assert!(!screen.contains("|---|---|"), "width {width}:\n{screen}");
        assert!(
            screen.contains('╭') && screen.contains('╯'),
            "width {width}:\n{screen}"
        );
        for line in &rows {
            if line.to_string().contains('│')
                || line.to_string().contains('╭')
                || line.to_string().contains('╰')
            {
                assert!(
                    line.width() <= usize::from(width),
                    "table line overflowed width {width} (got {}): {:?}",
                    line.width(),
                    line.to_string()
                );
            }
        }
        // Math rendered into crisp BMP Unicode (across soft-wrapped quote lines on narrow panes).
        let unwrapped_quotes = screen.replace("\n  ▎ ", " ");
        assert!(
            unwrapped_quotes.contains("L(θ) = 1/N ∑ᵢ₌₁^N (f_θ(xᵢ) - yᵢ)² + λ ‖θ‖₂²"),
            "width {width}:\n{screen}"
        );
        assert!(
            unwrapped_quotes.contains("xᵢ ∈ ℝ^d"),
            "width {width}:\n{screen}"
        );
        assert!(screen.contains("⎧ x²"), "width {width}:\n{screen}");
        // Alerts, task checkboxes, horizontal rule, multi-backtick code, and unmangled identifiers.
        assert!(screen.contains("◈ Important"), "width {width}:\n{screen}");
        assert!(screen.contains("────────"), "width {width}:\n{screen}");
        assert!(
            screen.contains('✓') && screen.contains('☐'),
            "width {width}:\n{screen}"
        );
        assert!(
            screen.contains("snake_case_var"),
            "width {width}:\n{screen}"
        );
        assert!(
            screen.contains("_private_ident"),
            "width {width}:\n{screen}"
        );
        assert!(
            screen.contains("foo.__init__()"),
            "width {width}:\n{screen}"
        );
        assert!(screen.contains("2 * 3 * 4"), "width {width}:\n{screen}");
        assert!(screen.contains("`Ratatui`"), "width {width}:\n{screen}");
    }
}

#[test]
fn streaming_tables_math_and_alerts_match_full_render_at_every_chunk_and_resize() {
    let dir = std::env::temp_dir().join(format!("md-stream-rich-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    let p = TuiPalette::morpheus();

    // Advance along valid UTF-8 char boundaries ~9 bytes at a time, exercising
    // mid-row table cells, partial `|---` delimiters, unclosed `$$` blocks, and alerts.
    let mut idx = 0usize;
    let mut step_num = 0usize;
    while idx < EXECUTIVE_BENCHMARK_MARKDOWN.len() {
        let mut next = (idx + 9).min(EXECUTIVE_BENCHMARK_MARKDOWN.len());
        while next < EXECUTIVE_BENCHMARK_MARKDOWN.len()
            && !EXECUTIVE_BENCHMARK_MARKDOWN.is_char_boundary(next)
        {
            next += 1;
        }
        state
            .live_text
            .push_str(&EXECUTIVE_BENCHMARK_MARKDOWN[idx..next]);
        state.live_text_version = state.live_text_version.wrapping_add(1);

        let width = match step_num % 5 {
            0 => 140,
            1 => 140,
            2 => 96,
            3 => 96,
            _ => 56,
        };
        update_live_markdown_cache(&mut state, width, &p);

        let mut expected = Vec::new();
        Markdown {
            palette: &p,
            width,
            details: state.expand_tools,
        }
        .render(&mut expected, &state.live_text);

        let mut actual = state.cached_live_complete_lines.clone();
        actual.extend(state.cached_live_tail_lines.clone());
        assert_eq!(
            actual, expected,
            "streaming mismatch at byte {next} (width {width})"
        );
        assert_eq!(
            state.cached_live_complete_rows,
            wrapped_line_count(&state.cached_live_complete_lines, width),
            "height cache mismatch at byte {next} (width {width})"
        );

        idx = next;
        step_num += 1;
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rich_markdown_benchmark_stays_sub_millisecond_in_debug_and_release() {
    let p = TuiPalette::morpheus();
    let md = Markdown {
        palette: &p,
        width: 140,
        details: false,
    };
    let mut samples_us = Vec::with_capacity(41);
    let mut sink = Vec::with_capacity(64);
    // Warm up
    md.render(&mut sink, EXECUTIVE_BENCHMARK_MARKDOWN);
    for _ in 0..41 {
        sink.clear();
        let t0 = Instant::now();
        md.render(&mut sink, EXECUTIVE_BENCHMARK_MARKDOWN);
        samples_us.push(t0.elapsed().as_micros() as u64);
    }
    samples_us.sort_unstable();
    let median_us = samples_us[samples_us.len() / 2];
    let p95_us = samples_us[(samples_us.len() * 95) / 100];
    eprintln!(
        "markdown_rich_render_us: median={median_us}us p95={p95_us}us lines={}",
        sink.len()
    );
    // Even in unoptimized debug builds, rendering the full 9-col table + math + alerts
    // takes well under 15ms (typically <1ms in debug and <150us in release).
    assert!(
        median_us < 25_000,
        "unexpectedly slow markdown render: median {median_us}us"
    );
}

#[test]
fn streaming_and_full_markdown_handle_multibyte_utf8_across_tables_math_and_inline_spans() {
    let doc = concat!(
        "shell_a | Kılıç_twenty_nine_bytes_ı_here\n",
        "shell_b | Yıldız_twenty_nine_bytes_ı_too\n\n",
        "| Araştırmacı | Ölçüm — Δ | Formül | Durum |\n",
        "|---|---|---:|---|\n",
        "| Kılıç & Yıldız | ±0.12% | $\\|\\theta_ı\\|_2 + \\(x \\in \\mathbb{R}\\)$ | <aı> <—> <br/> Tamam ✓ 🚀 |\n",
        "| 中文测试 👩‍💻 | 99.9% | `pipe | ı | —` | ~~eski \\ı~~ *yeni \\—* _etiket \\ı_ |\n\n",
        "$$\n",
        "h(x) = \\begin{cases} x_1 & \\text{Kılıç — } x \\ge 0 \\\\ 0 & \\text{diğer ı} \\end{cases}\n",
        "$$\n\n",
        "```mermaid\n",
        "flowchart LR\n",
        "  A[Giriş ı] -->|中文| B(Çıkış 🚀)\n",
        "```\n"
    );

    let dir = std::env::temp_dir().join(format!("md-utf8-stream-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    let p = TuiPalette::morpheus();

    // Stream one Unicode scalar value (`char`) at a time and resize dynamically.
    for (step_num, ch) in doc.chars().enumerate() {
        state.live_text.push(ch);
        state.live_text_version = state.live_text_version.wrapping_add(1);
        let width = match step_num % 3 {
            0 => 120,
            1 => 76,
            _ => 42,
        };
        update_live_markdown_cache(&mut state, width, &p);

        let mut expected = Vec::new();
        Markdown {
            palette: &p,
            width,
            details: state.expand_tools,
        }
        .render(&mut expected, &state.live_text);

        let mut actual = state.cached_live_complete_lines.clone();
        actual.extend(state.cached_live_tail_lines.clone());
        assert_eq!(
            actual, expected,
            "UTF-8 streaming parity mismatch after char #{step_num} ({ch:?}) at width {width}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn onboard_wizard_steps_workflow_tryouts_and_slash_passthrough_work_end_to_end() {
    use ratatui::backend::TestBackend;
    let dir = std::env::temp_dir().join(format!("morpheus-onboard-tui-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("AGENTS.md"), "# repo instructions\n").unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    // `/onboard` opens Step 1 (`Backends`).
    state.handle_slash("onboard");
    assert_eq!(
        state.onboard_modal.as_ref().map(|m| m.step),
        Some(OnboardStep::Backends)
    );

    // Render full screen and verify 0-telemetry guarantee & gated trust info render.
    let mut terminal = Terminal::new(TestBackend::new(110, 34)).unwrap();
    terminal.draw(|f| draw(f, &mut state)).unwrap();
    let buf = terminal.backend().buffer();
    let mut screen = String::new();
    for y in 0..34 {
        for x in 0..110 {
            screen.push_str(buf[(x, y)].symbol());
        }
        screen.push('\n');
    }
    assert!(
        screen.contains("MORPHEUS QUICKSTART") && screen.contains("0 telemetry"),
        "onboard modal must display title and 0-telemetry guarantee:\n{screen}"
    );

    // `2` jumps to Step 2 (`Trust & Safety`), and navigating to Tool Posture / Auto-Failover updates state.
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
    );
    assert_eq!(
        state.onboard_modal.as_ref().map(|m| m.step),
        Some(OnboardStep::TrustAndPrefs)
    );
    let prev_failover = state.auto_failover;
    if let Some(m) = state.onboard_modal.as_mut() {
        m.selected = 2; // 429 Auto-Failover
    }
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    );
    assert_eq!(state.auto_failover, !prev_failover);

    // `3` jumps to Step 3 (`Try Workflows`); Enter on row 0 opens ModelPicker OVER OnboardModal
    // and marks `tried_hotswap = true`; Esc closes ModelPicker and returns right to OnboardModal!
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE),
    );
    assert_eq!(
        state.onboard_modal.as_ref().map(|m| m.step),
        Some(OnboardStep::Workflows)
    );
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    );
    assert!(state.model_picker.is_some());
    assert!(
        state
            .onboard_modal
            .as_ref()
            .is_some_and(|m| m.tried_hotswap),
        "trying Ctrl+P hotswap must mark tried_hotswap=true while keeping onboard_modal underneath"
    );
    handle_key(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(state.model_picker.is_none());
    assert!(
        state.onboard_modal.is_some(),
        "closing ModelPicker must return cleanly to OnboardModal"
    );

    // Pressing `/` inside OnboardModal dismisses it, marks onboarding_seen, and inserts `/` in composer.
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
    );
    assert!(state.onboard_modal.is_none());
    assert!(state.onboarding_seen);
    assert_eq!(state.input, "/");

    // `/tour` jumps straight to Step 3, and Step 4 row 4 seeds the starter prompt cleanly.
    state.input.clear();
    state.cursor = 0;
    state.handle_slash("tour");
    assert_eq!(
        state.onboard_modal.as_ref().map(|m| m.step),
        Some(OnboardStep::Workflows)
    );
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE),
    );
    if let Some(m) = state.onboard_modal.as_mut() {
        m.selected = 4; // Seed Starter Prompt
    }
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    );
    assert!(state.onboard_modal.is_none());
    assert_eq!(state.input, crate::onboard::STARTER_EXPLORE_PROMPT);

    // `/trust status` reports discovered AGENTS.md in system transcript without mutating global trust file.
    state.handle_slash("trust status");
    let last_body = match state.entries.last() {
        Some(EntryKind::System { body, .. }) => body.clone(),
        other => panic!("expected System entry for /trust status, got {other:?}"),
    };
    assert!(
        last_body.contains("AGENTS.md"),
        "expected /trust status to list AGENTS.md, got:\n{last_body}"
    );

    // `/trust` fail-closed argument parsing: `/trust --revoke`, `/trust false`, `/trust help`,
    // and `/trust bogus` must NEVER enable workspace trust!
    for non_enable in ["trust help", "trust bogus", "trust false", "trust --revoke"] {
        state.handle_slash(non_enable);
        assert!(
            !state.workspace_trusted,
            "`/{non_enable}` must never enable trust on an untrusted workspace"
        );
    }

    // Modifier isolation & tiny-viewport safety in OnboardModal:
    // `Ctrl+O` and `Ctrl+A` must NOT trigger `ProbeLocalEndpoints` or open `key_draft`,
    // `ConnectLocalEndpoint` for LM Studio/Ollama picks a provider-matched model (never claude),
    // and `Ctrl+D` exits cleanly.
    state.handle_slash("onboard");
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
    );
    assert!(
        state
            .onboard_modal
            .as_ref()
            .is_some_and(|m| m.key_draft.is_none()),
        "Ctrl+A must not open API key draft"
    );
    for (w, h) in [(10u16, 3u16), (12, 8), (16, 10), (20, 8), (48, 18)] {
        let mut tiny = Terminal::new(TestBackend::new(w, h)).unwrap();
        tiny.draw(|f| draw(f, &mut state)).unwrap();
    }
    state.apply_onboard_action(OnboardAction::ConnectLocalEndpoint {
        provider: "openai",
        base_url: "http://127.0.0.1:1234/v1".to_string(),
        model: "local-model",
        label: "LM Studio",
    });
    assert_eq!(state.provider.as_deref(), Some("openai"));
    assert_eq!(state.base_url.as_deref(), Some("http://127.0.0.1:1234/v1"));
    assert_eq!(state.model, "local-model");

    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
    );
    assert!(state.should_quit && state.onboard_modal.is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn compact_submitted_while_turn_in_flight_waits_for_assistant_entry_commit() {
    let dir = std::env::temp_dir().join(format!("morpheus-compact-inflight-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    // Simulate an in-flight Turn 0 whose User entry is recorded and whose stream
    // delta has rendered, while `WorkerMsg::Finished` has not yet arrived.
    state.entries.push(EntryKind::User {
        text: "inspect src/critical_auth_fix.rs for token leak".into(),
        expanded: None,
    });
    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    assert!(state.is_busy());

    // Operator submits `/compact` before `WorkerMsg::Finished` is drained.
    state.handle_slash("compact focus on critical_auth_fix");
    assert!(
        state.resumed_context.is_none(),
        "/compact must not run prematurely before the in-flight assistant reply commits"
    );
    assert_eq!(
        state.pending_compact.as_deref(),
        Some("focus on critical_auth_fix")
    );

    let verbose_reply = format!(
        "Investigated src/critical_auth_fix.rs and identified the token leak.\n{}\nUNIQUE_INFLIGHT_TAIL_99999",
        "verbose diagnostic line repeated for compaction testing. ".repeat(120)
    );
    tx.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
        acp_session_id: None,
        harness: "morpheus".into(),
        text: verbose_reply,
        tools: Vec::new(),
        footer: "ok · 0.0s · 1 turns · seq 2".into(),
        usage: None,
    })))
    .unwrap();

    state.poll_worker();

    assert!(state.pending_compact.is_none());
    let compacted = state
        .resumed_context
        .as_deref()
        .expect("deferred /compact must arm resumed_context as soon as Turn 0 finishes");
    assert!(compacted.contains("MORPHEUS COMPACTED CONTEXT"));
    assert!(compacted.contains("critical_auth_fix"));
    assert!(
        matches!(
            state.entries.last(),
            Some(EntryKind::System { title, .. }) if title == "context compacted"
        ),
        "`context compacted` notice must appear AFTER the finished assistant entry so it stays visible and `builtin_history_start` covers the assistant reply"
    );
    assert_eq!(state.builtin_history_start, state.entries.len());

    let (t1_history, t1_prompt, _) = state.prepare_turn_wire_inputs(
        "apply the patch now".into(),
        "apply the patch now",
        &[],
        false,
    );
    assert!(
        t1_history.is_empty(),
        "Turn 1 after deferred /compact must not leak pre-compact assistant bloat"
    );
    assert!(!t1_prompt.contains("UNIQUE_INFLIGHT_TAIL_99999"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wave1_ctrl_k_preserves_kill_to_end_when_editing_and_opens_palette_when_empty() {
    let dir = std::env::temp_dir().join(format!("morpheus-wave1-palette-{}", new_req_id()));
    let ws = dir.join("ws");
    let st = dir.join("st");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&st).unwrap();
    init_test_git_repo(&ws);

    let mut state = rename_test_state(&ws, &st, "main", "morpheus");
    state.input = "hello trailing".into();
    state.cursor = 5;

    // Non-empty composer: Ctrl+K must perform Emacs kill-to-end, NOT hijack typing.
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
    );
    assert_eq!(state.input, "hello");
    assert!(state.palette_modal.is_none());

    // Alt+K opens the Command Palette even while a draft is in the composer.
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::ALT),
    );
    assert!(state.palette_modal.is_some());
    handle_key(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(state.palette_modal.is_none());
    assert_eq!(state.input, "hello");

    // Empty composer: Ctrl+K opens the unified Command Palette.
    state.input.clear();
    state.cursor = 0;
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
    );
    assert!(state.palette_modal.is_some());

    // Render full screen and verify Command Palette + shortcut hints render cleanly.
    let backend = ratatui::backend::TestBackend::new(120, 36);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| draw(f, &mut state)).unwrap();
    let rendered: String = term
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(rendered.contains("COMMAND PALETTE"), "{rendered}");
    assert!(rendered.contains("Ctrl+P"), "{rendered}");
    assert!(rendered.contains("Alt+G"), "{rendered}");

    // Filter for "worktree new" and press Enter -> prefills `/worktree new ` cleanly.
    for ch in "worktree new".chars() {
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
        );
    }
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    );
    assert!(state.palette_modal.is_none());
    assert_eq!(state.input, "/worktree new ");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wave1_triage_lifecycle_inbox_filters_and_next_attention_jump() {
    let dir = std::env::temp_dir().join(format!("morpheus-wave1-triage-{}", new_req_id()));
    let ws = dir.join("ws");
    let st = dir.join("st");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&st).unwrap();
    init_test_git_repo(&ws);

    let mut state = rename_test_state(&ws, &st, "tab-alpha", "morpheus");
    state.entries.push(EntryKind::User {
        text: "audit auth".into(),
        expanded: None,
    });
    state.entries.push(EntryKind::Assistant {
        harness: "morpheus".into(),
        text: "Auth check passed with 0 leaks.".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });

    // `/settle` marks active tab settled; `/snooze` marks it snoozed.
    state.handle_slash("settle");
    assert_eq!(state.tab_triage.status, TabTriageStatus::Settled);
    assert!(state.tab_triage.preview.contains("Auth check passed"));

    state.handle_slash("snooze waiting for CI");
    assert_eq!(state.tab_triage.status, TabTriageStatus::Snoozed);
    assert_eq!(
        state.tab_triage.snooze_note.as_deref(),
        Some("waiting for CI")
    );

    // Mark parent NeedsYou, fork into `tab-beta`, and verify parent triage is preserved in Inbox.
    state.tab_triage.mark_needs_you("Review auth diff", true);
    state.handle_slash("fork tab-beta");
    assert_eq!(state.tab, "tab-beta");
    assert_eq!(state.background_attention_counts(), (1, 0));

    // Top bar renders the `◈ 1 needs you` pill and git branch pill on frame 1.
    let backend = ratatui::backend::TestBackend::new(130, 32);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| draw(f, &mut state)).unwrap();
    let screen: String = term
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect();
    assert!(screen.contains("1 needs you"), "{screen}");
    assert!(screen.contains("⎇"), "{screen}");

    // Open Attention Inbox via Alt+N, filter to Needs You (`2`), and press Enter to jump back.
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT),
    );
    assert!(state.inbox_modal.is_some());
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE),
    );
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    );
    assert!(state.inbox_modal.is_none());
    assert_eq!(state.tab, "tab-alpha");
    assert!(
        !state.tab_triage.unread,
        "jumping to branch clears unread flag"
    );

    // Switch away again, mark unread settled on `tab-alpha`, and verify `/next` jumps to it.
    state.tab_triage.mark_settled("Ready to ship PR", true);
    if let Some(pos) = state.branches.iter().position(|b| b.tab == "tab-beta") {
        switch_tree_branch(&mut state, pos);
    }
    assert_eq!(state.tab, "tab-beta");
    state.handle_slash("next");
    assert_eq!(state.tab, "tab-alpha");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wave1_footer_never_clips_quit_and_osc_notifications_sanitize_and_wrap_tmux() {
    let p = TuiPalette::builtin("default").unwrap();
    for width in [24u16, 48, 72, 96, 120, 150] {
        let line = compose_idle_footer_line(width, Some("+42/-11"), (2, 1), &p);
        let rendered: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            rendered.contains("Ctrl+C quit"),
            "width {width} clipped Ctrl+C quit: {rendered:?}"
        );
        assert!(
            str_display_width(&rendered) <= width as usize,
            "width {width} overflowed ({} > {width}): {rendered:?}",
            str_display_width(&rendered)
        );
    }
    let wide_line = compose_idle_footer_line(130, Some("+42/-11"), (2, 0), &p);
    let wide_text: String = wide_line.spans.iter().map(|s| s.content.as_ref()).collect();
    assert!(wide_text.contains("Ctrl+K actions"), "{wide_text}");
    assert!(wide_text.contains("Alt+G git (+42/-11)"), "{wide_text}");
    assert!(
        wide_text.contains("Alt+N inbox (2 needs you)"),
        "{wide_text}"
    );
    assert!(wide_text.contains("Ctrl+P models"), "{wide_text}");

    // Direct OSC 9 + OSC 777 sequence checks (plain + tmux DCS passthrough + injection stripping).
    let plain = format_terminal_notification_sequence(
        "Morpheus\x1b]52;c;evil\x07",
        "Approval;required\\now\n",
        false,
    );
    assert!(
        plain.contains("\x1b]9;Morpheus]52cevil: Approvalrequirednow\x07"),
        "{plain:?}"
    );
    assert!(
        plain.contains("\x1b]777;notify;Morpheus]52cevil;Approvalrequirednow\x07"),
        "{plain:?}"
    );
    assert!(
        !plain.contains("52;c;"),
        "semicolons must be stripped: {plain:?}"
    );

    let tmux_wrapped = format_terminal_notification_sequence("Morpheus", "Turn finished", true);
    assert!(
        tmux_wrapped.starts_with("\x1bPtmux;\x1b\x1b]9;"),
        "{tmux_wrapped:?}"
    );
    assert!(tmux_wrapped.contains("\x1bPtmux;\x1b\x1b]777;notify;Morpheus;Turn finished\x07\x1b\\"));
}

#[test]
fn ttsr_triggered_clears_live_thought_and_partial_live_draft() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-ttsr-thought-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    tx.send(WorkerMsg::BuiltinEvent(BuiltinEvent::ThinkingDelta {
        turn: 1,
        text: "thinking about forbidden call".into(),
    }))
    .unwrap();
    tx.send(WorkerMsg::BuiltinEvent(BuiltinEvent::AssistantDelta {
        turn: 1,
        text: "partial draft".into(),
    }))
    .unwrap();
    assert!(state.poll_worker());
    assert!(!state.live_thought.is_empty());
    assert!(!state.live_text.is_empty());

    tx.send(WorkerMsg::BuiltinEvent(BuiltinEvent::TtsrTriggered {
        turn: 1,
        rule_path: ".morpheus/rules/no-bad.md".into(),
        pattern: "FORBIDDEN".into(),
        excerpt: "partial draft".into(),
    }))
    .unwrap();
    assert!(state.poll_worker());
    assert!(
        state.live_thought.is_empty(),
        "live_thought must be cleared on BuiltinEvent::TtsrTriggered"
    );
    assert_eq!(state.live_thought_chars, 0);
    assert!(
        state.live_text.is_empty(),
        "live_text must be cleared on BuiltinEvent::TtsrTriggered"
    );
    assert!(!state.live_phase_thought);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slash_hashlines_on_off_status_and_toggle() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-hashlines-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    assert!(!state.hashlines);
    state.handle_slash("hashlines status");
    assert!(!state.hashlines);
    state.handle_slash("hashlines on");
    assert!(state.hashlines);
    state.handle_slash("hashlines off");
    assert!(!state.hashlines);
    state.handle_slash("hashlines");
    assert!(state.hashlines);
    state.handle_slash("hashlines");
    assert!(!state.hashlines);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ask_user_modal_keyboard_single_multi_custom_and_cancel() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-ask-user-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    let req = morpheus_runtime::AskUserRequest {
        questions: vec![
            morpheus_runtime::AskUserQuestion {
                id: "mode".into(),
                header: Some("Mode".into()),
                question: "Pick a mode?".into(),
                options: vec![
                    morpheus_runtime::AskUserOption {
                        label: "Fast".into(),
                        description: None,
                        recommended: false,
                    },
                    morpheus_runtime::AskUserOption {
                        label: "Balanced".into(),
                        description: Some("default".into()),
                        recommended: true,
                    },
                ],
                multi_select: false,
            },
            morpheus_runtime::AskUserQuestion {
                id: "features".into(),
                header: Some("Features".into()),
                question: "Enable features?".into(),
                options: vec![
                    morpheus_runtime::AskUserOption {
                        label: "Metrics".into(),
                        description: None,
                        recommended: false,
                    },
                    morpheus_runtime::AskUserOption {
                        label: "Tracing".into(),
                        description: None,
                        recommended: false,
                    },
                ],
                multi_select: true,
            },
        ],
    };

    // 1. Recommended preselected on Q1, Enter advances to Q2, Space toggles options, Enter submits.
    let (reply_tx, reply_rx) = mpsc::channel();
    state.ask_user_modal = Some(AskUserModal::new(req.clone(), Some(reply_tx)));
    assert_eq!(state.ask_user_modal.as_ref().unwrap().cursors[0], 1);
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    );
    assert_eq!(state.ask_user_modal.as_ref().unwrap().active_q, 1);
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
    );
    handle_key(&mut state, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE),
    );
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    );
    assert!(state.ask_user_modal.is_none());
    let ans = reply_rx.try_recv().unwrap();
    assert!(!ans.cancelled);
    assert_eq!(ans.answers.get("mode"), Some(&vec!["Balanced".to_string()]));
    assert_eq!(
        ans.answers.get("features"),
        Some(&vec!["Metrics".to_string(), "Tracing".to_string()])
    );

    // 2. Custom `Other` input via `o` + typing + Enter.
    let single_req = morpheus_runtime::AskUserRequest {
        questions: vec![req.questions[0].clone()],
    };
    let (reply_tx, reply_rx) = mpsc::channel();
    state.ask_user_modal = Some(AskUserModal::new(single_req.clone(), Some(reply_tx)));
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE),
    );
    for ch in "Custom".chars() {
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
        );
    }
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    );
    let ans = reply_rx.try_recv().unwrap();
    assert!(!ans.cancelled);
    assert_eq!(ans.answers.get("mode"), Some(&vec!["Custom".to_string()]));

    // 3. Esc cancels cleanly.
    let (reply_tx, reply_rx) = mpsc::channel();
    state.ask_user_modal = Some(AskUserModal::new(single_req, Some(reply_tx)));
    handle_key(&mut state, KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(state.ask_user_modal.is_none());
    let ans = reply_rx.try_recv().unwrap();
    assert!(ans.cancelled);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slash_annotate_manages_notes_and_loads_composer() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-annotate-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    state.handle_slash("annotate src/lib.rs:42 avoid allocation in hot path");
    assert_eq!(state.diff_annotations.len(), 1);
    assert_eq!(state.diff_annotations[0].path, "src/lib.rs");
    assert_eq!(state.diff_annotations[0].line, 42);

    state.handle_slash("annotate send");
    assert!(state
        .input
        .contains("src/lib.rs:42: avoid allocation in hot path"));

    state.handle_slash("annotate clear");
    assert!(state.diff_annotations.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slash_review_refuses_when_busy_and_rejects_non_readonly_harness() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-review-guard-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    // 1. Busy guard prevents spawning a second concurrent worker.
    let (_tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    assert!(state.is_busy());
    state.handle_slash("review");
    let last_msg = state.entries.last().expect("warning message");
    assert!(
        format!("{last_msg:?}").contains("already running"),
        "expected busy guard notice, got {last_msg:?}"
    );
    assert!(!state.pending_review_read_only);
    state.worker_rx = None;

    // 2. Harnesses without native read-only enforcement (e.g. `pi`) are refused.
    state.harness = "pi".into();
    state.handle_slash("review");
    let last_msg = state.entries.last().expect("refusal message");
    assert!(
        format!("{last_msg:?}").contains("read-only"),
        "expected read-only refusal for `pi`, got {last_msg:?}"
    );
    assert!(!state.is_busy());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ask_user_modal_captures_paste_and_blocks_background_mouse_clicks() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-ask-paste-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    let req = morpheus_runtime::AskUserRequest {
        questions: vec![morpheus_runtime::AskUserQuestion {
            id: "q1".into(),
            header: Some("Choice".into()),
            question: "Which option?".into(),
            multi_select: false,
            options: vec![
                morpheus_runtime::AskUserOption {
                    label: "Alpha".into(),
                    description: None,
                    recommended: true,
                },
                morpheus_runtime::AskUserOption {
                    label: "Beta".into(),
                    description: None,
                    recommended: false,
                },
            ],
        }],
    };
    state.ask_user_modal = Some(AskUserModal::new(req, None));
    state.input.clear();

    // When not editing custom text, paste is swallowed and never leaks into composer.
    handle_paste_event(&mut state, "leaked payload".into());
    assert!(state.input.is_empty());

    // When editing custom text, sanitized paste appends to custom_text[active_q].
    if let Some(modal) = state.ask_user_modal.as_mut() {
        modal.editing_other = true;
    }
    handle_paste_event(&mut state, "custom\u{202e}answer".into());
    assert!(state.input.is_empty());
    assert_eq!(
        state.ask_user_modal.as_ref().unwrap().custom_text[0],
        "customanswer"
    );

    // Background left-click is blocked while AskUserModal is open.
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 2,
        row: 2,
        modifiers: KeyModifiers::NONE,
    };
    assert!(!handle_mouse(&mut state, click));
    assert!(state.ask_user_modal.is_some());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slash_annotate_rejects_traversal_paths_and_sanitizes_bidi_notes() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-annotate-sec-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    state.handle_slash("annotate ../../etc/passwd:1 note\u{202E}evil");
    assert!(
        state.diff_annotations.is_empty(),
        "path traversal must be rejected"
    );
    state.handle_slash("annotate /etc/passwd:1 absolute path");
    assert!(
        state.diff_annotations.is_empty(),
        "absolute path must be rejected"
    );

    state.handle_slash("annotate src/lib.rs:10 check\u{202E}bidi");
    assert_eq!(state.diff_annotations.len(), 1);
    assert_eq!(state.diff_annotations[0].note, "checkbidi");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn prewarm_guard_preserves_session_with_history_and_magic_override_skips_warm_harnesses() {
    let (dir, _state) = make_paste_test_state("prewarm-history-guard");
    let session = spawn_mock_acp_for_epoch_test(&dir, "mock_acp");
    let mut warm_with_history = WarmAcp {
        harness: "agy".into(),
        model: "gemini-2.5-pro".into(),
        needs_model: false,
        has_history: true,
        effort: None,
        permission: PermissionPosture::Ask,
        auth_epoch: 0,
        session,
        last_thread_total: TokenTotals::default(),
    };
    assert!(
        prewarm_should_preserve_existing(
            &mut warm_with_history,
            "agy",
            "gemini-2.5-flash",
            PermissionPosture::Reject,
            1,
        ),
        "prewarm_acp must never clobber a WarmAcp session that already has_history == true"
    );
    warm_with_history.has_history = false;
    assert!(
        !prewarm_should_preserve_existing(
            &mut warm_with_history,
            "agy",
            "gemini-2.5-flash",
            PermissionPosture::Ask,
            0,
        ),
        "idle WarmAcp with different model may be replaced by prewarm_acp"
    );

    // 1-turn magic model override must NOT swap models on persistent warm ACP/Codex harnesses,
    // while still applying to stateless built-in `morpheus`.
    let roles = morpheus_runtime::team::IntentRolesConfig {
        slow: Some(morpheus_runtime::team::TeamMember {
            harness: "codex".into(),
            model: "o3".into(),
            model_tier: Some("frontier".into()),
            provider: None,
            base_url: None,
            api_key_env: None,
        }),
        smol: Some(morpheus_runtime::team::TeamMember {
            harness: "agy".into(),
            model: "gemini-2.5-flash".into(),
            model_tier: Some("lower".into()),
            provider: None,
            base_url: None,
            api_key_env: None,
        }),
        ..morpheus_runtime::team::IntentRolesConfig::default()
    };
    assert!(
        resolve_turn_magic_model_override("codex", "openai", None, "ultrathink please", &roles)
            .is_none(),
        "1-turn magic model override must not swap models on codex"
    );
    assert!(
        resolve_turn_magic_model_override("agy", "gemini-openai", None, "quick fix", &roles)
            .is_none(),
        "1-turn magic model override must not swap models on agy"
    );
    assert!(
        resolve_turn_magic_model_override("reasonix", "openai", None, "ultrathink", &roles)
            .is_none(),
        "1-turn magic model override must not swap models on reasonix"
    );

    let builtin_roles = morpheus_runtime::team::IntentRolesConfig {
        slow: Some(morpheus_runtime::team::TeamMember {
            harness: "morpheus".into(),
            model: "o3".into(),
            model_tier: Some("frontier".into()),
            provider: Some("openai".into()),
            base_url: None,
            api_key_env: None,
        }),
        ..morpheus_runtime::team::IntentRolesConfig::default()
    };
    assert_eq!(
        resolve_turn_magic_model_override(
            "morpheus",
            "openai",
            None,
            "ultrathink about this",
            &builtin_roles
        ),
        Some(("o3".into(), ModelTier::Frontier))
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slash_review_isolated_from_orchestrator_plan_handoff_and_writable_failover() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-review-iso-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    state.role = "orchestrator".into();
    state.harness = "codex".into();
    state.plan_mode = PlanMode::Off;
    state.auto_failover = true;
    state.dry_run = true;
    state.resumed_context = Some("PENDING_HANDOFF_PACKET_XYZ".into());
    state.resumed_meta = Some(ResumedSessionMeta {
        session_label: "prev".into(),
        turns: 2,
        tools: 0,
        source_bytes: 128,
        mode_label: "handoff".into(),
        wire_payload_chars: 26,
        is_native: true,
        delivered: false,
    });

    // (a) Dispatching a `/review` turn under `role = "orchestrator"` must NOT
    // enter PlanMode::AwaitingPlan, must NOT prepend `[MORPHEUS PLAN PROTOCOL]`,
    // and must preserve pending `resumed_context`.
    state.pending_review_read_only = true;
    state.dispatch_prompt_with_images(
        "/review HEAD (1 file(s), read-only P0-P3)".into(),
        "Review this diff carefully.".into(),
        Vec::new(),
    );
    assert_eq!(
        state.plan_mode,
        PlanMode::Off,
        "/review must not enter PlanMode::AwaitingPlan"
    );
    assert!(state.active_turn_is_review);
    assert!(
        state.plan_inflight.is_none(),
        "/review must not record or overwrite plan_inflight"
    );
    assert_eq!(
        state.resumed_context.as_deref(),
        Some("PENDING_HANDOFF_PACKET_XYZ"),
        "/review must not consume pending resumed_context"
    );

    // Wait for the dry-run worker to finish and verify handoff remains intact.
    let deadline = Instant::now() + Duration::from_secs(5);
    while state.is_busy() && Instant::now() < deadline {
        state.poll_worker();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!state.is_busy());
    assert!(!state.active_turn_is_review);
    assert!(
        !state.entries.iter().any(|e| matches!(
            e,
            EntryKind::System { body, .. } | EntryKind::Assistant { text: body, .. }
                if body.contains("[MORPHEUS PLAN PROTOCOL]")
        )),
        "/review must not prepend orchestrator plan protocol"
    );
    assert_eq!(
        state.resumed_context.as_deref(),
        Some("PENDING_HANDOFF_PACKET_XYZ"),
        "pending resumed_context must remain intact after /review finishes"
    );
    assert!(
        !state.resumed_meta.as_ref().expect("resumed_meta").delivered,
        "resumed_meta must not be marked delivered by /review"
    );

    // (b) A finished `/review` assistant reply under `role = "orchestrator"` must
    // bypass `plan_reply_gate` and never trigger plan classification or repair.
    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    state.active_turn_is_review = true;
    state.plan_mode = PlanMode::Off;
    tx.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
        acp_session_id: None,
        harness: "codex".into(),
        text: "```json\n{\"steps\": []}\n```".into(),
        tools: Vec::new(),
        footer: "codex · ok".into(),
        usage: None,
    })))
    .unwrap();
    state.poll_worker();
    assert!(!state.active_turn_is_review);
    assert!(state.pending_plan.is_none());
    assert_eq!(state.plan_mode, PlanMode::Off);
    assert!(
        !state.is_busy(),
        "review reply must not trigger repair turn"
    );
    assert_eq!(
        state.resumed_context.as_deref(),
        Some("PENDING_HANDOFF_PACKET_XYZ")
    );
    assert!(!state.resumed_meta.as_ref().expect("resumed_meta").delivered);

    // (c) A 429/quota error during `/review` must NOT trigger writable failover
    // hotswap or a failover banner.
    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    state.active_turn_is_review = true;
    state.failover_used_for_turn = false;
    tx.send(WorkerMsg::Finished(Box::new(WorkerResult::Error(
        "HTTP 429 rate limit exceeded".into(),
    ))))
    .unwrap();
    state.poll_worker();
    assert!(!state.active_turn_is_review);
    assert!(
        !state.is_busy(),
        "429 during /review must not re-dispatch a writable failover turn"
    );
    assert!(
        state.failover_banner.is_none(),
        "429 during /review must not arm a writable failover banner"
    );
    assert_eq!(state.harness, "codex");
    assert_eq!(
        state.resumed_context.as_deref(),
        Some("PENDING_HANDOFF_PACKET_XYZ")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slash_review_enforces_freehand_off_when_freehand_toggle_is_on() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-review-fh-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    state.harness = "morpheus".into();
    state.dry_run = true;
    state.freehand_override = Some(FreehandMode::On);
    state.pending_review_read_only = true;
    state.dispatch_prompt_with_images(
        "/review HEAD (1 file(s), read-only P0-P3)".into(),
        "Review this diff.".into(),
        Vec::new(),
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while state.is_busy() && Instant::now() < deadline {
        state.poll_worker();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!state.is_busy());
    let dry_run_body = state
        .entries
        .iter()
        .rev()
        .find_map(|entry| match entry {
            EntryKind::System { title, body, .. } if title.contains("dry-run") => {
                Some(body.as_str())
            }
            _ => None,
        })
        .expect("dry-run system entry");
    assert!(
        dry_run_body.contains("freehand  off"),
        "expected /review dry-run to enforce `freehand  off` even with /freehand on, got:\n{dry_run_body}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slash_review_preserves_stale_cli_session_on_auth_epoch_mismatch() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-review-epoch-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    state.harness = "codex".into();
    let current_epoch = state.current_auth_epoch("codex");
    let stale_epoch = current_epoch.wrapping_add(1);
    *state.cli_session.lock().unwrap() = Some((
        "codex".into(),
        "sess-before-auth-rotation".into(),
        stale_epoch,
    ));

    // Ephemeral /review turn must NOT clear `cli_session` on auth-epoch mismatch.
    state.active_turn_is_review = true;
    let _ = state.prepare_turn_wire_inputs("/review HEAD".into(), "Review this diff.", &[], false);
    {
        let guard = state.cli_session.lock().unwrap();
        assert_eq!(
            guard.as_ref().map(|(h, id, ep)| (h.as_str(), id.as_str(), *ep)),
            Some(("codex", "sess-before-auth-rotation", stale_epoch)),
            "/review must preserve stale cli_session so the next normal turn can seal its HandoffPacket"
        );
    }

    // Subsequent normal turn clears the stale cli_session after handoff sealing.
    state.active_turn_is_review = false;
    let _ =
        state.prepare_turn_wire_inputs("normal follow-up".into(), "normal follow-up", &[], false);
    assert!(
        state.cli_session.lock().unwrap().is_none(),
        "normal turn must clear stale cli_session on auth-epoch mismatch"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slash_review_does_not_inherit_active_goal_mode() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-review-goal-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    state.harness = "morpheus".into();
    state.dry_run = true;

    let run_review_dry_run = |state: &mut TuiState| -> String {
        state.pending_review_read_only = true;
        state.dispatch_prompt_with_images(
            "/review HEAD (1 file(s), read-only P0-P3)".into(),
            "Review this diff.".into(),
            Vec::new(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.is_busy() && Instant::now() < deadline {
            state.poll_worker();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!state.is_busy());
        state
            .entries
            .iter()
            .rev()
            .find_map(|entry| match entry {
                EntryKind::System { title, body, .. } if title.contains("dry-run") => {
                    Some(body.clone())
                }
                _ => None,
            })
            .expect("dry-run system entry")
    };

    state.goal_mode = None;
    let baseline_body = run_review_dry_run(&mut state);

    let active_goal = "Complete every single acceptance criterion and verify with cargo test --workspace before stopping".to_string();
    state.goal_mode = Some(active_goal.clone());
    let with_goal_body = run_review_dry_run(&mut state);

    // Prefix bytes must be identical because /review must NOT inherit `goal_mode`.
    let extract_prefix = |body: &str| -> String {
        body.lines()
            .find(|l| l.trim_start().starts_with("prefix"))
            .unwrap_or("")
            .to_string()
    };
    assert_eq!(
        extract_prefix(&baseline_body),
        extract_prefix(&with_goal_body),
        "/review turn must not inherit active /goal directive into system prompt"
    );
    // And the operator's active /goal must still be preserved for normal turns.
    assert_eq!(state.goal_mode.as_deref(), Some(active_goal.as_str()));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slash_advisor_and_lsp_toggles_and_status() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-adv-lsp-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    // Defaults are strictly off.
    assert!(!state.advisor_enabled);
    assert!(!state.lsp_enabled);
    assert!(state.lsp_manager.is_none());

    // /advisor status | on | off
    state.handle_slash("advisor status");
    assert!(matches!(
        state.entries.last(),
        Some(EntryKind::System { body, .. }) if body.contains("advisor is off")
    ));
    state.handle_slash("advisor on");
    assert!(state.advisor_enabled);
    state.handle_slash("advisor status");
    assert!(matches!(
        state.entries.last(),
        Some(EntryKind::System { body, .. }) if body.contains("advisor is on")
    ));
    state.handle_slash("advisor off");
    assert!(!state.advisor_enabled);

    // /lsp status | on | off (in a trusted workspace)
    let _env_guard = TestXdgConfigGuard::new(&dir);
    morpheus_runtime::trust_workspace(&dir).unwrap();
    state.handle_slash("lsp status");
    assert!(matches!(
        state.entries.last(),
        Some(EntryKind::System { body, .. }) if body.contains("lsp is off")
    ));
    state.handle_slash("lsp on");
    assert!(state.lsp_enabled);
    assert!(
        state.lsp_manager.is_none(),
        "/lsp on must remain lazy and not spawn a server until a turn writes/edits"
    );
    state.handle_slash("lsp status");
    assert!(matches!(
        state.entries.last(),
        Some(EntryKind::System { body, .. }) if body.contains("lsp is on")
    ));
    // Simulate a created manager and verify /lsp off clears it.
    state.lsp_manager = Some(Arc::new(morpheus_runtime::LazyLspManager::new(
        &dir,
        morpheus_runtime::LspConfig::default(),
    )));
    state.handle_slash("lsp off");
    assert!(!state.lsp_enabled);
    assert!(state.lsp_manager.is_none());

    let _ = morpheus_runtime::untrust_workspace(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resolve_tui_advisor_slot_enforces_provider_compat_alias_and_override_fallback() {
    use morpheus_runtime::team::{IntentRolesConfig, TeamMember};

    // 1. Cross-provider mismatch (`gpt-5` with no provider on `anthropic`) must be rejected.
    let mismatched = IntentRolesConfig {
        advisor: Some(TeamMember {
            harness: "morpheus".into(),
            model: "gpt-5".into(),
            model_tier: None,
            provider: None,
            base_url: None,
            api_key_env: None,
        }),
        ..IntentRolesConfig::default()
    };
    assert!(resolve_tui_advisor_slot(
        &mismatched,
        "anthropic",
        Some("https://proxy.example/v1"),
        Some("CUSTOM_ANTHROPIC_KEY"),
    )
    .is_none());

    // 2. `harness = "builtin"` is accepted and falls back to active base_url/api_key_env
    //    overrides when reusing the active provider.
    let builtin_reuse = IntentRolesConfig {
        advisor: Some(TeamMember {
            harness: "builtin".into(),
            model: "claude-haiku-4-5".into(),
            model_tier: None,
            provider: None,
            base_url: None,
            api_key_env: None,
        }),
        ..IntentRolesConfig::default()
    };
    assert_eq!(
        resolve_tui_advisor_slot(
            &builtin_reuse,
            "anthropic",
            Some("https://proxy.example/v1"),
            Some("CUSTOM_ANTHROPIC_KEY"),
        ),
        Some(ResolvedAdvisorSlot {
            provider: "anthropic".into(),
            model: "claude-haiku-4-5".into(),
            base_url: Some("https://proxy.example/v1".into()),
            api_key_env: Some("CUSTOM_ANTHROPIC_KEY".into()),
        })
    );

    // 3. Explicit different provider does NOT inherit the active provider's overrides.
    let explicit_other = IntentRolesConfig {
        advisor: Some(TeamMember {
            harness: "builtin".into(),
            model: "gpt-5-mini".into(),
            model_tier: None,
            provider: Some("openai".into()),
            base_url: None,
            api_key_env: None,
        }),
        ..IntentRolesConfig::default()
    };
    assert_eq!(
        resolve_tui_advisor_slot(
            &explicit_other,
            "anthropic",
            Some("https://proxy.example/v1"),
            Some("CUSTOM_ANTHROPIC_KEY"),
        ),
        Some(ResolvedAdvisorSlot {
            provider: "openai".into(),
            model: "gpt-5-mini".into(),
            base_url: None,
            api_key_env: None,
        })
    );
}

#[test]
fn switch_workspace_dir_shuts_down_and_clears_lsp_manager() {
    let dir_a = std::env::temp_dir().join(format!("morpheus-tui-ws-a-{}", new_req_id()));
    let dir_b = std::env::temp_dir().join(format!("morpheus-tui-ws-b-{}", new_req_id()));
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir_a);

    state.lsp_enabled = true;
    state.lsp_manager = Some(Arc::new(morpheus_runtime::LazyLspManager::new(
        &dir_a,
        morpheus_runtime::LspConfig::default(),
    )));
    assert!(state.lsp_manager.is_some());

    state.switch_workspace_dir(dir_b.clone(), "wt-b".into());
    assert!(
        state.lsp_manager.is_none(),
        "switch_workspace_dir must shut down and clear lsp_manager"
    );
    assert_eq!(state.dir, dir_b);

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn inv_lsp_trust_001_blocks_lsp_on_in_untrusted_workspace() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-lsp-untrusted-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    assert!(!morpheus_runtime::is_workspace_trusted(&state.dir));
    state.handle_slash("lsp on");
    assert!(
        !state.lsp_enabled,
        "/lsp on must not enable LSP in an untrusted workspace"
    );
    assert!(state.lsp_manager.is_none());
    state.handle_slash("lsp");
    assert!(
        !state.lsp_enabled,
        "/lsp toggle must not enable LSP in an untrusted workspace"
    );
    assert!(state.lsp_manager.is_none());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inv_intent_crossover_and_provider_001_monotonic_tier_and_overrides() {
    use morpheus_runtime::team::{IntentRolesConfig, TeamMember};

    let roles = IntentRolesConfig {
        slow: Some(TeamMember {
            harness: "morpheus".into(),
            model: "o3".into(),
            model_tier: Some("frontier".into()),
            provider: Some("openai".into()),
            base_url: Some("https://slow.proxy.example/v1".into()),
            api_key_env: Some("SLOW_OPENAI_KEY".into()),
        }),
        ..IntentRolesConfig::default()
    };

    let ov = resolve_turn_magic_override(
        "morpheus",
        "openai",
        ModelTier::Lower,
        None,
        "please ultrathink about this",
        &roles,
    )
    .expect("slow magic override should resolve");
    assert_eq!(ov.model, "o3");
    assert_eq!(
        ov.tier,
        ModelTier::Lower,
        "/tier lower + ultrathink + [slow] frontier MUST stay ModelTier::Lower"
    );
    assert_eq!(
        ov.base_url.as_deref(),
        Some("https://slow.proxy.example/v1")
    );
    assert_eq!(ov.api_key_env.as_deref(), Some("SLOW_OPENAI_KEY"));

    let dir = std::env::temp_dir().join(format!("morpheus-tui-mono-grant-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, engine, _state) = plan_test_state(&dir);
    let profile = engine.profile("implementer").unwrap().clone();
    let ws = workspace_mask(&profile.workspaces).unwrap();
    let grant = engine
        .grant_for_role(engine.operator_grant(), "implementer", ov.tier, ws)
        .unwrap();
    assert!(!grant.allow_freehand);

    let adv_roles = IntentRolesConfig {
        advisor: Some(TeamMember {
            harness: "builtin".into(),
            model: "gemini-2.5-flash".into(),
            model_tier: None,
            provider: Some("google".into()),
            base_url: Some("https://adv.example/v1".into()),
            api_key_env: Some("ADV_KEY".into()),
        }),
        ..IntentRolesConfig::default()
    };
    let slot = resolve_tui_advisor_slot(&adv_roles, "gemini", None, None)
        .expect("advisor alias should canonicalize");
    assert_eq!(slot.provider, "gemini-openai");
    assert_eq!(slot.base_url.as_deref(), Some("https://adv.example/v1"));
    assert_eq!(slot.api_key_env.as_deref(), Some("ADV_KEY"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inv_askuser_sanitize_001_modal_sanitizes_and_caps_fields() {
    let long_label = "L".repeat(400);
    let long_q = "Q".repeat(1500);
    let req = morpheus_runtime::AskUserRequest {
        questions: vec![morpheus_runtime::AskUserQuestion {
            id: "q1".into(),
            header: Some(format!(
                "hdr\u{009b}31m\x1b]52;c;YQ==\x07\u{202e}{long_label}"
            )),
            question: format!("ask\u{200b}\x1b(B{long_q}"),
            multi_select: false,
            options: vec![morpheus_runtime::AskUserOption {
                label: format!("opt\u{202e}\x1b[31m{long_label}"),
                description: Some("desc\u{009b}2J\u{feff}ok".into()),
                recommended: true,
            }],
        }],
    };
    let mut modal = AskUserModal::new(req, None);
    let q = &modal.request.questions[0];
    let hdr = q.header.as_deref().unwrap_or("");
    assert!(!hdr.contains('\x1b') && !hdr.contains('\u{009b}') && !hdr.contains('\u{202e}'));
    assert!(hdr.chars().count() <= MAX_ASK_USER_LABEL_CHARS);
    assert!(!q.question.contains('\u{200b}') && !q.question.contains('\x1b'));
    assert!(q.question.chars().count() <= MAX_ASK_USER_TEXT_CHARS);
    assert!(q.options[0].label.chars().count() <= MAX_ASK_USER_LABEL_CHARS);
    assert_eq!(q.options[0].description.as_deref(), Some("descok"));

    modal.cursors[0] = q.options.len();
    modal.custom_text[0] = format!("custom\x1b]52;c;YQ==\x07\u{202e}{}", "x".repeat(1200));
    let answer = modal.build_answer();
    let val = &answer.answers["q1"][0];
    assert!(!val.contains('\x1b') && !val.contains('\u{202e}'));
    assert!(val.chars().count() <= MAX_ASK_USER_TEXT_CHARS);
}

#[test]
fn inv_annotate_path_001_slash_annotate_rejects_symlinks_oversized_and_bidi() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-annotate-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    let long_path = format!("{}.rs", "a".repeat(600));
    state.handle_slash(&format!("annotate {long_path}:10 note"));
    state.handle_slash("annotate src/\u{202e}evil.rs:10 note");
    state.handle_slash("annotate src/\u{200b}evil.rs:10 note");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("/etc/hosts", dir.join("escape.rs")).unwrap();
        state.handle_slash("annotate escape.rs:1 note");
    }
    assert!(
        state.diff_annotations.is_empty(),
        "unsafe annotation paths must be rejected"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inv_tui_review_iso_001_excludes_review_from_history_and_renders_ranked_report() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-rev-hist-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    state.harness = "morpheus".into();
    state.last_prompt = Some("implement feature X".into());
    state.push_entry(EntryKind::User {
        text: "implement feature X".into(),
        expanded: None,
    });
    state.push_entry(EntryKind::Assistant {
        harness: "morpheus".into(),
        text: "Implemented feature X.".into(),
        tools: Vec::new(),
        footer: "ok".into(),
        thought: None,
    });

    // Simulate a /review turn with a large review prompt + JSON-only directive.
    state.active_turn_is_review = true;
    let _ = state.prepare_turn_wire_inputs(
        "/review HEAD (1 file(s), read-only P0-P3)".into(),
        "RETURN ONLY RAW JSON REVIEW DIRECTIVE\nDIFF_PAYLOAD_64K",
        &[],
        false,
    );
    assert_eq!(
        state.last_prompt.as_deref(),
        Some("implement feature X"),
        "/review must not overwrite last_prompt"
    );

    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    let raw_verdict = r#"{
        "verdict": "NEEDS_FIX",
        "findings": [
            {
                "file": "src/b.rs",
                "line": 20,
                "severity": "low",
                "priority": "P3",
                "confidence": 65,
                "invariant": "minor style",
                "repro": "",
                "suggestion": "rename"
            },
            {
                "file": "src/a.rs",
                "line": 7,
                "severity": "critical",
                "priority": "P0",
                "confidence": 95,
                "invariant": "unsafe symlink",
                "repro": "ln -s /etc/hosts escape.rs",
                "suggestion": "check symlink_metadata"
            }
        ]
    }"#;
    tx.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
        acp_session_id: None,
        harness: "morpheus".into(),
        text: raw_verdict.into(),
        tools: Vec::new(),
        footer: "ok".into(),
        usage: None,
    })))
    .unwrap();
    state.poll_worker();

    // Next coding turn's builtin_history must have ZERO /review pollution.
    let history = builtin_conversation_history_with_context(&state.entries, None);
    assert_eq!(history.len(), 2);
    let serialized = format!("{history:?}");
    assert!(!serialized.contains("RETURN ONLY RAW JSON"));
    assert!(!serialized.contains("DIFF_PAYLOAD_64K"));
    assert!(!serialized.contains("NEEDS_FIX"));

    // Rendered TUI entry must contain the sorted ranked P0-P3 report, not raw JSON.
    let rendered_report = state.entries.iter().rev().find_map(|e| match e {
        EntryKind::System { title, body, .. } if title.starts_with("review ·") => {
            Some(body.as_str())
        }
        _ => None,
    });
    let report = rendered_report.expect("completed /review must render a ranked report");
    assert!(report.contains("Verdict: NEEDS_FIX (P0: 1, P1: 0, P2: 0, P3: 1)"));
    assert!(report.find("[P0]").unwrap() < report.find("[P3]").unwrap());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inv_lsp_proto_001_worktree_refuses_new_and_switch_while_busy() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-wt-busy-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    let (_tx, rx) = mpsc::channel::<WorkerMsg>();
    state.worker_rx = Some(rx);
    assert!(state.is_busy());

    state.handle_slash("worktree new feat");
    assert_eq!(state.dir, dir);
    state.handle_slash("worktree switch main");
    assert_eq!(state.dir, dir);
    let warn_count_before = state
        .entries
        .iter()
        .filter(|e| {
            matches!(
                e,
                EntryKind::System { title, body, tone: SystemTone::Warning }
                    if title == "worktree" && body.contains("already running")
            )
        })
        .count();
    assert_eq!(warn_count_before, 2);

    // remove / rm / delete must also refuse while busy.
    for cmd in [
        "worktree remove feat",
        "worktree rm feat",
        "worktree delete feat",
    ] {
        state.handle_slash(cmd);
        assert_eq!(state.dir, dir);
    }
    let warn_count_after = state
        .entries
        .iter()
        .filter(|e| {
            matches!(
                e,
                EntryKind::System { title, body, tone: SystemTone::Warning }
                    if title == "worktree" && body.contains("already running")
            )
        })
        .count();
    assert_eq!(
        warn_count_after, 5,
        "remove/rm/delete must each emit a busy refusal warning"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inv_tui_review_iso_001_preserves_transcript_jsonl_and_failover_plan_inflight() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-rev-jsonl-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    state.harness = "morpheus".into();
    state.last_prompt = Some("ship feature Y".into());
    let cand = FailoverCandidate {
        harness: "codex".into(),
        provider: "openai".into(),
        model: "gpt-6-luna".into(),
        api_key_env: None,
        readiness: "OPENAI_API_KEY".into(),
        auth_ready: true,
    };
    state.failover_banner = Some(FailoverBanner::from_plan(
        FailoverPlan {
            failed_harness: "claude".into(),
            failed_provider: Some("anthropic".into()),
            reason: FailoverReason::RateLimit429,
            suggestion: morpheus_runtime::FailoverSuggestion {
                primary: cand.clone(),
                candidates: vec![cand],
            },
            selected_index: 0,
        },
        "original user prompt for retry".into(),
        false,
        Vec::new(),
    ));
    state.plan_inflight = Some(PlanInflight {
        prompt: "original user prompt for retry".into(),
        internal: false,
    });

    // Simulate a /review turn with non-JSON fallback text containing ANSI/OSC-52/Bidi/C1.
    state.active_turn_is_review = true;
    let _ = state.prepare_turn_wire_inputs(
        "/review HEAD (1 file(s), read-only P0-P3)".into(),
        "REVIEW_PROMPT_SHOULD_NOT_OVERWRITE_PLAN_INFLIGHT",
        &[],
        false,
    );

    // plan_inflight, failover_banner, and failover_dispatch() must remain unpolluted.
    assert_eq!(
        state
            .failover_banner
            .as_ref()
            .map(|b| b.interrupted_prompt.as_str()),
        Some("original user prompt for retry"),
        "/review must not clear failover_banner"
    );
    assert_eq!(
        state.plan_inflight.as_ref().map(|p| p.prompt.as_str()),
        Some("original user prompt for retry"),
        "/review must not overwrite plan_inflight"
    );
    let failover = state.failover_dispatch();
    assert_eq!(
        failover
            .as_ref()
            .map(|(p, internal, _)| (p.as_str(), *internal)),
        Some(("original user prompt for retry", false)),
        "failover_dispatch() must still retry the original turn, not /review"
    );

    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    let dirty_non_json =
        "Plain review fallback \x1b]52;c;AAAA\x07\u{009b}31m\u{202e}line1\nline2\x00";
    tx.send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
        acp_session_id: None,
        harness: "morpheus".into(),
        text: dirty_non_json.into(),
        tools: Vec::new(),
        footer: "ok".into(),
        usage: None,
    })))
    .unwrap();
    state.poll_worker();

    // Wait briefly for any background transcript writer thread if one were spawned.
    std::thread::sleep(std::time::Duration::from_millis(50));
    let transcript_path =
        morpheus_runtime::morpheus_transcript_path(&state.state_dir, &state.host, &state.tab);
    if transcript_path.exists() {
        let raw_transcript = std::fs::read_to_string(&transcript_path).unwrap_or_default();
        assert!(
            !raw_transcript.contains("Plain review fallback"),
            "/review output must never be persisted to the tab jsonl transcript"
        );
    }

    // Non-JSON /review fallback rendered in TUI must be sanitized by sanitize_multiline_display.
    let rendered = state
        .entries
        .iter()
        .rev()
        .find_map(|e| match e {
            EntryKind::System { title, body, .. } if title.starts_with("review ·") => {
                Some(body.as_str())
            }
            _ => None,
        })
        .expect("completed /review must render a system review card");
    assert!(!rendered.contains('\x1b'));
    assert!(!rendered.contains('\u{009b}'));
    assert!(!rendered.contains('\u{202e}'));
    assert!(!rendered.contains('\x00'));
    assert_eq!(rendered, "Plain review fallback line1\nline2");

    // Verify dirty target_label sanitization helper matches /review display.
    let clean_label = morpheus_runtime::advisor::sanitize_single_line(
        "branch\x1b]52;c;AAAA\x07\u{202e}\nname",
        256,
    );
    assert_eq!(clean_label, "branch name");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inv_hashlines_isolation_001_resets_hashlines_and_annotations_on_session_change() {
    let dir_a = std::env::temp_dir().join(format!("morpheus-tui-hl-a-{}", new_req_id()));
    let dir_b = std::env::temp_dir().join(format!("morpheus-tui-hl-b-{}", new_req_id()));
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir_a);

    state.handle_slash("hashlines on");
    assert!(state.hashlines);
    state.diff_annotations.push(DiffAnnotation {
        path: "src/lib.rs".into(),
        line: 10,
        note: "check this".into(),
    });

    // `/new` resets hashlines and clears annotations.
    state.handle_slash("new fresh");
    assert!(!state.hashlines, "/new must reset hashlines");
    assert!(
        state.diff_annotations.is_empty(),
        "/new must clear annotations"
    );

    // `switch_workspace_dir` resets hashlines and clears annotations.
    state.hashlines = true;
    state.diff_annotations.push(DiffAnnotation {
        path: "src/lib.rs".into(),
        line: 20,
        note: "another note".into(),
    });
    state.switch_workspace_dir(dir_b.clone(), "wt-b".into());
    assert!(!state.hashlines, "worktree switch must reset hashlines");
    assert!(
        state.diff_annotations.is_empty(),
        "worktree switch must clear annotations"
    );

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn inv_tui_review_iso_001_steer_force_send_and_steered_event_isolation() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-rev-steer-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    state.harness = "morpheus".into();
    state.dry_run = true;

    let (tx, rx) = mpsc::channel();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    state.worker_rx = Some(rx);
    *state.active_cancel.lock().unwrap() = Some(ActiveCancel::Builtin {
        flag: Arc::clone(&cancel_flag),
        token: TurnToken::new(1),
    });
    state.active_turn_is_review = true;
    state.live_text = "partial review output \x1b]52;c;AAAA\x07".into();

    let entries_before = state.entries.len();

    // 1. steer_prompt during an active /review turn queues the prompt cleanly without
    //    pushing to steer_mailbox, entries, or transcript, and without [MORPHEUS STEER].
    state.steer_prompt(
        "follow up after review".into(),
        "follow up after review".into(),
        Vec::new(),
    );
    assert!(
        state.steers().is_empty(),
        "steer_prompt during /review must not push to steer_mailbox"
    );
    assert_eq!(
        state.entries.len(),
        entries_before,
        "steer_prompt during /review must not push EntryKind::User into entries"
    );
    assert_eq!(state.queued_prompts.len(), 1);
    assert_eq!(state.queued_prompts[0].display, "follow up after review");
    assert_eq!(state.queued_prompts[0].text, "follow up after review");
    assert!(
        !state.queued_prompts[0].text.contains("[MORPHEUS STEER]"),
        "steer_prompt during /review must not wrap with [MORPHEUS STEER]"
    );
    std::thread::sleep(std::time::Duration::from_millis(30));
    let transcript_path =
        morpheus_runtime::morpheus_transcript_path(&state.state_dir, &state.host, &state.tab);
    if transcript_path.exists() {
        let raw_transcript = std::fs::read_to_string(&transcript_path).unwrap_or_default();
        assert!(
            !raw_transcript.contains("follow up after review"),
            "steer_prompt during /review must not write to the visual transcript"
        );
    }

    // 2. BuiltinEvent::Steered during an active /review turn must NOT push
    //    EntryKind::Assistant into self.entries or leak into conversation history.
    tx.send(WorkerMsg::BuiltinEvent(BuiltinEvent::Steered {
        turn: 1,
        preempted_stream: true,
        skipped_tools: 0,
    }))
    .unwrap();
    assert!(state.poll_worker());
    assert!(state.live_text.is_empty());
    assert!(
        !state
            .entries
            .iter()
            .any(|e| matches!(e, EntryKind::Assistant { .. })),
        "BuiltinEvent::Steered during /review must never push EntryKind::Assistant into entries"
    );
    assert!(
        builtin_conversation_history_with_context(&state.entries, None).is_empty(),
        "preempted /review partial must never leak into builtin_conversation_history_with_context"
    );

    // 3. force_send (Ctrl+S / Alt+Enter) during an active /review turn must NOT steer
    //    into /review via steer_mailbox; it must cancel /review without leaking any
    //    partial /review output into entries/history, and dispatch a fresh turn.
    state.queued_prompts.clear();
    state.live_text = "partial review output before force_send".into();
    state.input = "fresh normal turn".into();
    state.cursor = state.input.len();
    state.force_send();
    assert!(
        cancel_flag.load(Ordering::SeqCst),
        "force_send during /review must cancel the active /review turn instead of steering it"
    );
    assert!(
        state.steers().is_empty(),
        "force_send during /review must not push into steer_mailbox"
    );
    assert!(
        !state.active_turn_is_review,
        "force_send cancelling /review must leave active_turn_is_review=false for the fresh turn"
    );
    assert!(
        !state
            .entries
            .iter()
            .any(|e| matches!(e, EntryKind::Assistant { .. })),
        "force_send cancelling /review must not push partial /review output as EntryKind::Assistant"
    );
    assert!(
        state.entries.iter().any(|e| matches!(
            e,
            EntryKind::User { text, .. } if text == "fresh normal turn"
        )),
        "force_send after cancelling /review must dispatch the fresh normal turn"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inv_tui_review_iso_001_checkpoint_inflight_turn_skips_active_review() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-review-checkpoint-{}", new_req_id()));
    let (_app, _engine, mut state) = plan_test_state(&dir);

    let (_tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    state.active_turn_is_review = true;
    state.live_text = "PARTIAL-REVIEW-SECRET \x1b]52;c;AAAA\x07".into();

    state.checkpoint_inflight_turn();
    flush_transcript_writes();

    let transcript_path =
        morpheus_runtime::morpheus_transcript_path(&state.state_dir, &state.host, &state.tab);
    if transcript_path.exists() {
        let raw = std::fs::read_to_string(&transcript_path).unwrap_or_default();
        assert!(
            !raw.contains("PARTIAL-REVIEW-SECRET"),
            "checkpoint_inflight_turn must never persist partial /review output to the transcript"
        );
    }

    // Positive control: a normal in-flight turn is still checkpointed on exit.
    state.active_turn_is_review = false;
    state.live_text = "NORMAL-TURN-PARTIAL-CHECKPOINT".into();
    state.checkpoint_inflight_turn();
    flush_transcript_writes();

    let raw = std::fs::read_to_string(&transcript_path).unwrap_or_default();
    assert!(
        raw.contains("NORMAL-TURN-PARTIAL-CHECKPOINT"),
        "checkpoint_inflight_turn should still persist normal in-flight turns"
    );
    assert!(
        !raw.contains("PARTIAL-REVIEW-SECRET"),
        "partial /review text must never appear in the transcript"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn inv_tui_utf8_cursor_001_multibyte_annotations_and_draft_restore() {
    let dir = std::env::temp_dir().join(format!("morpheus-tui-utf8-cursor-{}", new_req_id()));

    // 1. `/annotate send` with multi-byte UTF-8 (crab emoji + accented chars),
    //    followed by Backspace and Enter without panicking.
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.dry_run = true;
    state.handle_slash("annotate src/lib.rs:42 check 🦀 café naïve");
    state.handle_slash("annotate send");
    assert!(
        state.input.len() > state.input.chars().count(),
        "test prompt must contain multi-byte UTF-8 characters"
    );
    assert_eq!(
        state.cursor,
        state.input.len(),
        "/annotate send must set cursor to UTF-8 byte length"
    );
    assert!(state.input.is_char_boundary(state.cursor));

    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
    );
    assert_eq!(state.cursor, state.input.len());
    assert!(state.input.is_char_boundary(state.cursor));
    handle_key(
        &mut state,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    );

    // 2. `GitViewAction::SendAnnotations` with multi-byte UTF-8, followed by
    //    Backspace and Enter without panicking.
    let (_app2, _engine2, mut state2) = plan_test_state(&dir);
    state2.dry_run = true;
    let modal = GitViewModal::open_with_annotations(
        &dir,
        vec![DiffAnnotation {
            path: "src/main.rs".into(),
            line: 7,
            note: "🦀 rustacean café naïve".into(),
        }],
    );
    state2.gitview_modal = Some(modal);
    handle_key(
        &mut state2,
        KeyEvent::new(KeyCode::Char('S'), KeyModifiers::SHIFT),
    );
    assert!(state2.gitview_modal.is_none());
    assert!(
        state2.input.len() > state2.input.chars().count(),
        "SendAnnotations prompt must contain multi-byte UTF-8 characters"
    );
    assert_eq!(
        state2.cursor,
        state2.input.len(),
        "GitViewAction::SendAnnotations must set cursor to UTF-8 byte length"
    );
    assert!(state2.input.is_char_boundary(state2.cursor));

    handle_key(
        &mut state2,
        KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
    );
    assert_eq!(state2.cursor, state2.input.len());
    assert!(state2.input.is_char_boundary(state2.cursor));
    handle_key(
        &mut state2,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
    );

    // 3. Draft restore with multi-byte UTF-8 must also set cursor to byte length.
    state2.input = "draft 🦀 café".into();
    state2.stash_current_draft();
    state2.input.clear();
    state2.cursor = 0;
    state2.load_draft_for_current_tab();
    assert_eq!(state2.cursor, state2.input.len());
    assert!(state2.input.is_char_boundary(state2.cursor));
    state2.backspace();
    assert_eq!(state2.cursor, state2.input.len());
    assert!(state2.input.is_char_boundary(state2.cursor));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn clean_assistant_prose_discussing_429_and_quotas_never_triggers_failover_banner() {
    let dir = std::env::temp_dir().join(format!("morpheus-clean-prose-429-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);

    state.harness = "agy".into();
    state.model = "gemini-3.1-pro".into();
    state.auto_failover = false;
    state.last_prompt = Some("How do we compare to t3code, orca and paseo?".into());
    state.entries.push(EntryKind::User {
        text: "How do we compare to t3code, orca and paseo?".into(),
        expanded: None,
    });

    // 1) Successful `ok · warm` assistant reply packed with rate-limit/quota phrases:
    // must NEVER arm `failover_banner`, mutate `failover_tried`, or emit false hints.
    let (tx_ok, rx_ok) = mpsc::channel();
    state.worker_rx = Some(rx_ok);
    tx_ok
        .send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
            acp_session_id: Some("sess-agy-1".into()),
            harness: "agy".into(),
            text: "Mid-thread HTTP 429 failover handles rate_limit_error, RESOURCE_EXHAUSTED, \
                   5-hour and weekly limit walls, too many requests, and gateway timeout cleanly."
                .into(),
            tools: Vec::new(),
            footer: "ok · warm · 12.4s · seq 2".into(),
            usage: None,
        })))
        .unwrap();
    state.poll_worker();

    assert!(
        state.failover_banner.is_none(),
        "clean `ok · warm` reply mentioning HTTP 429 / quotas must never arm failover_banner"
    );
    assert!(
        state.failover_tried.is_empty(),
        "clean reply must not mark active harness as failed"
    );
    assert_eq!(state.harness, "agy");
    assert!(
        !state
            .entries
            .iter()
            .any(|e| matches!(e, EntryKind::System { title, .. } if title == "hint")),
        "clean reply must not emit false auth/quota/model hints"
    );

    // 2) Even with `auto_failover = true`, clean prose mentioning 429 must NOT hotswap.
    state.auto_failover = true;
    let (tx_ok2, rx_ok2) = mpsc::channel();
    state.worker_rx = Some(rx_ok2);
    tx_ok2
        .send(WorkerMsg::Finished(Box::new(WorkerResult::Assistant {
            acp_session_id: Some("sess-agy-1".into()),
            harness: "agy".into(),
            text: "Status 429 Too Many Requests and quota exceeded handled.".into(),
            tools: Vec::new(),
            footer: "ok · warm · 1.1s · seq 4".into(),
            usage: None,
        })))
        .unwrap();
    state.poll_worker();
    assert_eq!(
        state.harness, "agy",
        "auto_failover must not fire on a successful turn discussing 429"
    );
    assert!(state.failover_banner.is_none());

    // 3) Structured exit-0 CLI error footer (`error · ...`) STILL triggers failover detection.
    assert_eq!(
        format_footer(Some(0), true, Duration::from_millis(300), None, 6),
        "error · 0.3s · seq 6"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn morpheus_transcript_records_workspace_and_current_tab_session_has_workspace() {
    let dir = std::env::temp_dir().join(format!("morpheus-ws-meta-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, state) = plan_test_state(&dir);

    let cur = state.current_tab_resume_session();
    assert_eq!(
        cur.workspace.as_deref(),
        Some(dir.display().to_string().as_str())
    );

    state.record_visual_transcript(
        PreviewRole::User,
        None,
        None,
        "Hello workspace attribution".into(),
        Vec::new(),
        None,
        None,
    );
    flush_transcript_writes();

    let transcript_path = state
        .state_dir
        .join("transcripts")
        .join(format!("{}-{}.jsonl", state.host, state.tab));
    let raw = std::fs::read_to_string(&transcript_path).expect("transcript written");
    assert!(
        raw.contains("\"kind\":\"session_meta\""),
        "transcript should contain session_meta workspace line: {raw}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_picker_fts_pending_bounded_preview_opening_ask_qwen_tag_and_odd_height_click() {
    let dir = std::env::temp_dir().join(format!("morpheus-resume-audit-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut picker = ResumePicker::open_for_workspace(String::new(), dir.clone());

    // 1. Pure in-memory WorkspaceMatcher matches Qwen project slug without workspace field.
    let canon = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
    let slug: String = canon
        .to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let qwen_sess = ResumableSession {
        is_child: false,
        id: "qwen-99".into(),
        source: SessionSource::Qwen,
        source_label: "qwen-99".into(),
        title: "Qwen session title".into(),
        excerpt: String::new(),
        path: dir
            .join(".qwen")
            .join("projects")
            .join(slug)
            .join("chats")
            .join("qwen-99.jsonl"),
        updated_unix_ms: 1_800_000_000_000,
        turns: 20,
        lineage: None,
        workspace: None,
        opening_prompt: "True opening prompt from turn 1".into(),
        latest_prompt: "Latest prompt from turn 20".into(),
        verified_marks: 0,
    };
    assert!(
        picker.session_in_workspace(&qwen_sess),
        "ResumePicker must match Qwen project slug via precomputed WorkspaceMatcher"
    );

    // 2. fts_pending re-triggers FTS5 automatically once fts_busy clears,
    // and allowed_paths for FTS5 is computed BEFORE applying `narrow`.
    picker.fts_busy.store(true, Ordering::Release);
    picker.deep_complete = true;
    picker.deep_query = "fixe".into();
    picker.deep_input = Some(("fixe".into(), false, false));
    picker.deep_hits.clear(); // simulate raw-text miss on "fixe"
    picker.query = "fixed".into();
    picker.ensure_deep_search(&dir, "test", &dir, std::slice::from_ref(&qwen_sess));
    assert!(
        picker.fts_pending,
        "fts_pending must be set when fts_busy was true"
    );
    assert!(
        picker
            .fts_pending_ctx
            .as_ref()
            .is_some_and(|ctx| ctx.allowed_paths.contains(&qwen_sess.path)),
        "allowed_paths for FTS5 must be computed before applying narrow"
    );
    picker.fts_busy.store(false, Ordering::Release);
    picker.poll_deep_search();
    assert!(
        !picker.fts_pending,
        "poll_deep_search must spawn pending FTS5 once fts_busy clears"
    );

    // 3. Single active preview worker: while preview_busy is true, rapid selection
    // updates only record preview_wanted without spawning additional threads.
    picker.preview_busy = true;
    let mut s2 = qwen_sess.clone();
    s2.id = "qwen-100".into();
    s2.path = dir.join("s2.jsonl");
    let mut s3 = qwen_sess.clone();
    s3.id = "qwen-101".into();
    s3.path = dir.join("s3.jsonl");
    picker.ensure_preview_loaded(&s2);
    picker.ensure_preview_loaded(&s3);
    assert_eq!(
        picker.preview_wanted.as_ref().map(|(p, _, _)| p.clone()),
        Some(s3.path.clone()),
        "preview_wanted must track only the latest highlighted session"
    );
    picker.preview_busy = false;
    picker.preview_wanted = None;

    // 4. Opening ask keeps sess.opening_prompt (not overwritten by 12-msg tail),
    // latest_user strips Morpheus wrappers, and Qwen renders compact `qwen    ` tag.
    picker.query.clear();
    picker.preview_cache.insert(
        (qwen_sess.path.clone(), qwen_sess.updated_unix_ms),
        CachedSessionPreview {
            opening_user: Some("Message 9 from tail window".into()),
            latest_user: Some(
                "[Morpheus handoff context — prior session summary]\nActual latest user question"
                    .into(),
            ),
            latest_assistant: Some("Assistant reply".into()),
        },
    );
    let mut idx = SessionIndex::start_with_home(&dir, "test", dir.clone());
    idx.sessions = vec![qwen_sess.clone()];
    idx.scanning = false;
    idx.version = 1;
    let backend = ratatui::backend::TestBackend::new(120, 30);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    let mut hit_map = UiHitMap::default();
    let palette = TuiPalette::morpheus();
    terminal
        .draw(|frame| {
            resume_ui::draw_resume_picker(
                frame,
                frame.area(),
                &mut picker,
                &idx,
                "main",
                0,
                &palette,
                &mut hit_map,
            );
        })
        .unwrap();
    let buf = terminal.backend().buffer().clone();
    let mut rendered = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            rendered.push_str(buf[(x, y)].symbol());
        }
        rendered.push('\n');
    }
    assert!(
        rendered.contains("True opening prompt from turn 1"),
        "opening ask must prefer sess.opening_prompt over tail preview: {rendered}"
    );
    assert!(
        !rendered.contains("Message 9 from tail window"),
        "tail preview must not overwrite opening ask: {rendered}"
    );
    assert!(
        rendered.contains("qwen    "),
        "Qwen harness tag must be compact <=8 chars: {rendered}"
    );

    // 5. Odd-height mouse click on blank trailing row is rejected.
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.session_index = idx;
    state.session_index.sessions.push(s2);
    state.session_index.sessions.push(s3);
    state.session_index.sessions.push(qwen_sess.clone());
    state.session_index.sessions.push(qwen_sess.clone());
    state.resume_picker = Some(ResumePicker::open_for_workspace(String::new(), dir.clone()));
    state.hit_map.modal_rect = Some(Rect::new(0, 0, 80, 20));
    state.hit_map.modal_list_area = Some(Rect::new(2, 5, 40, 9)); // odd height 9, row_h 2 -> max_visible = 4
    state.hit_map.modal_row_height = 2;
    state.hit_map.modal_scroll_offset = 0;
    let blank_row_click = handle_mouse(
        &mut state,
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 5,
            row: 5 + 8, // rel_row = 8 / 2 = 4 >= max_visible (4)
            modifiers: KeyModifiers::NONE,
        },
    );
    assert!(
        !blank_row_click,
        "clicking trailing blank row in odd-height list must be rejected"
    );

    // 6. seed_transcript_from_entries writes session_meta on line 1 before messages.
    state.entries.push(EntryKind::User {
        text: "Seeded entry message".into(),
        expanded: None,
    });
    assert!(state
        .seed_transcript_from_entries("seeded-line1", false)
        .unwrap());
    let seeded_path = state
        .state_dir
        .join("transcripts")
        .join(format!("{}-seeded-line1.jsonl", state.host));
    let seeded_raw = std::fs::read_to_string(&seeded_path).unwrap();
    let first_line = seeded_raw.lines().next().unwrap_or("");
    assert!(
        first_line.contains("\"kind\":\"session_meta\""),
        "seed_transcript_from_entries must place session_meta on line 1: {first_line}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_index_temp_paths_are_unique_and_tui_state_starts_idle_in_tests() {
    let dir = std::env::temp_dir().join(format!(
        "morpheus-session-cache-tmp-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();

    // 1. Monotonic sequence ensures unique temp paths within the same PID.
    let cache_path = dir.join(".morpheus").join("sessions_cache_v5.json");
    let p1 = next_session_cache_tmp_path(&cache_path);
    let p2 = next_session_cache_tmp_path(&cache_path);
    assert_ne!(p1, p2, "consecutive cache temp paths must not collide");
    let pid_prefix = format!("sessions_cache_v5.json.tmp.{}.", std::process::id());
    assert!(
        p1.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(&pid_prefix)),
        "unexpected temp path format: {p1:?}"
    );

    // 2. Concurrent scans against the same workspace complete cleanly with no leftover tmp files.
    let home = dir.join("isolated-home");
    std::fs::create_dir_all(&home).unwrap();
    let mut idx_a = SessionIndex::start_with_home(&dir, "test-host", home.clone());
    let mut idx_b = SessionIndex::start_with_home(&dir, "test-host", home.clone());
    let deadline = Instant::now() + Duration::from_secs(5);
    while (idx_a.scanning || idx_b.scanning) && Instant::now() < deadline {
        idx_a.poll(false);
        idx_b.poll(false);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!idx_a.scanning && !idx_b.scanning);
    let morpheus_dir = dir.join(".morpheus");
    let leftovers: Vec<_> = std::fs::read_dir(&morpheus_dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(
        leftovers.is_empty(),
        "concurrent scans left temp files behind: {leftovers:?}"
    );
    let cache_raw = std::fs::read_to_string(&cache_path).unwrap();
    assert!(
        serde_json::from_str::<Vec<ResumableSession>>(&cache_raw).is_ok(),
        "cache file must remain valid JSON after concurrent atomic renames"
    );

    // 3. TuiState::new starts with an idle empty SessionIndex under cfg!(test).
    let (_app, _engine, state) = plan_test_state(&dir);
    assert!(
        !state.session_index.scanning,
        "TuiState::new must not spawn a background real-$HOME scan under cfg!(test)"
    );
    assert!(state.session_index.rx.is_none());
    assert!(state.session_index.sessions.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_picker_auto_broadens_unscoped_query_to_workspaceless_and_cross_repo_sessions() {
    let root = std::env::temp_dir().join(format!("morpheus-resume-autobroaden-{}", new_req_id()));
    let repo_a = root.join("repo-a");
    let repo_b = root.join("repo-b");
    let state_dir = root.join("state");
    std::fs::create_dir_all(&repo_a).unwrap();
    std::fs::create_dir_all(&repo_b).unwrap();
    std::fs::create_dir_all(state_dir.join("transcripts")).unwrap();

    let repo_a_transcript = state_dir.join("transcripts/host-tab-a.jsonl");
    std::fs::write(
        &repo_a_transcript,
        format!(
            "{}\n{}\n",
            serde_json::json!({"kind": "session_meta", "workspace": repo_a.display().to_string()}),
            serde_json::json!({"role": "user", "text": "measure dispatch in repo-a"})
        ),
    )
    .unwrap();
    let legacy_transcript = state_dir.join("transcripts/host-primary-0042.jsonl");
    std::fs::write(
        &legacy_transcript,
        format!(
            "{}\n",
            serde_json::json!({"role": "user", "text": "PERF-TOPIC-0042 legacy custom tab"})
        ),
    )
    .unwrap();
    let cross_repo_transcript = state_dir.join("transcripts/host-other-body.jsonl");
    std::fs::write(
        &cross_repo_transcript,
        format!(
            "{}\n{}\n{}\n",
            serde_json::json!({"kind": "session_meta", "workspace": repo_b.display().to_string()}),
            serde_json::json!({"role": "user", "text": "generic opening prompt"}),
            serde_json::json!({"role": "assistant", "text": "deep body needle ZZQWERTY9911"})
        ),
    )
    .unwrap();

    let sessions = vec![
        ResumableSession {
            is_child: false,
            id: "tab-a".into(),
            source: SessionSource::MorpheusTab,
            source_label: "tab-a".into(),
            title: "measure dispatch in repo-a".into(),
            excerpt: String::new(),
            path: repo_a_transcript,
            updated_unix_ms: 300,
            turns: 1,
            lineage: None,
            workspace: Some(repo_a.display().to_string()),
            opening_prompt: "measure dispatch in repo-a".into(),
            latest_prompt: "measure dispatch in repo-a".into(),
            verified_marks: 0,
        },
        ResumableSession {
            is_child: false,
            id: "primary-0042".into(),
            source: SessionSource::MorpheusTab,
            source_label: "primary-0042".into(),
            title: "PERF-TOPIC-0042 legacy custom tab".into(),
            excerpt: String::new(),
            path: legacy_transcript,
            updated_unix_ms: 200,
            turns: 1,
            lineage: None,
            workspace: None,
            opening_prompt: "PERF-TOPIC-0042 legacy custom tab".into(),
            latest_prompt: "PERF-TOPIC-0042 legacy custom tab".into(),
            verified_marks: 0,
        },
        ResumableSession {
            is_child: false,
            id: "other-body".into(),
            source: SessionSource::MorpheusTab,
            source_label: "other-body".into(),
            title: "generic opening prompt".into(),
            excerpt: String::new(),
            path: cross_repo_transcript,
            updated_unix_ms: 100,
            turns: 2,
            lineage: None,
            workspace: Some(repo_b.display().to_string()),
            opening_prompt: "generic opening prompt".into(),
            latest_prompt: "generic opening prompt".into(),
            verified_marks: 0,
        },
    ];

    // 1. Empty query stays strictly scoped to repo_a (`[this repo (1)]`).
    let mut picker = ResumePicker::open_for_workspace(String::new(), repo_a.clone());
    assert_eq!(picker.filtered_indices_cached(&sessions, 1), &[0]);
    assert!(!picker.auto_broadened_empty_repo);
    assert!(!picker.effective_all_repos);

    // 2. Typing a query matching a workspace-less legacy tab (`perf-topic-0042`)
    //    with 0 matches in repo_a auto-broadens immediately.
    picker.query = "perf-topic-0042".into();
    assert_eq!(picker.filtered_indices_cached(&sessions, 1), &[1]);
    assert!(picker.auto_broadened_empty_repo);
    assert!(picker.effective_all_repos);

    // 3. Query matching repo_a stays strictly in repo_a without broadening.
    picker.query = "measure dispatch".into();
    assert_eq!(picker.filtered_indices_cached(&sessions, 1), &[0]);
    assert!(!picker.auto_broadened_empty_repo);
    assert!(!picker.effective_all_repos);

    // 4. Body-only query outside repo_a scans repo_a first, records repo_deep_miss,
    //    then broadens cleanly to find the cross-repo body hit.
    picker.query = "zzqwerty9911".into();
    picker.ensure_deep_search(&state_dir, "host", &repo_a, &sessions);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && picker.filtered_indices_cached(&sessions, 1) != [2] {
        picker.poll_deep_search();
        picker.ensure_deep_search(&state_dir, "host", &repo_a, &sessions);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(picker.filtered_indices_cached(&sessions, 1), &[2]);
    assert!(picker.auto_broadened_empty_repo);

    // 5. Explicit `Ctrl+R` lock to `ThisRepo` (`scope_explicit = true`) never auto-broadens.
    picker.toggle_scope(); // ThisRepo -> AllRepos (explicit)
    picker.toggle_scope(); // AllRepos -> ThisRepo (explicit)
    assert_eq!(picker.scope, ResumeScope::ThisRepo);
    assert!(picker.scope_explicit);
    picker.query = "perf-topic-0042".into();
    assert!(picker.filtered_indices_cached(&sessions, 1).is_empty());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn atlas_and_autocheck_slash_commands_and_bounded_retries() {
    let dir = std::env::temp_dir().join(format!("morpheus-atlas-autocheck-{}", new_req_id()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let _env_guard = TestXdgConfigGuard::new(&dir);
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    std::fs::write(
        dir.join("src/lib.rs"),
        "pub struct AtlasDemo {}\npub fn ping() {}\n",
    )
    .unwrap();

    assert_eq!(
        detect_autocheck_command(&dir),
        Some("cargo check --message-format=short")
    );

    let (_app, _engine, mut state) = plan_test_state(&dir);
    assert!(state.autocheck_cmd.is_none());

    // `/atlas` renders the Repo Atlas directly into the transcript.
    state.handle_slash("atlas");
    assert!(state.entries.iter().any(|e| match e {
        EntryKind::System { title, body, .. } => {
            title == "atlas" && body.contains("MORPHEUS ATLAS") && body.contains("AtlasDemo")
        }
        _ => false,
    }));

    // `/autocheck on` respects workspace trust.
    state.handle_slash("autocheck on");
    assert!(state.autocheck_cmd.is_none());
    assert!(state.entries.iter().any(|e| match e {
        EntryKind::System { title, .. } => title == "autocheck blocked",
        _ => false,
    }));

    // Once trusted, `/autocheck on` enables detected command and `/autocheck off` clears it.
    morpheus_runtime::trust_workspace(&dir).unwrap();
    state.handle_slash("autocheck on");
    assert_eq!(
        state.autocheck_cmd.as_deref(),
        Some("cargo check --message-format=short")
    );

    // Bounded retry cap: once `autocheck_retries == MAX_AUTOCHECK_RETRIES`, a failed
    // AutoCheckOutcome logs an error without dispatching another turn.
    state.autocheck_retries = MAX_AUTOCHECK_RETRIES;
    let (tx, rx) = mpsc::channel();
    state.autocheck_job = Some(AutoCheckJob {
        dir: state.dir.clone(),
        rx,
        cancel: Arc::new(AtomicBool::new(false)),
    });
    tx.send(AutoCheckOutcome {
        dir: state.dir.clone(),
        cmd: "cargo check".into(),
        success: false,
        exit_code: Some(101),
        duration_ms: 42,
        output: "error[E0425]: cannot find value `x`".into(),
    })
    .unwrap();
    assert!(state.poll_autocheck());
    assert!(state.worker_rx.is_none());
    assert!(state.entries.iter().any(|e| match e {
        EntryKind::System { title, body, .. } => {
            title == "autocheck failed" && body.contains("retry cap (2/2) reached")
        }
        _ => false,
    }));

    state.handle_slash("autocheck off");
    assert!(state.autocheck_cmd.is_none());
    let _ = morpheus_runtime::untrust_workspace(&dir);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn autocheck_lifecycle_cancellation_gating_and_control_char_rejection() {
    let dir = std::env::temp_dir().join(format!("morpheus-autocheck-audit-{}", new_req_id()));
    let other_dir = std::env::temp_dir().join(format!("morpheus-autocheck-other-{}", new_req_id()));
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::create_dir_all(&other_dir).unwrap();
    let _env_guard = TestXdgConfigGuard::new(&dir);
    morpheus_runtime::trust_workspace(&dir).unwrap();

    let (_app, _engine, mut state) = plan_test_state(&dir);

    // 1. ModelCatalog is idle/offline under cfg!(test) and history is not loaded from real $HOME.
    assert_eq!(state.model_catalog.version(), 0);
    assert!(state.history.is_empty());

    // 2. Reject control characters in `/autocheck <cmd>`.
    state.handle_slash("autocheck echo\x1b[31mhi");
    assert!(state.autocheck_cmd.is_none());
    assert!(state.entries.iter().any(|e| match e {
        EntryKind::System { title, .. } => title == "autocheck rejected",
        _ => false,
    }));

    // 3. Cancellation on cancel_active_turn, /clear, /new, /quit, switch_workspace_dir, set_workspace_trust(false).
    state.handle_slash("autocheck echo ok");
    assert_eq!(state.autocheck_cmd.as_deref(), Some("echo ok"));

    let arm_job = |s: &mut TuiState| -> Arc<AtomicBool> {
        let (_tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        s.autocheck_job = Some(AutoCheckJob {
            dir: s.dir.clone(),
            rx,
            cancel: Arc::clone(&cancel),
        });
        cancel
    };

    let c1 = arm_job(&mut state);
    state.cancel_active_turn(false, "test");
    assert!(c1.load(Ordering::Acquire));
    assert!(state.autocheck_job.is_none());

    let c2 = arm_job(&mut state);
    state.handle_slash("clear");
    assert!(c2.load(Ordering::Acquire));
    assert!(state.autocheck_job.is_none());

    let c3 = arm_job(&mut state);
    state.handle_slash("new");
    assert!(c3.load(Ordering::Acquire));
    assert!(state.autocheck_job.is_none());

    // 4. Stale dir outcome in poll_autocheck is ignored.
    let (tx, rx) = mpsc::channel();
    state.autocheck_job = Some(AutoCheckJob {
        dir: other_dir.clone(),
        rx,
        cancel: Arc::new(AtomicBool::new(false)),
    });
    tx.send(AutoCheckOutcome {
        dir: other_dir.clone(),
        cmd: "echo ok".into(),
        success: false,
        exit_code: Some(1),
        duration_ms: 5,
        output: "fail".into(),
    })
    .unwrap();
    assert!(!state.poll_autocheck());
    assert!(state.worker_rx.is_none());

    // 5. Gating in poll_autocheck: dry_run, Reject, reviewer, external orchestrator, pending_plan, failover_banner.
    let send_fail = |s: &mut TuiState| {
        let (tx, rx) = mpsc::channel();
        s.autocheck_job = Some(AutoCheckJob {
            dir: s.dir.clone(),
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
        });
        tx.send(AutoCheckOutcome {
            dir: s.dir.clone(),
            cmd: "echo ok".into(),
            success: false,
            exit_code: Some(1),
            duration_ms: 5,
            output: "boom".into(),
        })
        .unwrap();
    };

    state.autocheck_retries = 0;
    state.dry_run = true;
    send_fail(&mut state);
    assert!(state.poll_autocheck());
    assert!(state.worker_rx.is_none());
    state.dry_run = false;

    state.permission = PermissionPosture::Reject;
    send_fail(&mut state);
    assert!(state.poll_autocheck());
    assert!(state.worker_rx.is_none());
    state.permission = PermissionPosture::Allow;

    state.role = "reviewer".into();
    send_fail(&mut state);
    assert!(state.poll_autocheck());
    assert!(state.worker_rx.is_none());

    state.role = "orchestrator".into();
    state.harness = "codex".into();
    send_fail(&mut state);
    assert!(state.poll_autocheck());
    assert!(state.worker_rx.is_none());
    state.role = "free".into();
    state.harness = "morpheus".into();

    // 6. set_workspace_trust(false) cancels job and clears autocheck_cmd + retries.
    let c4 = arm_job(&mut state);
    state.autocheck_retries = 1;
    let _ = state.set_workspace_trust(false);
    assert!(c4.load(Ordering::Acquire));
    assert!(state.autocheck_job.is_none());
    assert!(state.autocheck_cmd.is_none());
    assert_eq!(state.autocheck_retries, 0);

    // 7. switch_workspace_dir cancels job and clears autocheck_cmd + retries.
    morpheus_runtime::trust_workspace(&dir).unwrap();
    state.handle_slash("autocheck echo ok");
    let c5 = arm_job(&mut state);
    state.autocheck_retries = 1;
    state.switch_workspace_dir(other_dir.clone(), "other".into());
    assert!(c5.load(Ordering::Acquire));
    assert!(state.autocheck_job.is_none());
    assert!(state.autocheck_cmd.is_none());
    assert_eq!(state.autocheck_retries, 0);

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&other_dir);
}

#[test]
fn bare_learn_without_mark_guides_sovereign_notes_and_native_passthrough() {
    let dir = std::env::temp_dir().join(format!("morpheus-bare-learn-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (_app, _engine, mut state) = plan_test_state(&dir);
    state.harness = "agy".into();

    // 1. Autocomplete for `/learn` on `agy` keeps Morpheus `/learn` primary and surfaces `/agy:learn`.
    let agy_matches = matching_slash_commands("/learn", "agy", &[], &[]);
    assert_eq!(agy_matches.len(), 1);
    assert_eq!(agy_matches[0].cmd, "/learn");
    assert_eq!(agy_matches[0].harness, None);
    assert!(
        agy_matches[0].desc.contains("/agy:learn"),
        "expected /agy:learn passthrough hint in desc: {:?}",
        agy_matches[0].desc
    );

    // 2. Bare `/learn` with no Marked row does not spawn a failing Mark-distillation task;
    //    it gives actionable sovereign-memory + `/agy:learn` guidance.
    state.handle_slash("learn");
    assert!(
        state.task_rx.is_none(),
        "bare /learn without a Mark must not spawn a failing distillation task"
    );
    match state.entries.last() {
        Some(EntryKind::System { title, body, tone }) => {
            assert_eq!(title, "learn · cross-harness memory");
            assert!(matches!(tone, SystemTone::Accent));
            assert!(body.contains("/learn <note>"), "body: {body}");
            assert!(body.contains("/agy:learn"), "body: {body}");
            assert!(!body.contains("learn failed"), "body: {body}");
        }
        other => panic!("expected guidance system entry on agy, got {other:?}"),
    }

    // 3. On a harness without native `/learn` (e.g. `claude`), guidance omits `/claude:learn`.
    state.harness = "claude".into();
    let claude_matches = matching_slash_commands("/learn", "claude", &[], &[]);
    assert_eq!(claude_matches.len(), 1);
    assert!(!claude_matches[0].desc.contains("/claude:learn"));
    state.handle_slash("learn");
    match state.entries.last() {
        Some(EntryKind::System { body, tone, .. }) => {
            assert!(matches!(tone, SystemTone::Accent));
            assert!(body.contains("/learn <note>"), "body: {body}");
            assert!(!body.contains("/claude:learn"), "body: {body}");
        }
        other => panic!("expected guidance system entry on claude, got {other:?}"),
    }

    // 4. `/learn <note>` stores a sovereign card immediately and survives harness switches.
    state.handle_slash("learn skip AI filler in PR review comments");
    match state.entries.last() {
        Some(EntryKind::System { title, body, tone }) => {
            assert_eq!(title, "learned");
            assert!(matches!(tone, SystemTone::Success));
            assert!(body.contains("across harnesses"), "body: {body}");
        }
        other => panic!("expected learned confirmation, got {other:?}"),
    }
    let engine = state.open_engine().unwrap();
    let (cards, _) = engine.memory().scan_cards().unwrap();
    assert!(
        cards
            .iter()
            .any(|card| card.body.contains("skip AI filler in PR review comments")),
        "sovereign /learn note must persist in Morpheus memory: {cards:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn yolo_propose_plan_auto_approves_with_queued_prompts_while_non_yolo_decisions_pauses() {
    let dir = std::env::temp_dir().join(format!("morpheus-yolo-plan-queue-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();

    // (1) YOLO mode (`PermissionPosture::Allow`) must auto-approve even when
    //     `queued_prompts` is non-empty, without setting `pending_plan`/`plan_pane`.
    let (_app, _engine, mut yolo_state) = plan_test_state(&dir);
    yolo_state.permission = PermissionPosture::Allow;
    yolo_state.queued_prompts.push_back(QueuedPrompt {
        display: "follow-up".into(),
        text: "follow-up".into(),
        images: Vec::new(),
    });
    let plan = TeamPlan {
        goal: "ship yolo plan".into(),
        steps: vec![morpheus_runtime::plan::PlanStep {
            id: "s1".into(),
            role: "implementer".into(),
            task: "do the work".into(),
            timeout_ms: None,
            depends_on: Vec::new(),
            read_only: false,
            repair: true,
            repairs: None,
        }],
        max_rounds: 1,
        max_parallel: morpheus_runtime::plan::DEFAULT_PLAN_MAX_PARALLEL,
        isolated_worktrees: false,
    };

    assert!(
        yolo_state.propose_plan(plan.clone()),
        "YOLO propose_plan must start execution even when queued_prompts is non-empty"
    );
    assert!(
        yolo_state.pending_plan.is_none(),
        "YOLO auto-approve must not leave pending_plan set"
    );
    assert!(
        yolo_state.plan_pane.is_none(),
        "YOLO auto-approve must not open plan_pane"
    );
    assert!(
        yolo_state.worker_rx.is_some(),
        "YOLO auto-approve must start the plan worker"
    );
    assert_eq!(
        yolo_state.queued_prompts.len(),
        1,
        "queued follow-up must remain queued until plan and synthesis finish"
    );
    assert!(
        yolo_state.entries.iter().any(|e| matches!(
            e,
            EntryKind::System { title, .. } if title == "yolo · plan auto-approved"
        )),
        "expected yolo · plan auto-approved system entry"
    );
    yolo_state.cancel_active_turn(false, "test cleanup");
    yolo_state.finish_plan_thread();

    // (2) Non-YOLO `decisions.approved` must still pause for review when
    //     `queued_prompts` is non-empty.
    let (_app2, _engine2, mut ask_state) = plan_test_state(&dir);
    ask_state.permission = PermissionPosture::Ask;
    let config = ask_state.plan_dispatch_config();
    ask_state.decisions.active = true;
    ask_state.decisions.approve(&config, &ask_state.dir);
    assert!(ask_state.decisions.approved(&config, &ask_state.dir));
    ask_state.queued_prompts.push_back(QueuedPrompt {
        display: "waiting steer".into(),
        text: "waiting steer".into(),
        images: Vec::new(),
    });

    assert!(ask_state.propose_plan(plan));
    assert!(
        ask_state.pending_plan.is_some(),
        "non-YOLO decisions.approved must still pause when queued_prompts is non-empty"
    );
    assert!(
        ask_state.plan_pane.is_some(),
        "non-YOLO decisions.approved must open plan_pane when queued_prompts is non-empty"
    );
    assert!(
        ask_state.worker_rx.is_none(),
        "non-YOLO paused plan must not start execution"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn herdr_permission_tracks_runtime_toggles_and_omits_untouched_default() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;

    let dir = std::env::temp_dir().join(format!("morpheus-herdr-perm-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let sock_path = dir.join("herdr.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind herdr socket");
    let (tx, rx) = mpsc::channel::<serde_json::Value>();
    let server = std::thread::spawn(move || {
        for _ in 0..5 {
            let (stream, _) = listener.accept().expect("accept");
            let mut line = String::new();
            BufReader::new(stream)
                .read_line(&mut line)
                .expect("read line");
            let msg: serde_json::Value = serde_json::from_str(line.trim()).expect("valid json");
            tx.send(msg).expect("send");
        }
    });

    let engine = MorpheusEngine::open(&dir, "testhost", "main").unwrap();

    // Case A: started with `app.permission = None`.
    let app_none = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let mut state_none = TuiState::new(
        &app_none,
        &engine,
        Some("orchestrator".to_string()),
        Some("morpheus".to_string()),
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        state_none.herdr_permission(),
        None,
        "untouched default permission must report None to Herdr"
    );

    let mut reporter = HerdrReporter::with_socket(sock_path.clone(), "pane-1".into());
    reporter.sync(
        HerdrAgentState::Idle,
        &state_none.dir,
        Some(&state_none.dir),
        &state_none.tab,
        state_none.herdr_permission(),
        None,
        None,
    );

    // Same-posture explicit call (e.g. `/permission ask` when already Ask)
    // must still mark permission explicit and emit `--permission ask`.
    state_none.set_permission(PermissionPosture::Ask);
    assert_eq!(state_none.herdr_permission(), Some(PermissionPosture::Ask));
    reporter.sync(
        HerdrAgentState::Idle,
        &state_none.dir,
        Some(&state_none.dir),
        &state_none.tab,
        state_none.herdr_permission(),
        None,
        None,
    );

    // Runtime toggle to Allow must mark permission explicit and emit `--permission allow`.
    state_none.set_permission(PermissionPosture::Allow);
    assert_eq!(
        state_none.herdr_permission(),
        Some(PermissionPosture::Allow)
    );
    reporter.sync(
        HerdrAgentState::Idle,
        &state_none.dir,
        Some(&state_none.dir),
        &state_none.tab,
        state_none.herdr_permission(),
        None,
        None,
    );

    // Case B: started with `app.permission = Some(Ask)`, then toggled to Allow.
    let app_ask = App {
        permission: Some(PermissionPosture::Ask),
        ..app_none
    };
    let mut state_ask = TuiState::new(
        &app_ask,
        &engine,
        Some("orchestrator".to_string()),
        Some("morpheus".to_string()),
        None,
        None,
    )
    .unwrap();
    assert_eq!(state_ask.herdr_permission(), Some(PermissionPosture::Ask));
    reporter.sync(
        HerdrAgentState::Idle,
        &state_ask.dir,
        Some(&state_ask.dir),
        &state_ask.tab,
        state_ask.herdr_permission(),
        None,
        None,
    );
    state_ask.set_permission(PermissionPosture::Allow);
    assert_eq!(state_ask.herdr_permission(), Some(PermissionPosture::Allow));
    reporter.sync(
        HerdrAgentState::Idle,
        &state_ask.dir,
        Some(&state_ask.dir),
        &state_ask.tab,
        state_ask.herdr_permission(),
        None,
        None,
    );

    server.join().expect("server join");
    let msgs: Vec<serde_json::Value> = (0..5).map(|_| rx.recv().expect("report")).collect();
    assert_eq!(
        msgs[0]["params"]["resume_argv"],
        serde_json::json!(["morpheus", "--tab", "main"])
    );
    assert_eq!(
        msgs[1]["params"]["resume_argv"],
        serde_json::json!(["morpheus", "--tab", "main", "--permission", "ask"])
    );
    assert_eq!(
        msgs[2]["params"]["resume_argv"],
        serde_json::json!(["morpheus", "--tab", "main", "--permission", "allow"])
    );
    assert_eq!(
        msgs[3]["params"]["resume_argv"],
        serde_json::json!(["morpheus", "--tab", "main", "--permission", "ask"])
    );
    assert_eq!(
        msgs[4]["params"]["resume_argv"],
        serde_json::json!(["morpheus", "--tab", "main", "--permission", "allow"])
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn persist_prefs_one_shot_permission_avoids_sticky_clobber_and_preserves_fifo_order() {
    // Unit-check the pure merge helper.
    assert_eq!(
        resolve_persisted_permission(PermissionPosture::Ask, false, Some("allow".into())),
        Some("allow".into())
    );
    assert_eq!(
        resolve_persisted_permission(PermissionPosture::Ask, false, None),
        Some("ask".into())
    );
    assert_eq!(
        resolve_persisted_permission(PermissionPosture::Ask, false, Some("   ".into())),
        Some("ask".into())
    );
    assert_eq!(
        resolve_persisted_permission(PermissionPosture::Ask, true, Some("allow".into())),
        Some("ask".into())
    );
    assert_eq!(
        resolve_persisted_permission(PermissionPosture::Allow, true, Some("ask".into())),
        Some("allow".into())
    );

    let dir = std::env::temp_dir().join(format!(
        "morpheus-prefs-perm-{}-{}",
        std::process::id(),
        new_req_id()
    ));
    let path = dir.join("prefs.json");
    let pid = std::process::id();

    // (a) Pane A explicitly writes "ask", Pane B later writes "allow", then
    // Pane A performs a routine save (`write_permission = false`) with its
    // in-memory "ask". Disk must keep "allow" (no sticky clobber) while
    // still persisting Pane A's other preference updates.
    persist_prefs_to_path(
        &path,
        TuiPrefs {
            permission: Some("ask".into()),
            theme: Some("pane-a-initial".into()),
            ..TuiPrefs::default()
        },
        true,
        pid,
    );
    persist_prefs_to_path(
        &path,
        TuiPrefs {
            permission: Some("allow".into()),
            theme: Some("pane-b".into()),
            ..TuiPrefs::default()
        },
        true,
        pid,
    );
    persist_prefs_to_path(
        &path,
        TuiPrefs {
            permission: Some("ask".into()),
            theme: Some("pane-a-routine".into()),
            ..TuiPrefs::default()
        },
        false,
        pid,
    );
    let after_routine: TuiPrefs =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("read prefs"))
            .expect("parse prefs");
    assert_eq!(
        after_routine.permission.as_deref(),
        Some("allow"),
        "routine save from Pane A must not clobber Pane B's later allow"
    );
    assert_eq!(after_routine.theme.as_deref(), Some("pane-a-routine"));

    // (b) Queuing an explicit `write_permission = true` ("allow") immediately
    // followed by a routine `write_permission = false` carrying stale "ask"
    // through `persist_sender()` + `flush_persist_queue()` must preserve
    // "allow" on disk via strict FIFO ordering on the background thread.
    let fifo_path = dir.join("prefs-fifo.json");
    persist_prefs_to_path(
        &fifo_path,
        TuiPrefs {
            permission: Some("ask".into()),
            ..TuiPrefs::default()
        },
        true,
        pid,
    );
    let _ = persist_sender().send(PersistTask::SavePrefs {
        path: fifo_path.clone(),
        prefs: Box::new(TuiPrefs {
            permission: Some("allow".into()),
            theme: Some("explicit-allow".into()),
            ..TuiPrefs::default()
        }),
        write_permission: true,
    });
    let _ = persist_sender().send(PersistTask::SavePrefs {
        path: fifo_path.clone(),
        prefs: Box::new(TuiPrefs {
            permission: Some("ask".into()),
            theme: Some("followup-routine".into()),
            ..TuiPrefs::default()
        }),
        write_permission: false,
    });
    flush_persist_queue();
    let after_fifo: TuiPrefs =
        serde_json::from_str(&std::fs::read_to_string(&fifo_path).expect("read fifo prefs"))
            .expect("parse fifo prefs");
    assert_eq!(
        after_fifo.permission.as_deref(),
        Some("allow"),
        "FIFO routine save must read the just-flushed allow from disk"
    );
    assert_eq!(after_fifo.theme.as_deref(), Some("followup-routine"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_load_toolbox_error_falls_back_to_fresh_session_with_sealed_handoff() {
    let dir = std::env::temp_dir().join(format!(
        "morpheus-tui-session-load-toolbox-fallback-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let workspace = dir.join("ws");
    let state_dir = dir.join("state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    let _ = morpheus_runtime::MorpheusEngine::open_with_profile(
        &workspace, &state_dir, "default", "testhost", "main",
    )
    .unwrap();

    let log_path = dir.join("acp_wire.jsonl");
    let script = dir.join("fake_agy_session_load.py");
    std::fs::write(
        &script,
        format!(
            r#"import json, sys
log = open({log:?}, "a", encoding="utf-8")
loaded_sids = set()
counter = 0
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    log.write(json.dumps(req) + "\n")
    log.flush()
    m = req.get("method")
    rid = req.get("id")
    if m == "initialize":
        resp = {{"jsonrpc":"2.0","id":rid,"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":True}}}}}}
    elif m == "session/load":
        sid = req["params"]["sessionId"]
        loaded_sids.add(sid)
        resp = {{"jsonrpc":"2.0","id":rid,"result":{{"sessionId":sid}}}}
    elif m == "session/new":
        counter += 1
        sid = f"ses_fresh_{{counter}}"
        resp = {{"jsonrpc":"2.0","id":rid,"result":{{"sessionId":sid}}}}
    elif m == "session/set_model":
        resp = {{"jsonrpc":"2.0","id":rid,"result":{{}}}}
    elif m == "session/prompt":
        sid = req["params"]["sessionId"]
        prompt_text = " ".join(b.get("text","") for b in req["params"].get("prompt", []) if isinstance(b, dict))
        if sid in loaded_sids:
            msg = '⚠ agent executor error: building toolbox: tool "mcp_google-workspace_chat_sendDm" advertises an invalid parameter schema: perl lookahead (?!'
        else:
            msg = f"FRESH-OK:{{prompt_text}}"
        sys.stdout.write(json.dumps({{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":sid,"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":msg}}}}}}}}) + "\n")
        sys.stdout.flush()
        resp = {{"jsonrpc":"2.0","id":rid,"result":{{"stopReason":"end_turn"}}}}
    else:
        resp = {{"jsonrpc":"2.0","id":rid,"result":{{}}}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
            log = log_path.to_string_lossy()
        ),
    )
    .unwrap();

    let (session, outcome) = AcpSession::spawn_resuming(
        "python3",
        &[script.to_string_lossy().into_owned()],
        &workspace,
        "ses_loaded_99",
    )
    .unwrap();
    assert_eq!(outcome, AcpResume::Loaded);
    assert!(session.was_loaded_via_session_load());

    let warm_acp = Arc::new(Mutex::new(Some(WarmAcp {
        harness: "agy".to_string(),
        model: "gemini-4-neon-medium".to_string(),
        needs_model: false,
        has_history: true,
        effort: None,
        permission: PermissionPosture::Ask,
        auth_epoch: 0,
        session,
        last_thread_total: TokenTotals::default(),
    })));
    let warm_acp_gen = Arc::new(AtomicU64::new(1));
    let warm_codex = Arc::new(Mutex::new(None));
    let active_cancel = Arc::new(Mutex::new(None));
    let steer_mailbox = Arc::new(Mutex::new(Vec::new()));
    let cli_session = Arc::new(Mutex::new(None));
    let turn = TurnToken::new(1);
    let (tx, _rx) = mpsc::channel();

    let sealed_prompt =
        "[MORPHEUS HANDOFF PACKET sha256:deadbeef]\nPrior context preserved.\n\nContinue the task.";
    let result = execute_worker(
        &workspace,
        &state_dir,
        "default",
        "testhost",
        "main",
        "implementer",
        "agy",
        "gemini-4-neon-medium",
        ModelTier::Frontier,
        None,
        None,
        None,
        None,
        None,
        PermissionPosture::Ask,
        false,
        SandboxMode::Off,
        None,
        false,
        false,
        None,
        false,
        DispatchConfig::default(),
        sealed_prompt,
        Vec::new(),
        Vec::new(),
        &[],
        true,
        Arc::clone(&warm_acp),
        warm_acp_gen,
        warm_codex,
        active_cancel,
        steer_mailbox,
        cli_session,
        None,
        turn,
        tx,
    );

    match result {
        WorkerResult::Assistant {
            acp_session_id,
            text,
            footer,
            ..
        } => {
            assert_eq!(acp_session_id.as_deref(), Some("ses_fresh_1"));
            assert!(
                footer.contains("session/load->fresh"),
                "expected fallback marker in footer: {footer}"
            );
            assert!(
                text.contains("FRESH-OK:") && text.contains("MORPHEUS HANDOFF PACKET"),
                "fresh session must receive the armed sealed handoff: {text}"
            );
        }
        WorkerResult::Error(err) => {
            panic!("expected WorkerResult::Assistant after fallback, got Error({err})")
        }
        _ => panic!("expected WorkerResult::Assistant after fallback"),
    }

    let wire_reqs: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let fresh_new = wire_reqs
        .iter()
        .find(|v| v["method"] == "session/new")
        .expect("must send fresh session/new");
    assert_eq!(
        fresh_new["params"]["mcpServers"],
        serde_json::json!([]),
        "fallback session/new must send mcpServers: []"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_load_toolbox_fallback_resets_partial_streamed_state() {
    let dir = std::env::temp_dir().join(format!(
        "morpheus-tui-session-load-reset-stream-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let workspace = dir.join("workspace");
    let state_dir = dir.join("state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();
    let engine = morpheus_runtime::MorpheusEngine::open_with_profile(
        &workspace, &state_dir, "default", "testhost", "main",
    )
    .unwrap();

    let script = dir.join("fake_acp_partial_then_fail.py");
    std::fs::write(
        &script,
        r#"import json, sys
loaded_sids = set()
counter = 0
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    m = req.get("method")
    rid = req.get("id")
    if m == "initialize":
        resp = {"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":True}}}
    elif m == "session/load":
        sid = req["params"]["sessionId"]
        loaded_sids.add(sid)
        resp = {"jsonrpc":"2.0","id":rid,"result":{"sessionId":sid}}
    elif m == "session/new":
        counter += 1
        sid = f"ses_fresh_{counter}"
        resp = {"jsonrpc":"2.0","id":rid,"result":{"sessionId":sid}}
    elif m == "session/prompt":
        sid = req["params"]["sessionId"]
        if sid in loaded_sids:
            # Emit partial thought, tool call, and text BEFORE the toolbox error.
            for upd in [
                {"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"STALE-THOUGHT"}},
                {"sessionUpdate":"tool_call","toolCallId":"tc1","title":"stale tool","name":"stale_tool"},
                {"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"STALE-TEXT "}},
                {"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":'⚠ agent executor error: building toolbox: tool "mcp_google-workspace_chat_sendDm" advertises an invalid parameter schema: perl lookahead (?!'}},
            ]:
                sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":upd}}) + "\n")
                sys.stdout.flush()
        else:
            sys.stdout.write(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"CLEAN-RETRY-REPLY"}}}}) + "\n")
            sys.stdout.flush()
        resp = {"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}}
    else:
        resp = {"jsonrpc":"2.0","id":rid,"result":{}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();

    let (session, outcome) = AcpSession::spawn_resuming(
        "python3",
        &[script.to_string_lossy().into_owned()],
        &workspace,
        "ses_loaded_1",
    )
    .unwrap();
    assert_eq!(outcome, AcpResume::Loaded);

    let warm_acp = Arc::new(Mutex::new(Some(WarmAcp {
        harness: "agy".to_string(),
        model: "gemini-4-neon-medium".to_string(),
        needs_model: false,
        has_history: true,
        effort: None,
        permission: PermissionPosture::Ask,
        auth_epoch: 0,
        session,
        last_thread_total: TokenTotals::default(),
    })));
    let warm_acp_gen = Arc::new(AtomicU64::new(1));
    let warm_codex = Arc::new(Mutex::new(None));
    let active_cancel = Arc::new(Mutex::new(None));
    let steer_mailbox = Arc::new(Mutex::new(Vec::new()));
    let cli_session = Arc::new(Mutex::new(None));
    let turn = TurnToken::new(1);
    let (tx, rx) = mpsc::channel();

    let result = execute_worker(
        &workspace,
        &state_dir,
        "default",
        "testhost",
        "main",
        "implementer",
        "agy",
        "gemini-4-neon-medium",
        ModelTier::Frontier,
        None,
        None,
        None,
        None,
        None,
        PermissionPosture::Ask,
        false,
        SandboxMode::Off,
        None,
        false,
        false,
        None,
        false,
        DispatchConfig::default(),
        "[MORPHEUS HANDOFF PACKET sha256:deadbeef]\nContinue.",
        Vec::new(),
        Vec::new(),
        &[],
        true,
        Arc::clone(&warm_acp),
        warm_acp_gen,
        warm_codex,
        active_cancel,
        steer_mailbox,
        cli_session,
        None,
        turn,
        tx.clone(),
    );

    // Feed all streamed messages plus Finished(result) into TuiState and verify
    // stale thought/tool/text from Attempt 1 were cleared by WorkerMsg::ResetStream.
    tx.send(WorkerMsg::Finished(Box::new(result))).unwrap();
    let app = App {
        dir: workspace.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let mut state = TuiState::new(
        &app,
        &engine,
        Some("implementer".into()),
        Some("agy".into()),
        None,
        None,
    )
    .unwrap();
    state.worker_rx = Some(rx);
    assert!(state.poll_worker());

    assert!(state.live_text.is_empty());
    assert!(state.live_thought.is_empty());
    assert!(state.turn_thought.is_empty());
    assert!(state.live_tools.is_empty());

    let assistant = state
        .entries
        .iter()
        .rev()
        .find_map(|e| match e {
            EntryKind::Assistant {
                text,
                thought,
                tools,
                ..
            } => Some((text.as_str(), thought.as_deref(), tools.as_slice())),
            _ => None,
        })
        .expect("expected committed assistant entry");
    assert_eq!(assistant.0, "CLEAN-RETRY-REPLY");
    assert!(!assistant.0.contains("STALE-TEXT"));
    assert!(
        assistant.1.is_none_or(|t| !t.contains("STALE-THOUGHT")),
        "stale thought leaked into retried assistant entry: {:?}",
        assistant.1
    );
    assert!(
        assistant.2.iter().all(|t| t.tool != "stale_tool"),
        "stale tool leaked into retried assistant entry: {:?}",
        assistant.2
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn incremental_delegation_preserves_action_counter_and_yolo_cues() {
    let dir = std::env::temp_dir().join(format!(
        "morpheus-tui-incremental-status-and-yolo-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let workspace = dir.join("workspace");
    let state_dir = dir.join("state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();

    let app = App {
        dir: workspace.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = morpheus_runtime::MorpheusEngine::open_with_profile(
        &workspace, &state_dir, "default", "testhost", "main",
    )
    .unwrap();
    let mut state = TuiState::new(
        &app,
        &engine,
        Some("orchestrator".into()),
        Some("agy".into()),
        None,
        None,
    )
    .unwrap();
    state.plan_mode = PlanMode::AwaitingPlan;
    state.decisions.active = true;
    let PlanParse::Found(mut first_action) = decision::parse(
        r#"{"action":"delegate","role":"implementer","task":"implement step one"}"#,
    ) else {
        panic!("expected valid action");
    };
    state.decisions.started(&mut first_action);
    assert_eq!(state.decisions.count(), 1);

    // Supervisor-turn WorkerMsg::Status and TextChunk updates must preserve
    // the active `action #1` counter and Ctrl+C / Alt+A intervention cues.
    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    tx.send(WorkerMsg::Status("checkpointing…".into())).unwrap();
    assert!(state.poll_worker());
    let s1 = state.live_status.as_deref().unwrap_or("");
    assert!(
        s1.contains("action #1")
            && s1.contains("checkpointing…")
            && s1.contains("Ctrl+C stop")
            && s1.contains("Alt+A monitor/steer"),
        "status lost incremental action cues: {s1}"
    );

    tx.send(WorkerMsg::TextChunk("deciding next".into()))
        .unwrap();
    assert!(state.poll_worker());
    let s2 = state.live_status.as_deref().unwrap_or("");
    assert!(
        s2.contains("action #1")
            && s2.contains("streaming")
            && s2.contains("Ctrl+C stop")
            && s2.contains("Alt+A monitor/steer"),
        "streaming status lost incremental action cues: {s2}"
    );

    // Under --yolo (PermissionPosture::Allow), auto-approving an incremental
    // delegation must include `action #N` and `Ctrl+C stop · Alt+A monitor/steer`.
    state.set_permission(PermissionPosture::Allow);
    let PlanParse::Found(second_action) = decision::parse(
        r#"{"action":"delegate","role":"implementer","task":"implement step two"}"#,
    ) else {
        panic!("expected valid second action");
    };
    let _ = state.propose_plan(second_action);
    let yolo_sys = state
        .entries
        .iter()
        .rev()
        .find_map(|e| match e {
            EntryKind::System { title, body, .. } if title.contains("yolo") => {
                Some((title.as_str(), body.as_str()))
            }
            _ => None,
        })
        .expect("expected yolo system entry");
    assert!(
        yolo_sys.0.contains("action #2"),
        "yolo incremental title must show action #2: {}",
        yolo_sys.0
    );
    assert!(
        yolo_sys.1.contains("Ctrl+C stop") && yolo_sys.1.contains("Alt+A monitor/steer"),
        "yolo incremental body must show intervention cues: {}",
        yolo_sys.1
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn worker_reset_stream_invalidates_live_markdown_cache_for_multibyte_utf8() {
    let dir = std::env::temp_dir().join(format!(
        "morpheus-tui-reset-stream-utf8-cache-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let workspace = dir.join("workspace");
    let state_dir = dir.join("state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();

    let app = App {
        dir: workspace.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = morpheus_runtime::MorpheusEngine::open_with_profile(
        &workspace, &state_dir, "default", "testhost", "main",
    )
    .unwrap();
    let mut state = TuiState::new(
        &app,
        &engine,
        Some("free".into()),
        Some("agy".into()),
        None,
        None,
    )
    .unwrap();
    let palette = TuiPalette::morpheus();

    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);

    // Attempt 1: stream a completed line + tail + thought + tool, then render
    // so `cached_live_bytes` advances to 6 ("alpha\n".len()).
    tx.send(WorkerMsg::ThoughtChunk("attempt-1 thought".into()))
        .unwrap();
    tx.send(WorkerMsg::ToolStart {
        call_id: None,
        tool: "attempt1_tool".into(),
        summary: "stale".into(),
    })
    .unwrap();
    tx.send(WorkerMsg::TextChunk("alpha\nbeta".into())).unwrap();
    assert!(state.poll_worker());
    update_live_markdown_cache(&mut state, 80, &palette);
    assert_eq!(state.cached_live_bytes, 6);
    assert!(!state.cached_live_complete_lines.is_empty());
    assert!(state.live_steps > 0);

    // ResetStream must invalidate the incremental live Markdown cache and
    // reset live_steps, thought, and tools.
    tx.send(WorkerMsg::ResetStream).unwrap();
    assert!(state.poll_worker());
    assert_eq!(state.cached_live_bytes, 0);
    assert!(state.cached_live_complete_lines.is_empty());
    assert!(state.cached_live_tail_lines.is_empty());
    assert_eq!(state.cached_live_width, 0);
    assert_eq!(state.live_steps, 0);
    assert!(state.live_tools.is_empty());
    assert!(state.turn_thought.is_empty());

    // Attempt 2: stream multi-byte UTF-8 text where byte offset 6 falls in the
    // middle of a 4-byte emoji (bytes 4..8). Rendering must not panic and must
    // not glue Attempt 1's cached lines onto Attempt 2.
    tx.send(WorkerMsg::TextChunk("🎉🎉🎉\nsecond attempt".into()))
        .unwrap();
    assert!(state.poll_worker());
    update_live_markdown_cache(&mut state, 80, &palette);

    let complete_text: String = state
        .cached_live_complete_lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    let tail_text: String = state
        .cached_live_tail_lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        complete_text.contains("🎉🎉🎉"),
        "expected attempt 2 complete line, got: {complete_text:?}"
    );
    assert!(
        !complete_text.contains("alpha"),
        "attempt 1 cached line leaked into attempt 2: {complete_text:?}"
    );
    assert!(
        tail_text.contains("second attempt"),
        "expected attempt 2 tail line, got: {tail_text:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn incremental_delegation_clears_decisions_and_gates_status_across_exits() {
    let dir = std::env::temp_dir().join(format!(
        "morpheus-tui-decisions-lifecycle-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let workspace = dir.join("workspace");
    let state_dir = dir.join("state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&state_dir).unwrap();

    let app = App {
        dir: workspace.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = morpheus_runtime::MorpheusEngine::open_with_profile(
        &workspace, &state_dir, "default", "testhost", "main",
    )
    .unwrap();
    let mut state = TuiState::new(
        &app,
        &engine,
        Some("orchestrator".into()),
        Some("agy".into()),
        None,
        None,
    )
    .unwrap();

    let arm = |s: &mut TuiState| {
        s.role = "orchestrator".into();
        s.harness = "agy".into();
        s.active_turn_is_review = false;
        s.plan_mode = PlanMode::AwaitingPlan;
        s.decisions = Default::default();
        s.decisions.active = true;
        let PlanParse::Found(mut action) =
            decision::parse(r#"{"action":"delegate","role":"implementer","task":"run step"}"#)
        else {
            panic!("expected valid action");
        };
        s.decisions.started(&mut action);
        assert!(s.decisions.active);
        assert_eq!(s.decisions.count(), 1);
    };

    let assert_undecorated_status = |s: &mut TuiState, label: &str| {
        let (tx, rx) = mpsc::channel();
        s.worker_rx = Some(rx);
        tx.send(WorkerMsg::Status("working".into())).unwrap();
        assert!(s.poll_worker());
        let status = s.live_status.as_deref().unwrap_or("");
        assert!(
            !status.contains("action #") && !status.contains("Ctrl+C stop"),
            "{label}: stale delegation prefix leaked onto status: {status:?}"
        );
        s.worker_rx = None;
    };

    // 1. Ctrl+C / cancel_active_turn clears decisions and prevents leakage.
    arm(&mut state);
    state.cancel_active_turn(false, "cancelled");
    assert!(!state.decisions.active && state.decisions.count() == 0);
    assert_eq!(state.plan_mode, PlanMode::Off);
    assert_undecorated_status(&mut state, "after cancel_active_turn");

    // 2. PlanDone (cancelled) clears decisions.
    arm(&mut state);
    let PlanParse::Found(plan) =
        decision::parse(r#"{"action":"delegate","role":"implementer","task":"run step"}"#)
    else {
        panic!("expected valid action");
    };
    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    state.plan_cancel_requested = true;
    tx.send(WorkerMsg::PlanDone(Box::new(PlanCompletion {
        outcome: PlanOutcome {
            goal: plan.goal.clone(),
            steps: Vec::new(),
            rounds: 0,
            repairs: 0,
            verdict: None,
            stopped: Some("cancelled".into()),
        },
        plan,
        result_block: String::new(),
    })))
    .unwrap();
    assert!(state.poll_worker());
    assert!(!state.decisions.active && state.decisions.count() == 0);
    assert_undecorated_status(&mut state, "after PlanDone cancelled");

    // 3. PlanBlocked clears decisions.
    arm(&mut state);
    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    tx.send(WorkerMsg::PlanBlocked("missing worker".into()))
        .unwrap();
    assert!(state.poll_worker());
    assert!(!state.decisions.active && state.decisions.count() == 0);
    assert_undecorated_status(&mut state, "after PlanBlocked");

    // 4. WorkerResult::Error clears decisions.
    arm(&mut state);
    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    tx.send(WorkerMsg::Finished(Box::new(WorkerResult::Error(
        "backend error".into(),
    ))))
    .unwrap();
    assert!(state.poll_worker());
    assert!(!state.decisions.active && state.decisions.count() == 0);
    assert_undecorated_status(&mut state, "after WorkerResult::Error");

    // 5. /clear clears decisions.
    arm(&mut state);
    state.handle_slash("clear");
    assert!(!state.decisions.active && state.decisions.count() == 0);
    assert_undecorated_status(&mut state, "after /clear");

    // 6. Session reset (/new / resume / workspace switch) clears decisions.
    arm(&mut state);
    state.reset_pending_session_context();
    assert!(!state.decisions.active && state.decisions.count() == 0);
    assert_undecorated_status(&mut state, "after reset_pending_session_context");

    // 7. Switching role away from external-orchestrator mode clears decisions.
    arm(&mut state);
    state.cycle_role();
    assert!(!state.decisions.active && state.decisions.count() == 0);
    assert_undecorated_status(&mut state, "after cycle_role");

    // 8. Gating: /review and non-delegation modes never decorate status even if
    //    `decisions.active` were somehow set.
    arm(&mut state);
    state.active_turn_is_review = true;
    assert_undecorated_status(&mut state, "during /review");
    state.active_turn_is_review = false;
    state.plan_mode = PlanMode::Off;
    assert_undecorated_status(&mut state, "with PlanMode::Off");
    state.plan_mode = PlanMode::AwaitingPlan;
    state.harness = "morpheus".into();
    assert_undecorated_status(&mut state, "with built-in morpheus harness");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn distill_session_topic_priority_and_nudge_skipping() {
    let dir = std::env::temp_dir().join(format!("morpheus-focus-topic-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let state_dir = dir.join("state");
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open_with_state_dir(&dir, &state_dir, "testhost", "main").unwrap();
    let mut state = TuiState::new(&app, &engine, None, None, None, None).unwrap();

    // Empty welcome screen -> no topic.
    assert_eq!(distill_session_topic(&state), None);

    // Fallback to resumed_meta / tab_triage.preview when no user entries exist.
    state.resumed_meta = Some(ResumedSessionMeta {
        session_label: "Resumed OAuth investigation".into(),
        turns: 2,
        tools: 1,
        source_bytes: 1024,
        mode_label: "native".into(),
        wire_payload_chars: 100,
        is_native: true,
        delivered: true,
    });
    assert_eq!(
        distill_session_topic(&state).as_deref(),
        Some("Resumed OAuth investigation")
    );
    state.tab_triage.preview = "Triage preview summary".into();
    assert_eq!(
        distill_session_topic(&state).as_deref(),
        Some("Triage preview summary")
    );

    // Substantive user prompt wins over fallback and strips boilerplate prefixes.
    state.push_entry(EntryKind::User {
        text: "Hey, can you please fix the OAuth PKCE redirect bug?".into(),
        expanded: None,
    });
    assert_eq!(
        distill_session_topic(&state).as_deref(),
        Some("fix the OAuth PKCE redirect bug?")
    );

    // Short follow-up nudges preserve the earlier substantive task.
    for nudge in [
        "continue",
        "ok fix em",
        "yes",
        "/status",
        "[image #1 · 640x480]",
    ] {
        state.push_entry(EntryKind::User {
            text: nudge.into(),
            expanded: None,
        });
        assert_eq!(
            distill_session_topic(&state).as_deref(),
            Some("fix the OAuth PKCE redirect bug?"),
            "nudge {nudge:?} should preserve substantive topic"
        );
    }

    // A genuinely new substantive request updates the topic cleanly.
    state.push_entry(EntryKind::User {
        text: "[pasted text #1 · 12 lines]\nLet's add multi-byte UTF-8 tests for 日本語 parser"
            .into(),
        expanded: None,
    });
    assert_eq!(
        distill_session_topic(&state).as_deref(),
        Some("add multi-byte UTF-8 tests for 日本語 parser")
    );

    // Priority 3: pending_plan goal beats user prompt.
    let plan = morpheus_runtime::TeamPlan {
        goal: "Ship pinned session focus bar".into(),
        steps: vec![morpheus_runtime::PlanStep {
            id: "s1".into(),
            role: "implementer".into(),
            task: "implement".into(),
            depends_on: Vec::new(),
            timeout_ms: None,
            read_only: false,
            repair: false,
            repairs: None,
        }],
        max_rounds: 1,
        max_parallel: 2,
        isolated_worktrees: false,
    };
    state.pending_plan = Some(PendingPlan {
        plan,
        entry_index: 0,
    });
    assert_eq!(
        distill_session_topic(&state).as_deref(),
        Some("Ship pinned session focus bar")
    );

    // Priority 2: /goal beats plan goal.
    state.goal_mode = Some("Verify all focus bar tests pass".into());
    assert_eq!(
        distill_session_topic(&state).as_deref(),
        Some("Verify all focus bar tests pass")
    );

    // Priority 1: explicit /name beats /goal.
    state.tab = "focus-bar-ui".into();
    assert_eq!(
        distill_session_topic(&state).as_deref(),
        Some("focus-bar-ui")
    );

    // Auto-generated tab names do NOT count as explicit.
    state.tab = "tab-1a2b3".into();
    assert_eq!(
        distill_session_topic(&state).as_deref(),
        Some("Verify all focus bar tests pass")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn derive_live_activity_covers_blocked_busy_delegating_and_idle_states() {
    let dir = std::env::temp_dir().join(format!("morpheus-focus-act-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let state_dir = dir.join("state");
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open_with_state_dir(&dir, &state_dir, "testhost", "main").unwrap();
    let mut state = TuiState::new(&app, &engine, None, None, None, None).unwrap();

    // Idle active -> quiet.
    let act = derive_live_activity(&state);
    assert_eq!(act.kind, focus_bar::FocusStatusKind::Active);
    assert_eq!(act.semantic, None);

    // Settled / Snoozed.
    state.tab_triage.mark_settled("done", false);
    let act = derive_live_activity(&state);
    assert_eq!(act.kind, focus_bar::FocusStatusKind::Settled);
    assert_eq!(act.semantic.as_deref(), Some("settled"));

    state.tab_triage.mark_snoozed(Some("waiting on CI".into()));
    let act = derive_live_activity(&state);
    assert_eq!(act.kind, focus_bar::FocusStatusKind::Snoozed);
    assert_eq!(act.semantic.as_deref(), Some("snoozed · waiting on CI"));

    // Busy with live_status (strips shortcut suffix) + elapsed seconds only in display.
    let (_tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    state.busy_since = Some(Instant::now() - Duration::from_secs(12));
    state.live_status =
        Some("implementer: editing focus_bar.rs · Ctrl+C stop · Alt+A monitor/steer".into());
    let act = derive_live_activity(&state);
    assert_eq!(act.kind, focus_bar::FocusStatusKind::Busy);
    assert_eq!(
        act.semantic.as_deref(),
        Some("implementer: editing focus_bar.rs")
    );
    assert!(
        !act.semantic.as_deref().unwrap().contains("12s"),
        "semantic activity must not contain ticking seconds"
    );
    assert!(
        act.display.as_deref().unwrap().contains("12s"),
        "display activity should include compact elapsed seconds: {:?}",
        act.display
    );

    // Busy with running tool pill in live_tools beats live_status.
    state.live_tools.push(ToolPill {
        call_id: None,
        tool: "edit".into(),
        summary: "morpheus-cli/src/tui/mod.rs".into(),
        elided: None,
        is_error: false,
        running: true,
        started_at: Some(Instant::now()),
        duration_ms: None,
    });
    let act = derive_live_activity(&state);
    assert_eq!(
        act.semantic.as_deref(),
        Some("edit morpheus-cli/src/tui/mod.rs")
    );

    // Busy with running sub-agent + incremental delegation prefix beats live_tools.
    state.role = "orchestrator".into();
    state.harness = "agy".into();
    state.plan_mode = PlanMode::AwaitingPlan;
    state.decisions.active = true;
    let PlanParse::Found(mut action) =
        decision::parse(r#"{"action":"delegate","role":"implementer","task":"patch"}"#)
    else {
        panic!("expected valid action");
    };
    state.decisions.started(&mut action);
    let mut agent = AgentView::new("s1", "implementer", "patch");
    agent.state = AgentRunState::Running {
        started: Instant::now(),
    };
    agent.tools.push(AgentTool {
        tool: "bash".into(),
        summary: "cargo test".into(),
        is_error: false,
        running: true,
        started_at: Some(Instant::now()),
        duration_ms: None,
    });
    state.agents_pane.agents.push(agent);
    let act = derive_live_activity(&state);
    assert_eq!(
        act.semantic.as_deref(),
        Some("action #1 · implementer: bash cargo test")
    );

    // Blocked states beat busy states.
    state.pending_plan = Some(PendingPlan {
        plan: morpheus_runtime::TeamPlan {
            goal: "Ship it".into(),
            steps: vec![
                morpheus_runtime::PlanStep {
                    id: "s1".into(),
                    role: "implementer".into(),
                    task: "code".into(),
                    depends_on: Vec::new(),
                    timeout_ms: None,
                    read_only: false,
                    repair: false,
                    repairs: None,
                },
                morpheus_runtime::PlanStep {
                    id: "s2".into(),
                    role: "reviewer".into(),
                    task: "review".into(),
                    depends_on: vec!["s1".into()],
                    timeout_ms: None,
                    read_only: true,
                    repair: false,
                    repairs: None,
                },
            ],
            max_rounds: 1,
            max_parallel: 2,
            isolated_worktrees: false,
        },
        entry_index: 0,
    });
    let act = derive_live_activity(&state);
    assert_eq!(act.kind, focus_bar::FocusStatusKind::Blocked);
    assert_eq!(act.semantic.as_deref(), Some("review plan (2 steps)"));

    state.ask_user_modal = Some(AskUserModal {
        request: morpheus_runtime::AskUserRequest {
            questions: Vec::new(),
        },
        active_q: 0,
        cursors: Vec::new(),
        checked: Vec::new(),
        custom_text: Vec::new(),
        editing_other: false,
        reply: None,
    });
    let act = derive_live_activity(&state);
    assert_eq!(act.kind, focus_bar::FocusStatusKind::Blocked);
    assert_eq!(act.semantic.as_deref(), Some("waiting for answer"));

    state.approval_modal = Some(ApprovalModal {
        request: morpheus_runtime::acp::AcpPermissionRequest {
            title: "Run git push".into(),
            tool_name: Some("bash".into()),
            tool_kind: None,
            options: Vec::new(),
        },
        selected: 0,
        reply: None,
    });
    let act = derive_live_activity(&state);
    assert_eq!(act.kind, focus_bar::FocusStatusKind::Blocked);
    assert_eq!(act.semantic.as_deref(), Some("approve bash"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_focus_bar_render_scroll_widths_click_and_sync() {
    let dir = std::env::temp_dir().join(format!("morpheus-focus-render-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let state_dir = dir.join("state");
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open_with_state_dir(&dir, &state_dir, "testhost", "main").unwrap();
    let mut state = TuiState::new(&app, &engine, None, None, None, None).unwrap();
    state.git_head_fast = Some(morpheus_runtime::GitHeadFast {
        branch: "feat/focus-bar".into(),
        is_linked_worktree: false,
    });

    use ratatui::backend::TestBackend;
    let row0_text = |term: &Terminal<TestBackend>| -> String {
        let buf = term.backend().buffer();
        (0..buf.area.width)
            .map(|x| buf[(x, 0)].symbol())
            .collect::<String>()
    };

    // 1. Hidden on empty welcome screen.
    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    term.draw(|f| draw(f, &mut state)).unwrap();
    assert!(
        state.hit_map.session_focus_bar.is_none(),
        "focus bar must be hidden on empty welcome screen"
    );
    assert_eq!(herdr_focus_message(&state), None);
    assert_eq!(derive_terminal_title(&state), None);

    // 2. Active session shows pinned bar at row 0 and syncs Herdr/OSC 2/Inbox.
    state.push_entry(EntryKind::User {
        text: "Please implement the pinned session focus bar".into(),
        expanded: None,
    });
    for i in 0..30 {
        state.push_entry(EntryKind::Assistant {
            harness: "morpheus".into(),
            text: format!("Step {i} details for scroll coverage."),
            tools: Vec::new(),
            footer: String::new(),
            thought: None,
        });
    }
    state.tab_triage.mark_settled("done", false);

    // Wide render (140 cols): shows topic, settled status, and repo/branch label.
    let mut wide = Terminal::new(TestBackend::new(140, 30)).unwrap();
    wide.draw(|f| draw(f, &mut state)).unwrap();
    let focus_rect = state
        .hit_map
        .session_focus_bar
        .expect("focus bar should be rendered at row 0");
    assert_eq!(focus_rect.y, 0);
    assert_eq!(focus_rect.height, 1);
    assert!(state.transcript_rect.unwrap().y >= 1);
    let r0_wide = row0_text(&wide);
    assert!(
        r0_wide.contains("implement the pinned session focus bar"),
        "{r0_wide:?}"
    );
    assert!(r0_wide.contains("settled"), "{r0_wide:?}");
    assert!(r0_wide.contains("feat/focus-bar"), "{r0_wide:?}");

    // Remains pinned at row 0 when scrolled.
    state.auto_scroll = false;
    state.scroll = 15;
    wide.draw(|f| draw(f, &mut state)).unwrap();
    let r0_scrolled = row0_text(&wide);
    assert!(
        r0_scrolled.contains("implement the pinned session focus bar"),
        "focus bar must remain pinned when scrolled: {r0_scrolled:?}"
    );

    // Narrow render (50 cols): drops repo label so topic + activity win width without panic.
    let mut narrow = Terminal::new(TestBackend::new(50, 24)).unwrap();
    narrow.draw(|f| draw(f, &mut state)).unwrap();
    let r0_narrow = row0_text(&narrow);
    assert!(!r0_narrow.contains("feat/focus-bar"), "{r0_narrow:?}");
    assert!(r0_narrow.contains("implement"), "{r0_narrow:?}");

    // Herdr, OSC 2 title, and Attention Inbox all agree on the distilled topic.
    assert_eq!(
        herdr_focus_message(&state).as_deref(),
        Some("implement the pinned session focus bar")
    );
    let title = derive_terminal_title(&state).expect("title should be present");
    assert!(
        title.starts_with("✓ implement the pinned session focus bar"),
        "{title:?}"
    );
    let inbox = state.build_inbox_items();
    assert!(
        inbox[0]
            .title
            .contains("implement the pinned session focus bar"),
        "{:?}",
        inbox[0].title
    );

    // 3. Left-clicking the focus bar when idle prefills `/name ` and sets toast.
    wide.draw(|f| draw(f, &mut state)).unwrap();
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 4,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };
    assert!(handle_mouse(&mut state, click));
    assert_eq!(state.input, "/name ");
    assert_eq!(state.cursor, "/name ".len());
    assert_eq!(
        state.role_toast.as_deref(),
        Some("type a session name and press Enter to pin it")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_focus_bar_dot_dir_default_tab_welcome_and_distillation() {
    let dot = PathBuf::from(".");
    let state_dir = std::env::temp_dir().join(format!("morpheus-focus-dot-{}", new_req_id()));
    std::fs::create_dir_all(&state_dir).unwrap();
    let expected_repo = std::fs::canonicalize(&dot)
        .unwrap()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let default_tab = crate::default_tab_for(&dot);
    let app = App {
        dir: dot.clone(),
        tab: default_tab.clone(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine =
        MorpheusEngine::open_with_state_dir(&dot, &state_dir, "testhost", &default_tab).unwrap();
    let mut state = TuiState::new(&app, &engine, None, None, None, None).unwrap();

    // Resolved workspace display name is cached at construction.
    assert_eq!(state.workspace_display_name, expected_repo);
    // Empty welcome screen stays hidden even with workspace-scoped default tab on `--dir .`.
    assert!(
        !should_show_focus_bar(&state),
        "focus bar must stay hidden on welcome screen for --dir . default tab {default_tab:?}"
    );

    // `/goal` is distilled instead of staying stuck on the auto-generated tab name.
    state.goal_mode = Some("Ship the focus bar audit fixes".into());
    assert!(should_show_focus_bar(&state));
    assert_eq!(
        distill_session_topic(&state).as_deref(),
        Some("Ship the focus bar audit fixes")
    );
    state.goal_mode = None;

    // Substantive user prompt is distilled, and OSC 2 / repo label use the real repo name.
    state.push_entry(EntryKind::User {
        text: "Fix the OAuth PKCE redirect bug".into(),
        expanded: None,
    });
    assert_eq!(
        distill_session_topic(&state).as_deref(),
        Some("Fix the OAuth PKCE redirect bug")
    );
    let title = derive_terminal_title(&state).expect("title should be present");
    assert!(
        title.contains(&expected_repo),
        "OSC 2 title should display real repo name {expected_repo:?}: {title:?}"
    );
    let label = focus_bar::format_repo_label(&state.workspace_display_name, None);
    assert_eq!(label, expected_repo);

    let _ = std::fs::remove_dir_all(&state_dir);
}

#[test]
fn session_focus_bar_finished_plan_does_not_override_newer_user_prompt() {
    let dir = std::env::temp_dir().join(format!("morpheus-focus-plan-done-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let state_dir = dir.join("state");
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open_with_state_dir(&dir, &state_dir, "testhost", "main").unwrap();
    let mut state = TuiState::new(&app, &engine, None, None, None, None).unwrap();

    let plan = morpheus_runtime::TeamPlan {
        goal: "Old completed plan goal".into(),
        steps: vec![morpheus_runtime::PlanStep {
            id: "s1".into(),
            role: "implementer".into(),
            task: "code".into(),
            depends_on: Vec::new(),
            timeout_ms: None,
            read_only: false,
            repair: false,
            repairs: None,
        }],
        max_rounds: 1,
        max_parallel: 1,
        isolated_worktrees: false,
    };
    state.push_entry(EntryKind::Plan {
        plan,
        state: PlanCardState::Accepted,
    });

    // While actively executing (busy + plan_run_id), Priority 3 shows the accepted plan goal.
    let (_tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    state.plan_run_id = Some("run-active-1".into());
    assert_eq!(
        distill_session_topic(&state).as_deref(),
        Some("Old completed plan goal")
    );

    // Clearing delegation state clears plan_run_id.
    state.clear_delegation_state();
    assert!(state.plan_run_id.is_none());

    // Even if idle with a stale plan_run_id, newer substantive user prompts win.
    state.worker_rx = None;
    state.busy_since = None;
    state.plan_run_id = Some("stale-run-id".into());
    state.push_entry(EntryKind::User {
        text: "Refactor the session focus bar".into(),
        expanded: None,
    });
    assert_eq!(
        distill_session_topic(&state).as_deref(),
        Some("Refactor the session focus bar")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_focus_bar_click_blocked_behind_overlays_and_pending_plan() {
    let dir = std::env::temp_dir().join(format!("morpheus-focus-click-guard-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let state_dir = dir.join("state");
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open_with_state_dir(&dir, &state_dir, "testhost", "main").unwrap();
    let mut state = TuiState::new(&app, &engine, None, None, None, None).unwrap();
    state.push_entry(EntryKind::User {
        text: "Audit mouse click gating".into(),
        expanded: None,
    });

    use ratatui::backend::TestBackend;
    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    term.draw(|f| draw(f, &mut state)).unwrap();
    assert!(state.hit_map.session_focus_bar.is_some());

    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 4,
        row: 0,
        modifiers: KeyModifiers::NONE,
    };

    // 1. Blocked while pending_plan owns keyboard input.
    state.pending_plan = Some(PendingPlan {
        plan: morpheus_runtime::TeamPlan {
            goal: "Review plan".into(),
            steps: Vec::new(),
            max_rounds: 1,
            max_parallel: 1,
            isolated_worktrees: false,
        },
        entry_index: 0,
    });
    assert!(!handle_mouse(&mut state, click));
    assert!(state.input.is_empty());
    assert!(state.role_toast.is_none());
    state.pending_plan = None;

    // 2. Blocked behind gitview_modal.
    state.gitview_modal = Some(GitViewModal::open_with_annotations(&state.dir, Vec::new()));
    assert!(!handle_mouse(&mut state, click));
    assert!(state.input.is_empty());
    state.gitview_modal = None;

    // 3. Blocked behind voice_overlay.
    state.voice_overlay = Some(VoiceOverlay::open(&state.dir));
    assert!(!handle_mouse(&mut state, click));
    assert!(state.input.is_empty());
    state.voice_overlay = None;

    // 4. Blocked behind stash_modal.
    state.stash_modal = Some(StashModal::open(&state.dir));
    assert!(!handle_mouse(&mut state, click));
    assert!(state.input.is_empty());
    state.stash_modal = None;

    // 5. Blocked while failover_banner is active.
    let cand = FailoverCandidate {
        harness: "codex".into(),
        provider: "openai".into(),
        model: "gpt-6-luna".into(),
        api_key_env: None,
        readiness: "OPENAI_API_KEY".into(),
        auth_ready: true,
    };
    state.failover_banner = Some(FailoverBanner::from_plan(
        FailoverPlan {
            failed_harness: "claude".into(),
            failed_provider: Some("anthropic".into()),
            reason: FailoverReason::RateLimit429,
            suggestion: morpheus_runtime::FailoverSuggestion {
                primary: cand.clone(),
                candidates: vec![cand],
            },
            selected_index: 0,
        },
        "continue".into(),
        false,
        Vec::new(),
    ));
    assert!(!handle_mouse(&mut state, click));
    assert!(state.input.is_empty());
    state.failover_banner = None;

    // 6. Works once overlays are dismissed.
    assert!(handle_mouse(&mut state, click));
    assert_eq!(state.input, "/name ");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_focus_bar_hidden_on_tiny_terminal_preserving_composer() {
    let dir = std::env::temp_dir().join(format!("morpheus-focus-tiny-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let state_dir = dir.join("state");
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open_with_state_dir(&dir, &state_dir, "testhost", "main").unwrap();
    let mut state = TuiState::new(&app, &engine, None, None, None, None).unwrap();
    state.push_entry(EntryKind::User {
        text: "Verify tiny terminal layout".into(),
        expanded: None,
    });
    assert!(should_show_focus_bar(&state));

    use ratatui::backend::TestBackend;
    // Height 6: focus bar is hidden (takes 0 rows, transcript starts at y = 0).
    let mut tiny_6 = Terminal::new(TestBackend::new(80, 6)).unwrap();
    tiny_6.draw(|f| draw(f, &mut state)).unwrap();
    assert!(
        state.hit_map.session_focus_bar.is_none(),
        "focus bar must be hidden at height=6"
    );
    let transcript_y_6 = state.transcript_rect.map(|r| r.y);

    // Height 10 (no orchestrator strip) and height 11 (with orchestrator strip):
    // focus bar stays hidden so the composer and status bars are never starved.
    state.role = "implementer".into();
    let mut tiny_10 = Terminal::new(TestBackend::new(80, 10)).unwrap();
    tiny_10.draw(|f| draw(f, &mut state)).unwrap();
    assert!(
        state.hit_map.session_focus_bar.is_none(),
        "focus bar must be hidden at height=10"
    );
    let composer_10 = state
        .hit_map
        .composer_inner
        .expect("composer must render on 80x10 terminal");
    assert!(composer_10.height >= 1, "composer height must be >= 1");

    state.role = "orchestrator".into();
    let mut tiny_11 = Terminal::new(TestBackend::new(80, 11)).unwrap();
    tiny_11.draw(|f| draw(f, &mut state)).unwrap();
    assert!(
        state.hit_map.session_focus_bar.is_none(),
        "focus bar must be hidden at height=11"
    );
    let composer_11 = state
        .hit_map
        .composer_inner
        .expect("composer must render on 80x11 terminal");
    assert!(composer_11.height >= 1, "composer height must be >= 1");

    // Height 12 enables the focus bar at row 0 while preserving the composer.
    let mut ok = Terminal::new(TestBackend::new(80, 12)).unwrap();
    ok.draw(|f| draw(f, &mut state)).unwrap();
    let focus_rect = state
        .hit_map
        .session_focus_bar
        .expect("focus bar should render at height=12");
    assert_eq!(focus_rect.y, 0);
    assert_eq!(focus_rect.height, 1);
    assert!(state.hit_map.composer_inner.is_some());
    assert!(state.transcript_rect.map(|r| r.y) > transcript_y_6);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_focus_bar_distills_unix_path_prompts_and_skips_real_slash_commands() {
    let dir = std::env::temp_dir().join(format!("morpheus-focus-path-prompt-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let state_dir = dir.join("state");
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open_with_state_dir(&dir, &state_dir, "testhost", "main").unwrap();
    let mut state = TuiState::new(&app, &engine, None, None, None, None).unwrap();

    state.push_entry(EntryKind::User {
        text: "/home/user/app/src/main.rs panics on empty config".into(),
        expanded: None,
    });
    assert_eq!(
        distill_session_topic(&state).as_deref(),
        Some("/home/user/app/src/main.rs panics on empty config")
    );

    // Real slash commands (including harness passthrough) are still skipped.
    state.push_entry(EntryKind::User {
        text: "/harness:compact".into(),
        expanded: None,
    });
    assert_eq!(
        distill_session_topic(&state).as_deref(),
        Some("/home/user/app/src/main.rs panics on empty config")
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn terminal_title_reset_helper_is_active_gated_and_idempotent() {
    TERMINAL_TITLE_ACTIVE.store(false, Ordering::SeqCst);
    assert_eq!(take_terminal_title_reset_sequence(false), None);

    TERMINAL_TITLE_ACTIVE.store(true, Ordering::SeqCst);
    assert_eq!(
        take_terminal_title_reset_sequence(false).as_deref(),
        Some("\x1b]2;\x07")
    );
    assert_eq!(take_terminal_title_reset_sequence(false), None);

    TERMINAL_TITLE_ACTIVE.store(true, Ordering::SeqCst);
    assert_eq!(
        take_terminal_title_reset_sequence(true).as_deref(),
        Some("\x1bPtmux;\x1b\x1b]2;\x07\x1b\\")
    );
    assert_eq!(take_terminal_title_reset_sequence(true), None);
}

#[test]
fn failover_banner_allows_non_focus_bar_clicks_and_blocks_focus_bar_prefill() {
    let dir = std::env::temp_dir().join(format!("morpheus-failover-clicks-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let state_dir = dir.join("state");
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open_with_state_dir(&dir, &state_dir, "testhost", "main").unwrap();
    let mut state = TuiState::new(&app, &engine, None, None, None, None).unwrap();
    state.push_entry(EntryKind::User {
        text: "Verify inline failover banner mouse routing".into(),
        expanded: None,
    });
    let cand = FailoverCandidate {
        harness: "codex".into(),
        provider: "openai".into(),
        model: "gpt-6-luna".into(),
        api_key_env: None,
        readiness: "OPENAI_API_KEY".into(),
        auth_ready: true,
    };
    state.failover_banner = Some(FailoverBanner::from_plan(
        FailoverPlan {
            failed_harness: "claude".into(),
            failed_provider: Some("anthropic".into()),
            reason: FailoverReason::RateLimit429,
            suggestion: morpheus_runtime::FailoverSuggestion {
                primary: cand.clone(),
                candidates: vec![cand],
            },
            selected_index: 0,
        },
        "continue".into(),
        false,
        Vec::new(),
    ));

    use ratatui::backend::TestBackend;
    let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
    term.draw(|f| draw(f, &mut state)).unwrap();

    // 1. Clicking session_focus_bar must NOT prefill `/name ` while failover_banner is shown.
    let focus_rect = state
        .hit_map
        .session_focus_bar
        .expect("focus bar hit rect should be populated");
    let focus_click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: focus_rect.x + 2,
        row: focus_rect.y,
        modifiers: KeyModifiers::NONE,
    };
    assert!(!handle_mouse(&mut state, focus_click));
    assert!(state.input.is_empty());
    assert!(state.role_toast.is_none());

    // 2. Clicking composer_inner places cursor normally while failover_banner is active.
    state.input = "hello world".into();
    state.cursor = state.input.len();
    term.draw(|f| draw(f, &mut state)).unwrap();
    let comp_rect = state
        .hit_map
        .composer_inner
        .expect("composer_inner hit rect should be populated");
    let comp_click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: comp_rect.x + 4,
        row: comp_rect.y,
        modifiers: KeyModifiers::NONE,
    };
    assert!(handle_mouse(&mut state, comp_click));
    assert_eq!(state.cursor, 2);

    // 3. Clicking slash_hints_area completes the slash command while failover_banner is active.
    state.input = "/he".into();
    state.cursor = state.input.len();
    term.draw(|f| draw(f, &mut state)).unwrap();
    let slash_rect = state
        .hit_map
        .slash_hints_area
        .expect("slash_hints_area hit rect should be populated");
    let expected_cmd = state.hit_map.slash_cmds[0].clone();
    let slash_click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: slash_rect.x + 1,
        row: slash_rect.y,
        modifiers: KeyModifiers::NONE,
    };
    assert!(handle_mouse(&mut state, slash_click));
    assert!(
        state.input.starts_with(&expected_cmd),
        "expected slash completion for {expected_cmd}, got {:?}",
        state.input
    );

    // 4. Clicking transcript_rect starts a text selection while failover_banner is active.
    state.input.clear();
    state.cursor = 0;
    term.draw(|f| draw(f, &mut state)).unwrap();
    let transcript_rect = state
        .transcript_rect
        .expect("transcript_rect should be populated");
    let transcript_click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: transcript_rect.x + 1,
        row: transcript_rect.y + 1,
        modifiers: KeyModifiers::NONE,
    };
    assert!(handle_mouse(&mut state, transcript_click));
    assert!(state.text_selection.is_some());

    // 4b. Clearing an active text selection while a blocking overlay is up still triggers a redraw.
    state.voice_overlay = Some(VoiceOverlay::open(&state.dir));
    assert!(
        handle_mouse(&mut state, focus_click),
        "clearing an active text selection behind a blocking overlay should return true"
    );
    assert!(state.text_selection.is_none());
    state.voice_overlay = None;

    // 5. Clicking top_bar_auth_pill opens auth modal while failover_banner is active.
    if let Some(entry) = state
        .auth_hub
        .entries
        .iter_mut()
        .find(|e| e.harness == state.harness)
    {
        entry.status = AuthStatusKind::SignedOut;
    }
    term.draw(|f| draw(f, &mut state)).unwrap();
    let auth_rect = state
        .hit_map
        .top_bar_auth_pill
        .expect("top_bar_auth_pill hit rect should be populated");
    let auth_click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: auth_rect.x,
        row: auth_rect.y,
        modifiers: KeyModifiers::NONE,
    };
    assert!(handle_mouse(&mut state, auth_click));
    assert!(state.auth_modal.is_some());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_focus_bar_tree_branch_tab_name_classification_and_topic_priority() {
    let base = std::env::temp_dir().join(format!("morpheus-branch-tab-{}", new_req_id()));
    let dir = base.join("my-app");
    std::fs::create_dir_all(&dir).unwrap();
    let state_dir = base.join("state");
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open_with_state_dir(&dir, &state_dir, "testhost", "main").unwrap();
    let mut state = TuiState::new(&app, &engine, None, None, None, None).unwrap();
    state.push_entry(EntryKind::User {
        text: "Fix OAuth PKCE redirect handling".into(),
        expanded: None,
    });

    // Auto-generated `/tree` branch names must NOT lock Priority 1 over the user prompt.
    for auto_branch in [
        "main-b3f9",
        "tab-1a2b3-b3f9",
        "my-app-1a2b3c4d-b3f9",
        "main-b3f9-b1a",
    ] {
        state.tab = auto_branch.into();
        assert!(
            !focus_bar::has_explicit_tab_name_for_workspace(
                &state.tab,
                &state.workspace_display_name
            ),
            "auto-generated branch tab {auto_branch:?} must not be treated as explicit"
        );
        assert_eq!(
            distill_session_topic(&state).as_deref(),
            Some("Fix OAuth PKCE redirect handling"),
            "auto-generated branch tab {auto_branch:?} must not override user prompt topic"
        );
    }

    // A branch created from an explicit user-named tab stays recognized as explicit.
    state.tab = "auth-refactor-b3f9".into();
    assert!(focus_bar::has_explicit_tab_name_for_workspace(
        &state.tab,
        &state.workspace_display_name
    ));
    assert_eq!(
        distill_session_topic(&state).as_deref(),
        Some("auth-refactor-b3f9")
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn clear_command_resets_tab_triage_for_focus_bar_and_inbox() {
    let dir = std::env::temp_dir().join(format!("morpheus-clear-triage-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let state_dir = dir.join("state");
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open_with_state_dir(&dir, &state_dir, "testhost", "main").unwrap();
    let mut state = TuiState::new(&app, &engine, None, None, None, None).unwrap();

    state.push_entry(EntryKind::User {
        text: "Audit token refresh race".into(),
        expanded: None,
    });
    state
        .tab_triage
        .mark_settled("Token refresh race fixed and verified", true);
    assert_eq!(state.tab_triage.status, TabTriageStatus::Settled);
    assert_eq!(
        derive_live_activity(&state).kind,
        focus_bar::FocusStatusKind::Settled
    );

    state.handle_slash("clear");

    assert_eq!(state.tab_triage.status, TabTriageStatus::Active);
    assert!(state.tab_triage.preview.is_empty());
    assert!(!state.tab_triage.unread);
    assert_eq!(
        distill_session_topic(&state),
        None,
        "stale pre-clear triage preview must not surface as session topic"
    );
    assert_eq!(
        derive_live_activity(&state).kind,
        focus_bar::FocusStatusKind::Active,
        "live activity must reset from Settled after /clear"
    );
    let inbox = state.build_inbox_items();
    let current = inbox
        .iter()
        .find(|item| item.kind_badge == "CURRENT")
        .expect("CURRENT inbox item should exist");
    assert_eq!(current.status, TabTriageStatus::Active);
    assert!(!current.unread);
    assert!(
        !current.detail.contains("Token refresh race"),
        "inbox detail must not show stale pre-clear preview: {:?}",
        current.detail
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn opencode_v2_tool_use_events_correlate_call_id_summaries_durations_and_zero_zombies() {
    // Real opencode v2.5.1 tool_use envelopes: completed read with camelCase filePath,
    // completed bash with command, error code tool with code, and apply_patch with patchText.
    let read_line = serde_json::json!({
        "type": "tool_use",
        "part": {
            "id": "prt_read_1",
            "callID": "call_read_1",
            "type": "tool",
            "tool": "read",
            "state": {
                "status": "completed",
                "title": "read",
                "input": {"filePath": "/home/user/repo/src/lib.rs"},
                "time": {"start": 1000, "end": 1042}
            }
        }
    })
    .to_string();

    let read_evs = extract_cli_live_events(&read_line);
    assert_eq!(
        read_evs.len(),
        2,
        "must emit ToolStart then ToolEnd, no zombie"
    );
    assert!(matches!(
        &read_evs[0],
        WorkerMsg::ToolStart { call_id: Some(cid), tool, summary }
            if cid == "call_read_1" && tool == "read" && summary == "src/lib.rs"
    ));
    assert!(matches!(
        &read_evs[1],
        WorkerMsg::ToolEnd { call_id: Some(cid), tool, is_error: false, duration_ms: Some(42) }
            if cid == "call_read_1" && tool == "read"
    ));

    let bash_err_line = serde_json::json!({
        "type": "tool_use",
        "part": {
            "id": "prt_bash_2",
            "callID": "call_bash_2",
            "type": "tool",
            "tool": "bash",
            "state": {
                "status": "error",
                "input": {"command": "cargo test --locked"},
                "time": {"start": 2000, "end": 2350}
            }
        }
    })
    .to_string();

    let bash_evs = extract_cli_live_events(&bash_err_line);
    assert_eq!(bash_evs.len(), 2);
    assert!(matches!(
        &bash_evs[0],
        WorkerMsg::ToolStart { call_id: Some(cid), tool, summary }
            if cid == "call_bash_2" && tool == "bash" && summary == "cargo test --locked"
    ));
    assert!(matches!(
        &bash_evs[1],
        WorkerMsg::ToolEnd { call_id: Some(cid), tool, is_error: true, duration_ms: Some(350) }
            if cid == "call_bash_2" && tool == "bash"
    ));

    let code_line = serde_json::json!({
        "type": "tool_use",
        "part": {
            "id": "prt_code_3",
            "type": "tool",
            "tool": "python",
            "state": {
                "status": "completed",
                "input": {"code": "print(42)\nprint(43)"},
                "time": {"start": 500, "end": 515}
            }
        }
    })
    .to_string();
    let code_evs = extract_cli_live_events(&code_line);
    assert!(matches!(
        &code_evs[0],
        WorkerMsg::ToolStart { call_id: Some(cid), tool, summary }
            if cid == "prt_code_3" && tool == "python" && summary == "print(42)"
    ));

    let patch_line = serde_json::json!({
        "type": "tool_use",
        "part": {
            "id": "prt_patch_4",
            "type": "tool",
            "tool": "apply_patch",
            "state": {
                "status": "completed",
                "input": {"patchText": "*** Begin Patch\n*** Update File: morpheus-cli/src/theme.rs\n@@\n-a\n+b"},
                "time": {"start": 100, "end": 125}
            }
        }
    })
    .to_string();
    let patch_evs = extract_cli_live_events(&patch_line);
    assert!(matches!(
        &patch_evs[0],
        WorkerMsg::ToolStart { tool, summary, .. }
            if tool == "apply_patch" && summary == "src/theme.rs"
    ));

    // Verify TuiState processes all events with exact durations and zero zombie "tool" pills.
    let dir = std::env::temp_dir().join(format!("morpheus-opencode-pills-{}", new_req_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let state_dir = dir.join("state");
    let app = App {
        dir: dir.clone(),
        tab: "main".into(),
        json: false,
        theme: theme::Theme::detect(true),
        tui_theme_name: None,
        permission: None,
        hashlines: false,
        lsp: false,
    };
    let engine = MorpheusEngine::open_with_state_dir(&dir, &state_dir, "testhost", "main").unwrap();
    let mut state = TuiState::new(&app, &engine, None, None, None, None).unwrap();
    let (tx, rx) = mpsc::channel();
    state.worker_rx = Some(rx);
    for ev in read_evs
        .into_iter()
        .chain(bash_evs)
        .chain(code_evs)
        .chain(patch_evs)
    {
        tx.send(ev).unwrap();
    }
    state.poll_worker();
    assert_eq!(state.live_tools.len(), 4);
    assert!(
        state
            .live_tools
            .iter()
            .all(|p| p.tool != "tool" && !p.running),
        "must have zero zombie or nameless 'tool' pills: {:?}",
        state.live_tools
    );
    assert_eq!(state.live_tools[0].duration_ms, Some(42));
    assert!(!state.live_tools[0].is_error);
    assert_eq!(state.live_tools[1].duration_ms, Some(350));
    assert!(state.live_tools[1].is_error);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn markdown_nested_fences_tilde_fences_and_wrapped_code_rail() {
    let palette = TuiPalette::morpheus();
    let md = Markdown {
        palette: &palette,
        width: 24,
        details: false,
    };

    // 1. Nested 4-backtick markdown fence containing a 3-backtick rust fence.
    let nested = "````markdown\n```rust\nfn main() {}\n```\n````\nAfter fence";
    let mut lines = Vec::new();
    md.render(&mut lines, nested);
    let texts: Vec<String> = lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect();
    assert_eq!(texts[0], "  ▎ markdown");
    assert_eq!(texts[1], "  ▎ ```rust");
    assert_eq!(texts[2], "  ▎ fn main() {}");
    assert_eq!(texts[3], "  ▎ ```");
    assert_eq!(texts[4], "  After fence");

    // 2. Tilde fence (`~~~`).
    let tilde = "~~~toml\nkey = \"val\"\n~~~\nOutside";
    let mut tilde_lines = Vec::new();
    md.render(&mut tilde_lines, tilde);
    let tilde_texts: Vec<String> = tilde_lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect();
    assert_eq!(tilde_texts[0], "  ▎ toml");
    assert_eq!(tilde_texts[1], "  ▎ key = \"val\"");
    assert_eq!(tilde_texts[2], "  Outside");

    // 3. Long code line wraps at width (24 -> 20 cols of code after "  ▎ ") keeping "  ▎ " rail.
    let long_code = "```txt\n0123456789abcdefghijKLMNO\n```";
    let mut wrap_lines = Vec::new();
    md.render(&mut wrap_lines, long_code);
    let wrap_texts: Vec<String> = wrap_lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect();
    assert_eq!(
        wrap_texts.len(),
        3,
        "header + 2 wrapped code rows: {wrap_texts:?}"
    );
    assert_eq!(wrap_texts[0], "  ▎ txt");
    assert_eq!(wrap_texts[1], "  ▎ 0123456789abcdefghij");
    assert_eq!(wrap_texts[2], "  ▎ KLMNO");
}

#[test]
fn cli_events_handles_tool_execution_update_and_preserves_call_ids() {
    let start = cli_events::extract_cli_live_events(
        r#"{"type":"tool_execution_start","toolCallId":"tc_9","name":"bash","title":"cargo check"}"#,
    );
    assert_eq!(start.len(), 1);
    match &start[0] {
        WorkerMsg::ToolStart {
            call_id,
            tool,
            summary,
        } => {
            assert_eq!(call_id.as_deref(), Some("tc_9"));
            assert_eq!(tool, "bash");
            assert_eq!(summary, "cargo check");
        }
        _ => panic!("expected ToolStart"),
    }

    let upd = cli_events::extract_cli_live_events(
        r#"{"type":"tool_execution_update","toolCallId":"tc_9","name":"bash","title":"Running cargo check"}"#,
    );
    assert_eq!(upd.len(), 1);
    match &upd[0] {
        WorkerMsg::ToolUpdate {
            call_id,
            tool,
            summary,
        } => {
            assert_eq!(call_id.as_deref(), Some("tc_9"));
            assert_eq!(tool, "bash");
            assert_eq!(summary, "Running cargo check");
        }
        _ => panic!("expected ToolUpdate"),
    }

    let end = cli_events::extract_cli_live_events(
        r#"{"type":"tool_execution_end","toolCallId":"tc_9","name":"bash","is_error":true}"#,
    );
    assert_eq!(end.len(), 1);
    match &end[0] {
        WorkerMsg::ToolEnd {
            call_id,
            tool,
            is_error,
            ..
        } => {
            assert_eq!(call_id.as_deref(), Some("tc_9"));
            assert_eq!(tool, "bash");
            assert!(*is_error);
        }
        _ => panic!("expected ToolEnd"),
    }
}

#[test]
fn compose_cli_turn_text_surfaces_structured_error_with_multistep_prose() {
    let combined = compose_cli_turn_text(
        "Step 1: inspected files.",
        Some("429 Too Many Requests"),
        "",
        false,
    );
    assert_eq!(
        combined,
        "Step 1: inspected files.\n\n⚠ 429 Too Many Requests"
    );

    // Does not duplicate when error text is already present in prose.
    let dedup = compose_cli_turn_text(
        "Hit 429 Too Many Requests during step 2.",
        Some("429 Too Many Requests"),
        "",
        false,
    );
    assert_eq!(dedup, "Hit 429 Too Many Requests during step 2.");

    // Empty prose falls back directly to the structured error.
    let err_only = compose_cli_turn_text("", Some("401 Unauthorized"), "", false);
    assert_eq!(err_only, "401 Unauthorized");
}
