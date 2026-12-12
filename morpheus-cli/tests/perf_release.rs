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

fn spawn_pane(ws: &TestWorkspace, binary: &Path, args: &[&str]) -> PtySession {
    let mut argv = vec![
        "--dir".to_string(),
        ws.dir.display().to_string(),
        "pane".to_string(),
    ];
    argv.extend(args.iter().map(|arg| arg.to_string()));
    PtySession::spawn(binary, &argv, &ws.dir, &ws.envs(), 42, 140).expect("spawn pane")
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

fn write_session(state: &Path, host: &str, tab: &str, rows: &[(&str, String)]) {
    let logs = state.join("logs");
    let transcripts = state.join("transcripts");
    std::fs::create_dir_all(&logs).expect("logs");
    std::fs::create_dir_all(&transcripts).expect("transcripts");
    std::fs::write(
        logs.join(format!("{host}-{tab}.jsonl")),
        "{\"seq\":1,\"kind\":\"RequestShaped\",\"request_id\":\"req_perf\",\"harness\":\"morpheus\"}\n",
    )
    .expect("ledger");
    let body: String = rows
        .iter()
        .map(|(role, text)| format!("{}\n", serde_json::json!({"role": role, "text": text})))
        .collect();
    std::fs::write(transcripts.join(format!("{host}-{tab}.jsonl")), body).expect("transcript");
}

#[test]
#[ignore = "release performance report; run explicitly with --ignored"]
fn release_metrics() {
    let binary = release_binary();
    let ws = TestWorkspace::new("perf-release");
    ws.init();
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
    std::thread::sleep(Duration::from_millis(1500));
    let idle_rss = rss_kib(tui.pid());
    let idle_children = support::descendant_count(tui.pid());
    report.insert(
        "startup_first_frame_ms".into(),
        json!(first_frame.as_millis() as u64),
    );
    report.insert("input_echo_ms".into(), json!(echo.as_millis() as u64));
    report.insert("idle_rss_kib".into(), json!(idle_rss));
    report.insert("idle_child_processes".into(), json!(idle_children));
    tui.write_text("/quit").expect("quit");
    tui.enter().expect("enter");
    let _ = tui.wait_for_exit(Duration::from_secs(20));
    report.insert("peak_child_rss_kib".into(), json!(peak_child_rss_kib()));

    // --- Dispatch and first-token-to-screen --------------------------------
    let provider = FakeProvider::start(|body, _index| {
        let is_model_call = body.get("messages").is_some();
        if is_model_call {
            vec![
                Chunk::Delay(Duration::from_millis(300)),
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
    let entered = Instant::now();
    turn.write_text("measure dispatch").expect("type");
    turn.enter().expect("enter");
    assert!(
        provider.wait_for_requests(1, Duration::from_secs(20)),
        "provider never received the shaped request"
    );
    let dispatch = entered.elapsed();
    turn.wait_for_text("PERF-FIRST-TOKEN", Duration::from_secs(20));
    let first_token_screen = entered.elapsed();
    report.insert(
        "enter_to_provider_dispatch_ms".into(),
        json!(dispatch.as_millis() as u64),
    );
    report.insert(
        "provider_first_token_to_screen_ms".into(),
        json!(first_token_screen.as_millis() as u64),
    );
    report.insert(
        "first_token_morpheus_overhead_ms".into(),
        json!(first_token_screen
            .saturating_sub(dispatch)
            .saturating_sub(Duration::from_millis(300))
            .as_millis() as u64),
    );
    turn.write_text("/quit").expect("quit");
    turn.enter().expect("enter");
    let _ = turn.wait_for_exit(Duration::from_secs(20));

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
    for ch in "child-only-042".chars() {
        search.write_text(&ch.to_string()).expect("query");
    }
    search.wait_for_text("CHILD-ONLY-042", Duration::from_secs(20));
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
    search.write_text("/quit").expect("quit");
    search.enter().expect("enter");
    let _ = search.wait_for_exit(Duration::from_secs(20));

    // --- Large conversation replay -----------------------------------------
    let long_rows: Vec<(&str, String)> = (0..3_000)
        .map(|index| {
            (
                if index % 2 == 0 { "user" } else { "assistant" },
                format!("ZZLONG-CONVERSATION-{index:05} some ordinary text that renders"),
            )
        })
        .collect();
    write_session(&state, host, "long-conversation", &long_rows);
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
    replay.write_text("/quit").expect("quit");
    replay.enter().expect("enter");
    let _ = replay.wait_for_exit(Duration::from_secs(20));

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
        assert!(number("child_dispatch_median_ms") < 500, "{value:#}");
        if let Some(rss) = value["idle_rss_kib"].as_u64() {
            assert!(rss < 150_000, "idle RSS {rss} KiB");
        }
        assert_eq!(value["idle_child_processes"], 0, "{value:#}");
    }
}
