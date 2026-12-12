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

    let mut command = ws.command();
    ws.with_bin_on_path(&mut command);
    let output = command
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
    let profile = ws
        .read("profiles/implementer.toml")
        .replace("harness = \"reasonix\"", "harness = \"claude\"")
        .replace("model = \"deepseek-v4.1-pro\"", "model = \"stale-model\"");
    ws.write("profiles/implementer.toml", &profile);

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
