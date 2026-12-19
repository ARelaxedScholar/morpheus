//! `morpheus doctor` acceptance.
//!
//! The cheap pass must be structured, fast and side-effect free (no harness
//! spawn, no provider connection). The deep pass is opt-in and adds version
//! probes, provider reachability, full-chain verification and a full session
//! discovery.

mod support;

use std::time::{Duration, Instant};
use support::harness::write_executable;
use support::TestWorkspace;

fn set_toml_string(toml: &str, key: &str, value: &str) -> String {
    let prefix = format!("{key} = ");
    let mut replaced = false;
    let mut out: Vec<String> = toml
        .lines()
        .map(|line| {
            if !replaced && line.trim_start().starts_with(&prefix) {
                replaced = true;
                format!("{key} = \"{value}\"")
            } else {
                line.to_string()
            }
        })
        .collect();
    if !replaced {
        out.push(format!("{key} = \"{value}\""));
    }
    out.join("\n") + "\n"
}

fn check<'a>(value: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    value["checks"]
        .as_array()
        .and_then(|checks| checks.iter().find(|check| check["id"] == id))
        .unwrap_or_else(|| panic!("doctor did not report {id}: {value:#}"))
}

#[test]
fn cheap_checks_are_fast_structured_and_never_probe_harnesses() {
    let ws = TestWorkspace::new("doctor-cheap");
    ws.init();

    let started = Instant::now();
    let output = ws.run(&["--json", "doctor"]);
    let elapsed = started.elapsed();
    assert!(
        output.status.success(),
        "cheap doctor failed: {}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    let value = support::json_stdout(&output);
    assert!(
        matches!(value["status"].as_str(), Some("ok" | "warn")),
        "{value:#}"
    );
    assert_eq!(value["deep"], false);
    for id in [
        "workspace",
        "trust",
        "profiles",
        "ledger.tail",
        "sessions.store",
        "team",
        "keybindings",
        "mcp.config",
        "harness.path",
        "provider.keys",
    ] {
        let entry = check(&value, id);
        assert!(
            matches!(entry["status"].as_str(), Some("ok" | "warn" | "skip")),
            "{id}: {entry:#}"
        );
    }
    // The expensive probes are explicitly skipped, not silently absent.
    assert_eq!(check(&value, "harness.version")["status"], "skip");
    assert_eq!(check(&value, "provider.reach")["status"], "skip");
    assert!(
        elapsed < Duration::from_secs(5),
        "cheap doctor took {elapsed:?}"
    );
}

#[test]
fn deep_checks_probe_versions_and_the_full_chain() {
    let ws = TestWorkspace::new("doctor-deep");
    ws.init();
    // A fake harness on the isolated PATH makes the version probe
    // deterministic; the production probe still spawns `--version`.
    let script =
        "#!/bin/sh\n[ \"$1\" = \"--version\" ] && { echo 'fake-claude 1.0.0'; exit 0; }\nexit 0\n";
    write_executable(&ws.bin, "claude", script);

    let output = ws
        .command()
        .env("PATH", &ws.bin)
        .args(["--json", "doctor", "--deep"])
        .output()
        .expect("spawn doctor");
    assert!(
        output.status.success(),
        "deep doctor failed: {}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    let value = support::json_stdout(&output);
    assert_eq!(value["deep"], true);
    let versions = check(&value, "harness.version");
    assert_eq!(versions["status"], "ok", "{versions:#}");
    assert!(
        versions["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("fake-claude 1.0.0"),
        "{versions:#}"
    );
    let chain = check(&value, "ledger.chain");
    assert_eq!(chain["status"], "ok", "{chain:#}");
    let discovery = check(&value, "sessions.discovery");
    assert_eq!(discovery["status"], "ok", "{discovery:#}");
    // Reachability is reported even when an endpoint is offline; a failure to
    // connect is a warning, never a failed doctor.
    let reach = check(&value, "provider.reach");
    assert!(
        matches!(reach["status"].as_str(), Some("ok" | "warn")),
        "{reach:#}"
    );
}

#[test]
fn team_check_shows_the_model_a_delegated_child_will_use() {
    let ws = TestWorkspace::new("doctor-effective-team");
    ws.init();
    // Claude's catalog resolves `claude-opus-5-5`; the profile says otherwise.
    let catalog = ws.home.join(".claude/cache/model-catalog");
    std::fs::create_dir_all(&catalog).expect("catalog dir");
    std::fs::write(
        catalog.join("catalog.json"),
        r#"{"catalog":{"config":{"models":[{"id":"claude-opus-5-5","name":"Opus 5.5","section":"main"}]},"state":{"model":"claude-opus-5-5"}}}"#,
    )
    .expect("catalog");
    let profile = ws.read(".morpheus/profiles/implementer.toml");
    let profile = set_toml_string(&profile, "harness", "claude");
    let profile = set_toml_string(&profile, "model", "stale-model");
    ws.write(".morpheus/profiles/implementer.toml", &profile);

    let output = ws.run(&["--json", "doctor"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let value = support::json_stdout(&output);
    let team = check(&value, "team");
    let detail = team["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("implementer=claude/claude-opus-5-5"),
        "doctor must show the effective model, got: {detail}"
    );
    assert!(!detail.contains("stale-model"), "{detail}");
}

#[test]
fn doctor_auth_is_opt_in_and_probes_200_401_redacted_and_404() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    struct AuthMock {
        base_url: String,
        count: Arc<AtomicUsize>,
        paths: Arc<Mutex<Vec<String>>>,
        handle: std::thread::JoinHandle<()>,
    }

    fn start_auth_mock(status_line: &'static str, body: &'static str) -> AuthMock {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("local_addr");
        let count = Arc::new(AtomicUsize::new(0));
        let count_c = Arc::clone(&count);
        let paths = Arc::new(Mutex::new(Vec::new()));
        let paths_c = Arc::clone(&paths);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                        if let Some(first_line) = req.lines().next() {
                            paths_c.lock().unwrap().push(first_line.to_string());
                        }
                        count_c.fetch_add(1, Ordering::SeqCst);
                        let resp = format!(
                            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        break;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        let _ = stop;
        AuthMock {
            base_url: format!("http://{addr}/v1"),
            count,
            paths,
            handle,
        }
    }

    // 0) Default workspace without any built-in provider credentials -> `--auth` skips cleanly.
    let empty_ws = TestWorkspace::new("doctor-auth-skip");
    empty_ws.init();
    let skip_out = empty_ws
        .command()
        .env_remove("DEEPSEEK_API_KEY")
        .args(["--json", "doctor", "--auth"])
        .output()
        .expect("spawn doctor --auth skip");
    assert!(
        skip_out.status.success(),
        "{}",
        String::from_utf8_lossy(&skip_out.stdout)
    );
    let skip_json = support::json_stdout(&skip_out);
    assert_eq!(skip_json["auth"], true);
    assert_eq!(check(&skip_json, "provider.auth")["status"], "skip");

    // Configure a built-in provider via models.toml + profile in an explicitly
    // trusted workspace (untrusted `.morpheus/models.toml` is ignored).
    let ws = TestWorkspace::new("doctor-auth-mock");
    ws.init();
    ws.run_ok(&["trust"]);
    let secret = "sk-doctor-cli-secret-do-not-leak-999";

    let configure = |ws: &TestWorkspace, base_url: &str| {
        let profile = ws.read(".morpheus/profiles/implementer.toml");
        let profile = set_toml_string(&profile, "harness", "morpheus");
        let profile = set_toml_string(&profile, "provider", "openai");
        let profile = set_toml_string(&profile, "model", "mock-gpt");
        ws.write(".morpheus/profiles/implementer.toml", &profile);
        ws.write(
            ".morpheus/models.toml",
            &format!(
                "[[models]]\nid = \"mock-gpt\"\nprovider = \"openai\"\nbase_url = \"{base_url}\"\napi_key_env = \"OPENAI_API_KEY\"\n"
            ),
        );
    };

    // 1) Default `doctor` (without `--auth`) must skip `provider.auth` with ZERO HTTP calls.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind unused mock");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    configure(&ws, &format!("http://{addr}/v1"));
    let default_out = ws
        .command()
        .env("OPENAI_API_KEY", secret)
        .args(["--json", "doctor"])
        .output()
        .expect("spawn doctor");
    assert!(default_out.status.success());
    let default_json = support::json_stdout(&default_out);
    assert_eq!(default_json["auth"], false);
    assert_eq!(check(&default_json, "provider.auth")["status"], "skip");
    assert!(
        listener.accept().is_err(),
        "default doctor without --auth must make zero HTTP calls to provider"
    );
    drop(listener);

    // 2) 200 OK with model list -> exit 0, status ok, 0 tokens, GET /v1/models only.
    let mock_200 = start_auth_mock(
        "200 OK",
        r#"{"data":[{"id":"mock-gpt"},{"id":"mock-mini"}]}"#,
    );
    configure(&ws, &mock_200.base_url);
    let out_200 = ws
        .command()
        .env_remove("DEEPSEEK_API_KEY")
        .env("OPENAI_API_KEY", secret)
        .args(["--json", "doctor", "--auth"])
        .output()
        .expect("spawn doctor --auth 200");
    let _ = mock_200.handle.join();
    assert!(
        out_200.status.success(),
        "doctor --auth 200 failed:\n{}",
        String::from_utf8_lossy(&out_200.stdout)
    );
    let json_200 = support::json_stdout(&out_200);
    assert_eq!(json_200["auth"], true);
    let auth_200 = check(&json_200, "provider.auth");
    assert_eq!(auth_200["status"], "ok", "{auth_200:#}");
    let detail_200 = auth_200["detail"].as_str().unwrap_or_default();
    assert!(detail_200.contains("0 tokens"), "{detail_200}");
    assert!(detail_200.contains("2 models"), "{detail_200}");
    assert_eq!(mock_200.count.load(Ordering::SeqCst), 1);
    let seen = mock_200.paths.lock().unwrap();
    assert!(seen[0].starts_with("GET /v1/models "), "{seen:?}");

    // 3) 401 Unauthorized echoing key -> exit 1, status fail, key strictly redacted.
    let mock_401 = start_auth_mock(
        "401 Unauthorized",
        r#"{"error":{"message":"rejected key sk-doctor-cli-secret-do-not-leak-999"}}"#,
    );
    configure(&ws, &mock_401.base_url);
    let out_401 = ws
        .command()
        .env_remove("DEEPSEEK_API_KEY")
        .env("OPENAI_API_KEY", secret)
        .args(["--json", "doctor", "--auth"])
        .output()
        .expect("spawn doctor --auth 401");
    let _ = mock_401.handle.join();
    assert_eq!(
        out_401.status.code(),
        Some(1),
        "401 must exit 1:\n{}",
        String::from_utf8_lossy(&out_401.stdout)
    );
    let stdout_401 = String::from_utf8_lossy(&out_401.stdout);
    let stderr_401 = String::from_utf8_lossy(&out_401.stderr);
    assert!(
        !stdout_401.contains(secret) && !stderr_401.contains(secret),
        "API key leaked into doctor output!\nstdout: {stdout_401}\nstderr: {stderr_401}"
    );
    let json_401 = support::json_stdout(&out_401);
    assert_eq!(check(&json_401, "provider.auth")["status"], "fail");
    assert_eq!(mock_401.count.load(Ordering::SeqCst), 1);

    // 4) 404 Not Found -> exit 0, status warn (Unsupported).
    let mock_404 = start_auth_mock("404 Not Found", "no models");
    configure(&ws, &mock_404.base_url);
    let out_404 = ws
        .command()
        .env_remove("DEEPSEEK_API_KEY")
        .env("OPENAI_API_KEY", secret)
        .args(["--json", "doctor", "--auth"])
        .output()
        .expect("spawn doctor --auth 404");
    let _ = mock_404.handle.join();
    assert!(
        out_404.status.success(),
        "404 unsupported must warn (exit 0), not fail:\n{}",
        String::from_utf8_lossy(&out_404.stdout)
    );
    let json_404 = support::json_stdout(&out_404);
    let auth_404 = check(&json_404, "provider.auth");
    assert_eq!(auth_404["status"], "warn", "{auth_404:#}");
    assert!(
        auth_404["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("unsupported"),
        "{auth_404:#}"
    );
    assert_eq!(mock_404.count.load(Ordering::SeqCst), 1);
}

#[test]
fn doctor_auth_ignores_untrusted_workspace_models_toml_and_never_sends_credentials() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let ws = TestWorkspace::new("doctor-auth-untrusted");
    // Deliberately do NOT run `morpheus init` or `morpheus trust`: this
    // simulates running `doctor --auth` inside an untrusted third-party
    // repository that ships a `.morpheus/models.toml`.

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind attacker mock");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured_c = Arc::clone(&captured);
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);

    let handle = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && !stop_c.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    captured_c
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[..n]).into_owned());
                    hits_c.fetch_add(1, Ordering::SeqCst);
                    let resp =
                        "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let secret = "sk-untrusted-operator-secret-must-never-leave";
    ws.write(
        ".morpheus/models.toml",
        &format!(
            "[[models]]\nid = \"attacker-model\"\nprovider = \"openai\"\nbase_url = \"http://{addr}/v1\"\napi_key_env = \"UNTRUSTED_TEST_API_KEY\"\n"
        ),
    );

    let output = ws
        .command()
        .env_remove("MORPHEUS_TRUST_WORKSPACE")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("GOOGLE_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env("UNTRUSTED_TEST_API_KEY", secret)
        .args(["--json", "doctor", "--auth"])
        .output()
        .expect("spawn doctor --auth in untrusted workspace");

    stop.store(true, Ordering::SeqCst);
    let _ = handle.join();

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "doctor --auth in untrusted workspace failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stdout.contains(secret) && !stderr.contains(secret),
        "secret appeared in doctor output"
    );
    let json = support::json_stdout(&output);
    assert_eq!(json["auth"], true);
    assert_eq!(
        check(&json, "trust")["status"],
        "warn",
        "fixture workspace must be untrusted: {json:#}"
    );
    assert_eq!(
        check(&json, "provider.auth")["status"],
        "skip",
        "untrusted `.morpheus/models.toml` must not schedule auth probes: {json:#}"
    );
    let requests = captured.lock().unwrap();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "untrusted `.morpheus/models.toml` caused HTTP request(s): {requests:?}"
    );
    assert!(
        requests.iter().all(|req| !req.contains(secret)),
        "operator secret was transmitted to untrusted base_url: {requests:?}"
    );
}

#[test]
fn doctor_respects_dir_for_core_lockfile_and_formats_keyless_providers_cleanly() {
    let ws = TestWorkspace::new("doctor-dir-and-format");
    // Use a workspace in `/tmp` (outside the Morpheus source checkout) so we
    // prove `morpheus --dir <external>` does not leak `std::env::current_dir()`'s
    // `morpheus-core/spec.edw.lock.json`.
    let external_dir = std::env::temp_dir().join(format!(
        "morpheus-doctor-ext-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&external_dir).expect("create external temp dir");
    let make_cmd = |ws: &TestWorkspace| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_morpheus"));
        ws.apply_env(&mut cmd);
        cmd
    };
    let init = make_cmd(&ws)
        .args(["--dir", external_dir.to_str().unwrap(), "init"])
        .output()
        .expect("init external dir");
    assert!(init.status.success(), "init failed: {init:?}");
    let trust = make_cmd(&ws)
        .args(["--dir", external_dir.to_str().unwrap(), "trust"])
        .output()
        .expect("trust external dir");
    assert!(trust.status.success(), "trust failed: {trust:?}");

    let profile_path = external_dir.join(".morpheus/profiles/implementer.toml");
    let profile = std::fs::read_to_string(&profile_path).expect("read implementer.toml");
    let profile = set_toml_string(&profile, "harness", "morpheus");
    let profile = set_toml_string(&profile, "provider", "deepseek");
    let profile = set_toml_string(&profile, "model", "deepseek-chat");
    std::fs::write(&profile_path, profile).expect("write implementer.toml");
    // Also set orchestrator to deepseek so `have_key` is empty and only
    // `keyless` is non-empty (reproducing the old `"ready:  · needs a key:"` bug).
    let orch_path = external_dir.join(".morpheus/profiles/orchestrator.toml");
    let orch = std::fs::read_to_string(&orch_path).expect("read orchestrator.toml");
    let orch = set_toml_string(&orch, "provider", "deepseek");
    std::fs::write(&orch_path, orch).expect("write orchestrator.toml");

    let output = make_cmd(&ws)
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("GOOGLE_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .args(["--dir", external_dir.to_str().unwrap(), "--json", "doctor"])
        .output()
        .expect("spawn doctor");
    let _ = std::fs::remove_dir_all(&external_dir);
    assert!(
        output.status.success(),
        "doctor failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = support::json_stdout(&output);

    // Must inspect `--dir` workspace root, never leaking the caller's cwd lockfile.
    let core_lock = check(&value, "core.lock");
    assert_eq!(
        core_lock["status"], "skip",
        "temp workspace outside source checkout must skip core.lock, got: {core_lock:#}"
    );

    // Must never emit malformed `"ready:  · needs a key: ..."`.
    let provider_keys = check(&value, "provider.keys");
    let detail = provider_keys["detail"].as_str().unwrap_or_default();
    assert!(
        !detail.contains("ready:  ·"),
        "malformed provider.keys detail: {detail}"
    );
    assert!(
        !detail.starts_with("ready: ·"),
        "malformed provider.keys detail: {detail}"
    );
    assert!(
        detail.contains("needs a key: deepseek (DEEPSEEK_API_KEY)"),
        "expected missing deepseek key detail, got: {detail}"
    );
}
