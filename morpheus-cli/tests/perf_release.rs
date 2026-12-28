//! Release-build performance and footprint measurements, including the
//! interactive path. Ignored by default; run explicitly against a release
//! binary:
//!
//! ```text
//! cargo build --release
//! MORPHEUS_PERF_BIN="$PWD/target/release/morpheus" \
//!   cargo test -p morpheus-cli --test perf_release -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Set `MORPHEUS_PERF_BUDGETS=1` to assert the reference budgets. Every number
//! is wall-clock on the current machine; it is a regression signal, not a
//! vendor-independent promise. Provider latency is isolated with a local mock.

mod support;

use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use support::provider::{Chunk, FakeProvider};
use support::pty::PtySession;
use support::TestWorkspace;

fn release_binary() -> PathBuf {
    std::env::var_os("MORPHEUS_PERF_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_morpheus")))
}

fn release_workspace(label: &str, binary: &Path) -> TestWorkspace {
    // RUSAGE_CHILDREN includes setup. Keep the debug CLI out of the report.
    let ws = TestWorkspace::new(label);
    let mut cmd = Command::new(binary);
    ws.apply_env(&mut cmd);
    let output = cmd
        .arg("--dir")
        .arg(&ws.dir)
        .arg("init")
        .output()
        .expect("init");
    assert!(output.status.success(), "init failed: {output:?}");
    ws
}

fn spawn_pane(ws: &TestWorkspace, binary: &Path, args: &[&str]) -> PtySession {
    let mut argv = vec![
        "--dir".to_string(),
        ws.dir.display().to_string(),
        "pane".to_string(),
    ];
    argv.extend(args.iter().map(|arg| arg.to_string()));
    PtySession::spawn(binary, &argv, &ws.dir, &ws.envs(), 42, 140).expect("spawn pane")
}

fn quit_pane(tui: &mut PtySession) {
    // Ctrl+D exits even with a draft. Appending "/quit" to the draft would
    // submit an unintended prompt and leave the pane running.
    tui.ctrl('d').expect("quit");
    assert_eq!(
        tui.wait_for_exit(Duration::from_secs(20)),
        Some(0),
        "pane failed to exit cleanly\n{}",
        tui.dump()
    );
}

#[cfg(target_os = "linux")]
fn cpu_ticks(pid: u32) -> u64 {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("pane stat");
    // Skip PID and parenthesized comm. Fields 14 and 15 are user and system ticks.
    let mut fields = stat.rsplit_once(')').unwrap().1.split_whitespace().skip(11);
    let user: u64 = fields.next().unwrap().parse().unwrap();
    let system: u64 = fields.next().unwrap().parse().unwrap();
    user + system
}

fn rss_kib(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status.lines().find_map(|line| {
        let rest = line.strip_prefix("VmRSS:")?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

fn peak_child_rss_kib() -> Option<u64> {
    #[cfg(target_os = "linux")]
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) == 0 {
            Some(usage.ru_maxrss as u64)
        } else {
            None
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn write_session(state: &Path, workspace: &Path, host: &str, tab: &str, rows: &[(&str, String)]) {
    let logs = state.join("logs");
    let transcripts = state.join("transcripts");
    std::fs::create_dir_all(&logs).expect("logs");
    std::fs::create_dir_all(&transcripts).expect("transcripts");
    std::fs::write(
        logs.join(format!("{host}-{tab}.jsonl")),
        "{\"seq\":1,\"kind\":\"RequestShaped\",\"request_id\":\"req_perf\",\"harness\":\"morpheus\"}\n",
    )
    .expect("ledger");
    let mut body = format!(
        "{}\n",
        serde_json::json!({
            "kind": "session_meta",
            "workspace": workspace.display().to_string(),
        })
    );
    for (role, text) in rows {
        body.push_str(&format!(
            "{}\n",
            serde_json::json!({"role": role, "text": text})
        ));
    }
    std::fs::write(transcripts.join(format!("{host}-{tab}.jsonl")), body).expect("transcript");
}

#[test]
#[ignore = "release performance report; run explicitly with --ignored"]
fn release_metrics() {
    let binary = release_binary();
    let ws = release_workspace("perf-release", &binary);
    // Exercise the normal pre-turn Git checkpoint on a fixed repository.
    let git = |args: &[&str]| {
        let mut cmd = Command::new("git");
        ws.apply_env(&mut cmd);
        let output = cmd.current_dir(&ws.dir).args(args).output().expect("git");
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout).expect("git output")
    };
    git(&["init", "-q"]);
    git(&["add", ".morpheus"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@local",
        "commit",
        "-qm",
        "fixture",
    ]);
    ws.write("draft.txt", "untracked before dispatch\n");
    let mut report = serde_json::Map::new();
    report.insert("binary".into(), json!(binary.display().to_string()));

    // --- Startup, echo, idle footprint -------------------------------------
    let spawned = Instant::now();
    let mut tui = spawn_pane(
        &ws,
        &binary,
        &[
            "--role",
            "free",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
        ],
    );
    tui.wait_for_text("Ctrl+C quit", Duration::from_secs(20));
    let first_frame = spawned.elapsed();
    let typed = Instant::now();
    tui.write_text("perf echo").expect("type");
    tui.wait_for_text("perf echo", Duration::from_secs(5));
    let echo = typed.elapsed();
    #[cfg(target_os = "linux")]
    let idle = (cpu_ticks(tui.pid()), Instant::now());
    std::thread::sleep(Duration::from_millis(1500));
    #[cfg(target_os = "linux")]
    {
        let used = cpu_ticks(tui.pid()) - idle.0;
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        assert!(hz > 0);
        report.insert(
            "idle_cpu_percent_one_core".into(),
            json!(100.0 * used as f64 / hz as f64 / idle.1.elapsed().as_secs_f64()),
        );
    }
    let idle_rss = rss_kib(tui.pid());
    let idle_children = support::descendant_count(tui.pid());
    report.insert(
        "startup_first_frame_ms".into(),
        json!(first_frame.as_millis() as u64),
    );
    report.insert("input_echo_ms".into(), json!(echo.as_millis() as u64));
    report.insert("idle_rss_kib".into(), json!(idle_rss));
    report.insert("idle_child_processes".into(), json!(idle_children));
    quit_pane(&mut tui);
    report.insert("peak_child_rss_kib".into(), json!(peak_child_rss_kib()));

    // --- Dispatch and first-token-to-screen --------------------------------
    let (dispatch_tx, dispatch_rx) = std::sync::mpsc::channel();
    let (token_tx, token_rx) = std::sync::mpsc::channel();
    let provider = FakeProvider::start(move |body, _index| {
        let is_model_call = body.get("messages").is_some();
        if is_model_call {
            dispatch_tx.send(Instant::now()).expect("dispatch time");
            vec![
                Chunk::Delay(Duration::from_millis(300)),
                Chunk::Timestamp(token_tx.clone()),
                Chunk::text("PERF-FIRST-TOKEN"),
                Chunk::Finish("stop"),
                Chunk::Done,
            ]
        } else {
            vec![Chunk::Done]
        }
    });
    let mut turn = spawn_pane(
        &ws,
        &binary,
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
    );
    turn.wait_for_text("Ctrl+C quit", Duration::from_secs(20));
    turn.write_text("measure dispatch").expect("type");
    turn.wait_for_text("measure dispatch", Duration::from_secs(5));
    let entered = Instant::now();
    turn.enter().expect("enter");
    let dispatched = dispatch_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("provider never received the model request");
    let sent = token_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("provider never streamed a token");
    let shown = turn.wait_for_text("PERF-FIRST-TOKEN", Duration::from_secs(20));
    report.insert(
        "enter_to_provider_dispatch_ms".into(),
        json!(dispatched.duration_since(entered).as_millis()),
    );
    report.insert(
        "enter_to_first_token_screen_ms".into(),
        json!(shown.duration_since(entered).as_millis()),
    );
    report.insert(
        "provider_first_token_to_screen_ms".into(),
        json!(shown.duration_since(sent).as_millis()),
    );
    // Keep the historical budget key, now measured at the actual SSE write.
    report.insert(
        "first_token_morpheus_overhead_ms".into(),
        json!(shown.duration_since(sent).as_millis()),
    );
    quit_pane(&mut turn);
    let refs = git(&[
        "for-each-ref",
        "--format=%(refname) %(subject)",
        "refs/morpheus/checkpoints",
    ]);
    let checkpoint = refs
        .lines()
        .find_map(|line| {
            line.strip_suffix(" measure dispatch")
                .filter(|r| !r.contains(' '))
        })
        .expect("missing pre-turn Git checkpoint");
    assert_eq!(
        git(&["show", &format!("{checkpoint}:draft.txt")]),
        "untracked before dispatch\n"
    );

    // --- Token overhead -----------------------------------------------------
    let mut dry = Command::new(&binary);
    dry.arg("--dir").arg(&ws.dir).args([
        "--json",
        "run",
        "--role",
        "free",
        "--harness",
        "morpheus",
        "--dry-run",
        "hello world",
    ]);
    for (key, value) in ws.envs() {
        dry.env(key, value);
    }
    let dry = dry.output().expect("dry run");
    let dry_json = support::json_stdout(&dry);
    report.insert(
        "prompt_prefix_tokens".into(),
        json!(dry_json["input_prefix_tokens"]),
    );
    report.insert("tools_bytes".into(), json!(dry_json["tools_bytes"]));
    report.insert("tools_count".into(), json!(dry_json["tools_count"]));

    // --- Session search over 2,000 conversations + 300 children ------------
    let host = "testhost";
    let state = ws.home.join(".local/share/morpheus/profiles/default");
    let seeded = Instant::now();
    for index in 0..2_000u64 {
        write_session(
            &state,
            &ws.dir,
            host,
            &format!("primary-{index:04}"),
            &[(
                "user",
                format!("PERF-TOPIC-{index:04} investigate a realistic long conversation"),
            )],
        );
    }
    for index in 0..300 {
        write_session(
            &state,
            &ws.dir,
            host,
            &format!("child-{index:03}-implementer"),
            &[("user", format!("CHILD-ONLY-{index:03} delegated"))],
        );
    }
    let seed_ms = seeded.elapsed();
    let mut search = spawn_pane(
        &ws,
        &binary,
        &[
            "--role",
            "free",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
        ],
    );
    search.wait_for_text("Ctrl+C quit", Duration::from_secs(20));
    let opened = Instant::now();
    search.write_text("/resume").expect("resume");
    search.enter().expect("enter");
    search.wait_for_text("◆ resume", Duration::from_secs(20));
    let picker_ms = opened.elapsed();
    let typed = Instant::now();
    for ch in "perf-topic-0042".chars() {
        search.write_text(&ch.to_string()).expect("query");
    }
    search.wait_for_text("PERF-TOPIC-0042", Duration::from_secs(20));
    let search_ms = typed.elapsed();
    report.insert("session_seed_ms".into(), json!(seed_ms.as_millis() as u64));
    report.insert(
        "resume_picker_open_ms".into(),
        json!(picker_ms.as_millis() as u64),
    );
    report.insert(
        "session_content_search_ms".into(),
        json!(search_ms.as_millis() as u64),
    );
    search.ctrl('c').expect("close picker");
    quit_pane(&mut search);

    // --- Large conversation replay -----------------------------------------
    let long_rows: Vec<(&str, String)> = (0..3_000)
        .map(|index| {
            (
                if index % 2 == 0 { "user" } else { "assistant" },
                format!("ZZLONG-CONVERSATION-{index:05} some ordinary text that renders"),
            )
        })
        .collect();
    write_session(&state, &ws.dir, host, "long-conversation", &long_rows);
    let mut replay = spawn_pane(
        &ws,
        &binary,
        &[
            "--role",
            "free",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
        ],
    );
    replay.wait_for_text("Ctrl+C quit", Duration::from_secs(20));
    let resumed = Instant::now();
    replay.write_text("/resume").expect("resume");
    replay.enter().expect("enter");
    replay.wait_for_text("◆ resume", Duration::from_secs(20));
    for ch in "zzlong".chars() {
        replay.write_text(&ch.to_string()).expect("query");
    }
    replay.wait_for_text("morpheus/long-conversation", Duration::from_secs(20));
    replay.enter().expect("select");
    replay.wait_for_text("ZZLONG-CONVERSATION-02999", Duration::from_secs(30));
    report.insert(
        "resume_large_conversation_render_ms".into(),
        json!(resumed.elapsed().as_millis() as u64),
    );
    quit_pane(&mut replay);

    // --- Tool-heavy conversation replay (1,000 tool calls) -----------------
    {
        let logs = state.join("logs");
        let transcripts = state.join("transcripts");
        std::fs::create_dir_all(&logs).expect("logs");
        std::fs::create_dir_all(&transcripts).expect("transcripts");
        std::fs::write(
            logs.join(format!("{host}-tool-heavy.jsonl")),
            "{\"seq\":1,\"kind\":\"RequestShaped\",\"request_id\":\"req_tools\",\"harness\":\"morpheus\"}\n",
        )
        .expect("ledger");
        let mut body = format!(
            "{}\n",
            json!({
                "kind": "session_meta",
                "workspace": ws.dir.display().to_string(),
            })
        );
        for index in 0..500u64 {
            body.push_str(&format!(
                "{}\n",
                json!({"role": "user", "text": format!("ZZTOOLS-TURN-{index:04} inspect file {index}")})
            ));
            body.push_str(&format!(
                "{}\n",
                json!({
                    "role": "assistant",
                    "text": format!("ZZTOOLS-ANS-{index:04} checked"),
                    "tools": [
                        {"tool": "read", "summary": format!("src/mod_{index}.rs"), "is_error": false, "duration_ms": 2},
                        {"tool": "grep", "summary": format!("fn handle_{index}"), "is_error": false, "duration_ms": 3}
                    ]
                })
            ));
        }
        std::fs::write(transcripts.join(format!("{host}-tool-heavy.jsonl")), body)
            .expect("tool-heavy transcript");

        let mut tool_replay = spawn_pane(
            &ws,
            &binary,
            &[
                "--role",
                "free",
                "--harness",
                "morpheus",
                "--provider",
                "ollama",
            ],
        );
        tool_replay.wait_for_text("Ctrl+C quit", Duration::from_secs(20));
        let started = Instant::now();
        tool_replay.write_text("/resume").expect("resume");
        tool_replay.enter().expect("enter");
        tool_replay.wait_for_text("◆ resume", Duration::from_secs(20));
        for ch in "tool-heavy".chars() {
            tool_replay.write_text(&ch.to_string()).expect("query");
        }
        tool_replay.wait_for_text("morpheus/tool-heavy", Duration::from_secs(20));
        tool_replay.enter().expect("select");
        tool_replay.wait_for_text("ZZTOOLS-ANS-0499", Duration::from_secs(30));
        report.insert(
            "resume_tool_heavy_1000_calls_render_ms".into(),
            json!(started.elapsed().as_millis() as u64),
        );
        quit_pane(&mut tool_replay);
    }

    // --- 10,000-session search (sidechain-heavy store) ---------------------
    {
        let bulk_ws = release_workspace("perf-10k", &binary);
        let project = bulk_ws.home.join(".claude").join("projects").join("bulk");
        let subagents = project.join("subagents");
        std::fs::create_dir_all(&subagents).expect("subagents");
        let primary = project.join("primary-oldest.jsonl");
        std::fs::write(
            &primary,
            "{\"type\":\"user\",\"isSidechain\":false,\"message\":{\"role\":\"user\",\"content\":\"PERF-10K-NEEDLE-ALPHA\"}}\n",
        )
        .expect("primary");
        for index in 0..10_000u64 {
            let p = subagents.join(format!("agent-{index:05}.jsonl"));
            std::fs::write(
                &p,
                "{\"type\":\"user\",\"isSidechain\":true,\"message\":{\"role\":\"user\",\"content\":\"sidechain\"}}\n",
            )
            .expect("sidechain");
        }
        let started = Instant::now();
        let mut cmd = Command::new(&binary);
        cmd.arg("--dir").arg(&bulk_ws.dir).args([
            "--json",
            "sessions",
            "search",
            "PERF-10K-NEEDLE-ALPHA",
        ]);
        for (key, value) in bulk_ws.envs() {
            cmd.env(key, value);
        }
        let output = cmd.output().expect("10k search");
        assert!(output.status.success(), "10k search failed");
        let found = support::json_stdout(&output);
        assert_eq!(found["sessions"].as_array().map(Vec::len), Some(1));
        report.insert(
            "sessions_search_10k_ms".into(),
            json!(started.elapsed().as_millis() as u64),
        );
        std::fs::remove_dir_all(project).expect("remove sidechain fixtures");
    }

    // --- Dispatch overhead of one real child process -----------------------
    // The harness name must be a known adapter; reuse `pi` and let PATH find
    // the fake. This measures process spawn + adapter + normalization.
    ws.install_binary(
        "pi",
        "#!/bin/sh\nprintf '%s' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\"}'\n",
    );
    let mut dispatch_times = Vec::new();
    for _ in 0..5 {
        let mut dispatch_cmd = Command::new(&binary);
        dispatch_cmd
            .arg("--dir")
            .arg(&ws.dir)
            .env("PATH", ws.path_env());
        for (key, value) in ws.envs() {
            dispatch_cmd.env(key, value);
        }
        let started = Instant::now();
        let output = dispatch_cmd
            .args([
                "--json",
                "run",
                "--role",
                "free",
                "--harness",
                "pi",
                "measure child dispatch",
            ])
            .stdin(Stdio::null())
            .output()
            .expect("dispatch");
        assert!(
            output.status.success(),
            "harness dispatch failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        dispatch_times.push(started.elapsed().as_millis() as u64);
    }
    dispatch_times.sort_unstable();
    report.insert(
        "child_dispatch_median_ms".into(),
        json!(dispatch_times[dispatch_times.len() / 2]),
    );

    let value = serde_json::Value::Object(report);
    println!("{}", serde_json::to_string_pretty(&value).unwrap());

    if std::env::var("MORPHEUS_PERF_BUDGETS").ok().as_deref() == Some("1") {
        // Generous release budgets; a failure is a regression, not a speed goal.
        let number = |key: &str| value[key].as_u64().unwrap_or(u64::MAX);
        assert!(number("startup_first_frame_ms") < 1_500, "{value:#}");
        assert!(number("input_echo_ms") < 250, "{value:#}");
        assert!(number("enter_to_provider_dispatch_ms") < 1_000, "{value:#}");
        assert!(
            number("first_token_morpheus_overhead_ms") < 250,
            "{value:#}"
        );
        assert!(number("resume_picker_open_ms") < 500, "{value:#}");
        assert!(number("session_content_search_ms") < 500, "{value:#}");
        assert!(
            number("resume_large_conversation_render_ms") < 3_000,
            "{value:#}"
        );
        assert!(number("sessions_search_10k_ms") < 1_000, "{value:#}");
        assert!(
            number("resume_tool_heavy_1000_calls_render_ms") < 3_000,
            "{value:#}"
        );
        assert!(number("child_dispatch_median_ms") < 500, "{value:#}");
        if let Some(rss) = value["idle_rss_kib"].as_u64() {
            assert!(rss < 150_000, "idle RSS {rss} KiB");
        }
        assert_eq!(value["idle_child_processes"], 0, "{value:#}");
    }
}

/// Measure the built-in dispatch path and a subsequent switch with real
/// conversation context. The worker request must reach the local provider.
#[test]
#[ignore = "release dispatch and harness switch report"]
fn worker_and_harness_switch() {
    let binary = release_binary();
    let ws = release_workspace("perf-worker", &binary);
    ws.write_user_team("morpheus", None);
    let (tool_tx, tool_rx) = std::sync::mpsc::channel();
    let (worker_tx, worker_rx) = std::sync::mpsc::channel();
    let provider = FakeProvider::start(move |body, _| {
        let Some(messages) = body["messages"].as_array() else {
            return vec![Chunk::Done];
        };
        let supervisor = body["tools"].as_array().is_some_and(|tools| {
            tools
                .iter()
                .any(|tool| tool["function"]["name"] == "dispatch")
        });
        if !supervisor {
            worker_tx.send(Instant::now()).unwrap();
            return vec![
                Chunk::text("WORKER-FINISHED"),
                Chunk::Finish("stop"),
                Chunk::Done,
            ];
        }
        if messages.iter().any(|message| message["role"] == "tool") {
            let answer = if messages.iter().any(|message| {
                message["role"] == "tool"
                    && message["content"].to_string().contains("WORKER-FINISHED")
            }) {
                "PERF-DELEGATION-COMPLETE"
            } else {
                "PERF-WORKER-RESULT-MISSING"
            };
            return vec![Chunk::text(answer), Chunk::Finish("stop"), Chunk::Done];
        }
        vec![
            Chunk::Timestamp(tool_tx.clone()),
            Chunk::ToolCall {
                id: "perf_dispatch".into(),
                name: "dispatch".into(),
                arguments: json!({"role":"implementer","task":"check the fixture"}),
            },
            Chunk::Finish("tool_calls"),
            Chunk::Done,
        ]
    });
    let mut env = ws.envs();
    env.push(("OLLAMA_HOST", provider.base_url()));
    let args = [
        "--dir".into(),
        ws.dir.display().to_string(),
        "pane".into(),
        "--role".into(),
        "orchestrator".into(),
        "--harness".into(),
        "morpheus".into(),
        "--provider".into(),
        "ollama".into(),
        "--base-url".into(),
        provider.base_url(),
    ];
    let mut tui = PtySession::spawn(&binary, &args, &ws.dir, &env, 42, 140).unwrap();
    let timeout = Duration::from_secs(20);
    tui.wait_for_text("Ctrl+C quit", timeout);
    tui.write_text("delegate a task").unwrap();
    tui.enter().unwrap();
    let sent = tool_rx.recv_timeout(timeout).expect("supervisor dispatch");
    let worker = worker_rx.recv_timeout(timeout).expect("worker request");
    tui.wait_for_text("PERF-DELEGATION-COMPLETE", timeout);
    tui.wait_for_text("Ctrl+C quit", timeout);
    tui.write_text("/swap pi").unwrap();
    tui.wait_for_text("/swap pi", timeout);
    let start = Instant::now();
    tui.enter().unwrap();
    let switched = tui.wait_for_text("hotswap sealed", timeout);
    tui.wait_for_text("morpheus -> pi", timeout);
    tui.wait_for_text("verbatim msgs", timeout);
    quit_pane(&mut tui);
    println!(
        "{}",
        json!({
            "dispatch_tool_to_worker_request_ms": worker.duration_since(sent).as_millis(),
            "swap_to_sealed_handoff_ms": switched.duration_since(start).as_millis(),
        })
    );
}

/// Measure real body scans separately from the path-only sidechain filter.
/// The marker lives in an assistant message, outside title/excerpt metadata.
#[test]
#[ignore = "release search scaling report; run explicitly with --ignored"]
fn primary_session_body_search() {
    let binary = release_binary();
    let ws = release_workspace("perf-primary", &binary);
    let project = ws.home.join(".claude/projects/primaries");
    std::fs::create_dir_all(&project).unwrap();
    let mut report = serde_json::Map::new();
    let mut seeded = 0;
    for count in [100, 1_000, 10_000] {
        for index in seeded..count {
            let answer = if index == 0 {
                "unique-body-marker"
            } else {
                "ordinary reply"
            };
            let content = format!(
                "{}\n{}\n",
                json!({"type":"user","message":{"role":"user","content":"open project"}}),
                json!({"type":"assistant","message":{"role":"assistant","content":answer}})
            );
            std::fs::write(project.join(format!("primary-{index}.jsonl")), content).unwrap();
        }
        seeded = count;
        let mut command = Command::new(&binary);
        ws.apply_env(&mut command);
        command.arg("--dir").arg(&ws.dir).args([
            "--json",
            "sessions",
            "search",
            "harness:claude unique-body-marker",
        ]);
        let started = Instant::now();
        let output = command.output().expect("primary session search");
        let elapsed = started.elapsed();
        assert!(output.status.success(), "{output:?}");
        let result = support::json_stdout(&output);
        assert_eq!(result["complete"], true, "{result}");
        assert!(result["scanned"].as_u64().unwrap() >= count);
        assert_eq!(result["total"], 1);
        assert_eq!(result["sessions"][0]["id"], "primary-0");
        report.insert(
            format!("primary_body_search_{count}_ms"),
            json!(elapsed.as_millis()),
        );
    }
    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    std::fs::remove_dir_all(project).unwrap();
}
