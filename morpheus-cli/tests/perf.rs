//! Lightspeed measurements. Ignored by default; run explicitly:
//!
//! ```text
//! cargo test -p morpheus-cli --test perf -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Set `MORPHEUS_PERF_BUDGETS=1` to turn the reference budgets into assertions.
//! The numbers are wall-clock on the current machine; treat them as a regression
//! signal, not an absolute promise.

use serde_json::json;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "morpheus-perf-{label}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn binary() -> PathBuf {
    std::env::var_os("MORPHEUS_PERF_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_morpheus")))
}

fn base(dir: &Path) -> Command {
    let mut command = Command::new(binary());
    command
        .arg("--dir")
        .arg(dir)
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        // A benchmark must not depend on the operator's real harness configs,
        // MCP servers or model cache: the same workspace must produce the same
        // numbers on any machine.
        .env("HOME", dir.join(".home"))
        .env("XDG_CONFIG_HOME", dir.join(".xdg-config"))
        .env("XDG_DATA_HOME", dir.join(".xdg-data"))
        .env("XDG_CACHE_HOME", dir.join(".xdg-cache"))
        .env("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY", "1")
        .env_remove("MORPHEUS_PROFILE");
    command
}

fn median(values: &mut [u64]) -> u64 {
    values.sort_unstable();
    values[values.len() / 2]
}

fn p95(values: &mut [u64]) -> u64 {
    values.sort_unstable();
    let index = ((values.len() as f64 * 0.95).ceil() as usize).saturating_sub(1);
    values[index.min(values.len() - 1)]
}

fn status_once(dir: &Path) -> u64 {
    let started = Instant::now();
    let output = base(dir)
        .args(["--json", "status"])
        .output()
        .expect("spawn status");
    let elapsed = started.elapsed().as_millis() as u64;
    assert!(
        output.status.success(),
        "status failed: {}",
        stderr(&output)
    );
    elapsed
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn drain_request(stream: &mut TcpStream) -> bool {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = stream.read(&mut chunk).unwrap_or(0);
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(header_end) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&buf[..header_end]);
            let length = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|value| value.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            if buf.len() >= header_end + 4 + length {
                break;
            }
        }
    }
    !buf.is_empty()
}

/// A local OpenAI-compatible SSE endpoint that answers every request with
/// `bench-ok` after a short, fixed delay.
fn spawn_mock_provider() -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock provider");
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            if !drain_request(&mut stream) {
                continue;
            }
            std::thread::sleep(Duration::from_millis(20));
            let body = concat!(
                "data: {\"id\":\"perf\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"perf\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"bench-ok\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"perf\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"perf\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (format!("http://{addr}/v1"), handle)
}

/// Run one local turn and return (first content ms, total ms).
fn turn_once(dir: &Path, base_url: &str) -> (u64, u64) {
    let started = Instant::now();
    let mut child = base(dir)
        .args([
            "run",
            "--role",
            "free",
            "--harness",
            "morpheus",
            "--provider",
            "custom",
            "--base-url",
            base_url,
            "--model",
            "perf-model",
            "hi",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn turn");
    let mut stdout = child.stdout.take().expect("stdout");
    let mut stderr = child.stderr.take().expect("stderr");
    let stderr_thread = std::thread::spawn(move || {
        let mut sink = String::new();
        let _ = stderr.read_to_string(&mut sink);
        sink
    });

    let mut seen = Vec::new();
    let mut first = None;
    let mut chunk = [0u8; 2048];
    loop {
        let read = stdout.read(&mut chunk).unwrap_or(0);
        if read == 0 {
            break;
        }
        seen.extend_from_slice(&chunk[..read]);
        if first.is_none()
            && seen
                .windows(b"bench-ok".len())
                .any(|window| window == b"bench-ok")
        {
            first = Some(started.elapsed().as_millis() as u64);
        }
    }
    let status = child.wait().expect("wait turn");
    let total = started.elapsed().as_millis() as u64;
    let err = stderr_thread.join().unwrap_or_default();
    assert!(
        status.success(),
        "turn failed: {err}\n{}",
        String::from_utf8_lossy(&seen)
    );
    (
        first.expect("turn exited without the provider's first content"),
        total,
    )
}

/// Answer every request with one non-streaming JSON card after a fixed delay.
fn spawn_mock_card_provider() -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock card provider");
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            if !drain_request(&mut stream) {
                continue;
            }
            std::thread::sleep(Duration::from_millis(20));
            let content = "{\"summary\":\"perf card\",\"body\":\"a deterministic check passed\"}";
            let body = json!({
                "id": "perf",
                "object": "chat.completion",
                "created": 0,
                "model": "perf",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": content},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    (format!("http://{addr}/v1"), handle)
}

/// A workspace with one Marked row already in the ledger.
fn marked_workspace(label: &str) -> PathBuf {
    let dir = temp_dir(label);
    let output = base(&dir).args(["init"]).output().expect("init");
    assert!(output.status.success(), "init failed: {}", stderr(&output));
    let artifact = dir.join("artifact.txt");
    std::fs::write(&artifact, b"hello").unwrap();
    let output = base(&dir)
        .args([
            "--json",
            "verify",
            "hash",
            "--task",
            "perf",
            "--claim",
            "artifact is hello",
            "--artifact",
            artifact.to_str().unwrap(),
            "--expected",
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
        ])
        .output()
        .expect("verify");
    assert!(
        output.status.success(),
        "verify failed: {}",
        stderr(&output)
    );
    dir
}

/// Process start -> card written, deterministic (no network).
fn learn_once(dir: &Path) -> u64 {
    let started = Instant::now();
    let output = base(dir)
        .args(["--json", "learn"])
        .output()
        .expect("spawn learn");
    let elapsed = started.elapsed().as_millis() as u64;
    assert!(output.status.success(), "learn failed: {}", stderr(&output));
    elapsed
}

/// The same, with one JSON round trip to a local mock model.
fn learn_model_once(dir: &Path, base_url: &str) -> u64 {
    let started = Instant::now();
    let output = base(dir)
        .args([
            "--json",
            "learn",
            "--model",
            "perf-model",
            "--provider",
            "custom",
            "--base-url",
            base_url,
        ])
        .output()
        .expect("spawn model learn");
    let elapsed = started.elapsed().as_millis() as u64;
    assert!(
        output.status.success(),
        "model learn failed: {}",
        stderr(&output)
    );
    elapsed
}

#[cfg(target_os = "linux")]
fn peak_rss_kb() -> Option<u64> {
    unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) == 0 {
            Some(usage.ru_maxrss as u64)
        } else {
            None
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn peak_rss_kb() -> Option<u64> {
    None
}

#[test]
#[ignore = "lightspeed report; run explicitly with --ignored"]
fn lightspeed_report() {
    let dir = temp_dir("report");
    // Report the first launch separately from fresh processes on a warm store.
    let cold_status = status_once(&dir);
    let mut statuses = Vec::new();
    for _ in 0..7 {
        statuses.push(status_once(&dir));
    }
    let status_median = median(&mut statuses.clone());
    let status_p95 = p95(&mut statuses.clone());

    let (base_url, provider) = spawn_mock_provider();
    // First turn populates the MCP tool-schema cache; later turns must not
    // spawn servers just to list tools.
    let (cold_first, _cold_total) = turn_once(&dir, &base_url);
    let mut firsts = Vec::new();
    let mut totals = Vec::new();
    for _ in 0..3 {
        let (first, total) = turn_once(&dir, &base_url);
        firsts.push(first);
        totals.push(total);
    }
    drop(provider);

    // Learn: deterministic card vs one mock model round trip (~20 ms mock).
    let learn_dir = marked_workspace("learn");
    let mut learns = Vec::new();
    for _ in 0..7 {
        learns.push(learn_once(&learn_dir));
    }
    let (card_url, card_provider) = spawn_mock_card_provider();
    let mut model_learns = Vec::new();
    for _ in 0..5 {
        model_learns.push(learn_model_once(&learn_dir, &card_url));
    }
    drop(card_provider);
    let _ = std::fs::remove_dir_all(learn_dir);

    let report = json!({
        "status_cold_ms": cold_status,
        "status_median_ms": status_median,
        "status_p95_ms": status_p95,
        "status_max_ms": statuses.iter().copied().max(),
        "cold_first_content_ms": cold_first,
        "first_content_ms": median(&mut firsts.clone()),
        "first_content_p95_ms": p95(&mut firsts.clone()),
        "turn_total_ms": median(&mut totals.clone()),
        "turn_total_p95_ms": p95(&mut totals.clone()),
        "learn_deterministic_ms": median(&mut learns.clone()),
        "learn_deterministic_p95_ms": p95(&mut learns.clone()),
        "learn_model_mock_ms": median(&mut model_learns.clone()),
        "learn_model_mock_p95_ms": p95(&mut model_learns.clone()),
        "peak_rss_kb": peak_rss_kb(),
        "budgets": {
            "status_cold_ms": 1000,
            "status_median_ms": 1000,
            "cold_first_content_ms": 3000,
            "first_content_ms": 1000,
            "turn_total_ms": 2000,
            "learn_deterministic_ms": 500,
            "peak_rss_kb": 150_000
        }
    });
    println!("{}", serde_json::to_string_pretty(&report).unwrap());

    if std::env::var("MORPHEUS_PERF_BUDGETS").ok().as_deref() == Some("1") {
        assert!(cold_status < 1000, "cold status {cold_status}ms");
        assert!(status_median < 1000, "status median {status_median}ms");
        assert!(cold_first < 3000, "cold first content {cold_first}ms");
        assert!(
            report["first_content_ms"].as_u64().unwrap_or(u64::MAX) < 1000,
            "first content {}ms",
            report["first_content_ms"]
        );
        assert!(
            report["turn_total_ms"].as_u64().unwrap_or(u64::MAX) < 2000,
            "turn total {}ms",
            report["turn_total_ms"]
        );
        let learn_ms = report["learn_deterministic_ms"]
            .as_u64()
            .unwrap_or(u64::MAX);
        assert!(learn_ms < 500, "deterministic learn {learn_ms}ms");
        if let Some(rss) = report["peak_rss_kb"].as_u64() {
            assert!(rss < 150_000, "peak RSS {rss} KiB");
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}
