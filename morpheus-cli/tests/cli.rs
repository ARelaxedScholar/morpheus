//! Black-box tests for the `morpheus` binary.
//!
//! Every test gets a fresh workspace. Nothing here reaches a real model: runs
//! are gated previews or typed refusals, and verification is deterministic.

mod support;

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

const HELLO_SHA256: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let unique = format!(
        "morpheus-cli-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn base(dir: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_morpheus"));
    command
        .arg("--dir")
        .arg(dir)
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        // Keep every test's profile store inside its own temp workspace so the
        // suite never touches the real XDG profile directory and tests cannot
        // see each other's ledger, cards, or sessions.
        .env("HOME", dir.join(".home"))
        .env("XDG_CONFIG_HOME", dir.join(".xdg-config"))
        .env("XDG_DATA_HOME", dir.join(".xdg-data"))
        .env("XDG_CACHE_HOME", dir.join(".xdg-cache"))
        .env_remove("MORPHEUS_PROFILE")
        .env_remove("CODEX_HOME");
    command
}

fn profile_state_dir(dir: &Path) -> PathBuf {
    dir.join(".xdg-data")
        .join("morpheus")
        .join("profiles")
        .join("default")
}

fn run(dir: &Path, args: &[&str]) -> Output {
    base(dir).args(args).output().expect("spawn morpheus")
}

fn run_json(dir: &Path, args: &[&str]) -> Output {
    base(dir)
        .arg("--json")
        .args(args)
        .output()
        .expect("spawn morpheus")
}

fn run_with_stdin(dir: &Path, args: &[&str], input: &str) -> Output {
    let mut child = base(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn morpheus");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().expect("wait morpheus")
}

fn json_of(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout was not JSON: {error}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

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

fn ledger_rows(dir: &Path) -> Vec<Value> {
    let output = run_json(dir, &["ledger", "tail", "-n", "100"]);
    assert!(
        output.status.success(),
        "ledger tail failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    json_of(&output)["rows"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[test]
fn init_creates_profiles_and_workspace_layout() {
    let dir = temp_dir("init");
    let output = run(&dir, &["init"]);
    assert!(output.status.success(), "{}", stdout(&output));
    let text = stdout(&output);
    assert!(text.contains("[MORPHEUS] initialized"));
    assert!(text.contains("profiles"));

    for role in [
        "orchestrator",
        "implementer",
        "reviewer",
        "verifier",
        "free",
    ] {
        assert!(
            dir.join(".morpheus")
                .join("profiles")
                .join(format!("{role}.toml"))
                .is_file(),
            "missing profile {role}"
        );
    }
    assert!(
        !dir.join("profiles").exists(),
        "morpheus init must not pollute repo root with profiles/"
    );
    for sub in ["logs", "cards", "handles", ".morpheus"] {
        assert!(
            profile_state_dir(&dir).join(sub).is_dir(),
            "missing directory {sub}"
        );
    }
    assert!(!text.contains('\x1b'), "piped output must not contain ANSI");

    // Re-running is non-destructive.
    let again = run_json(&dir, &["init"]);
    assert!(again.status.success());
    let value = json_of(&again);
    assert_eq!(value["status"], "initialized");
    assert_eq!(value["profiles"]["kept_existing"], true);
    assert_eq!(value["profiles"]["count"], 5);
}

#[test]
fn status_reports_workspace_harnesses_profiles_and_chain() {
    let dir = temp_dir("status");
    assert!(run(&dir, &["init"]).status.success());

    let output = run_json(&dir, &["status"]);
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["status"], "ok");
    let tab = value["tab"].as_str().unwrap_or_default();
    assert_ne!(
        tab, "main",
        "a fresh workspace must not resume the shared main tab"
    );
    assert!(
        tab.starts_with("morpheus-cli-status-"),
        "unexpected tab {tab}"
    );
    assert!(value["workspace"]
        .as_str()
        .unwrap()
        .contains("morpheus-cli-status"));
    assert_eq!(value["profiles"].as_array().unwrap().len(), 5);
    let harnesses = value["harnesses"].as_array().unwrap();
    for name in [
        "reasonix", "morpheus", "claude", "codex", "agy", "pi", "opencode",
    ] {
        assert!(
            harnesses.iter().any(|harness| harness["name"] == name),
            "missing harness {name}"
        );
    }
    // Built-in manifests must appear without a second hardcoded list.
    assert!(harnesses
        .iter()
        .any(|harness| harness["name"] == "qwen-code"));
    let builtin = value["harnesses"]
        .as_array()
        .unwrap()
        .iter()
        .find(|harness| harness["name"] == "morpheus")
        .expect("built-in morpheus harness");
    assert_eq!(builtin["builtin"], true);
    assert_eq!(builtin["found"], true);
    assert_eq!(builtin["adapter_tier"], "wire_overlay");
    assert_eq!(value["ledger"]["chain_ok"], true);
    assert_eq!(value["ledger"]["rows"], 0);
    assert_eq!(value["cards"], 0);
    assert!(!stdout(&output).contains('\x1b'));
}

#[test]
fn status_shows_the_builtin_harness_with_zero_external_installs() {
    let dir = temp_dir("builtin-status");
    let output = run(&dir, &["status"]);
    assert!(output.status.success(), "{}", stdout(&output));
    let text = stdout(&output);
    assert!(text.contains("morpheus (built-in)"));
    assert!(text.contains("built-in"));
    assert!(text.contains("native loop"));
    assert!(!text.contains('\x1b'), "piped chrome must be unstyled");
}

#[test]
fn builtin_dry_run_shows_four_tools_when_freehand_is_off() {
    let dir = temp_dir("builtin-freehand-off");
    let output = run_json(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--harness",
            "morpheus",
            "--provider",
            "deepseek",
            "--receipts",
            "full",
            "--dry-run",
            "hello built-in",
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["status"], "preview");
    assert_eq!(value["mode"], "builtin_loop");
    assert_eq!(value["harness"], "morpheus");
    assert_eq!(value["adapter_tier"], "wire_overlay");
    assert_eq!(value["provider"], "deepseek");
    assert!(value["base_url"].as_str().unwrap().contains("deepseek.com"));
    assert_eq!(
        value["tools"],
        serde_json::json!([
            "read",
            "search",
            "write",
            "edit",
            "bash",
            "webfetch",
            "list_skills",
            "load_skill",
            "edelweiss_verify"
        ])
    );
    assert_eq!(value["tools_count"], 9);
    assert_eq!(value["request"]["tools"].as_array().unwrap().len(), 9);
    assert!(value["prefix_tokens"].as_u64().unwrap() > 0);
    assert_eq!(value["request_sha256"].as_str().unwrap().len(), 64);
    assert!(value["grant"]["toolsets"]
        .as_array()
        .unwrap()
        .iter()
        .any(|toolset| toolset == "terminal"));
    assert!(value["ledger"]["seq"].as_u64().unwrap() >= 1);

    let rows = ledger_rows(&dir);
    assert_eq!(rows.last().unwrap()["kind"], "RequestShaped");
    assert_eq!(rows.last().unwrap()["harness"], "morpheus");

    // The human chrome is the same unified chrome as every external harness.
    let human = run(
        &dir,
        &[
            "--tab",
            "human",
            "run",
            "--role",
            "implementer",
            "--harness",
            "morpheus",
            "--receipts",
            "full",
            "--dry-run",
            "hi",
        ],
    );
    assert!(human.status.success(), "{}", stdout(&human));
    let text = stdout(&human);
    assert!(text.contains("[MORPHEUS] implementer"));
    assert!(text.contains("morpheus (built-in) (wire_overlay)"));
    assert!(text.contains("SHAPED REQUEST · built-in loop"));
    assert!(text.contains("read,search,write,edit,bash"));
    assert!(text.contains("grant"));
    assert!(!text.contains('\x1b'));
}

#[test]
fn explicit_harness_uses_that_harnesses_model_catalog() {
    let dir = temp_dir("harness-model");
    assert!(run(&dir, &["init"]).status.success());
    let home = dir.join("home");
    let catalog_dir = home.join(".claude/cache/model-catalog");
    std::fs::create_dir_all(&catalog_dir).unwrap();
    std::fs::write(
        catalog_dir.join("catalog.json"),
        r#"{"catalog":{"config":{"models":[{"id":"claude-opus-5-5","name":"Opus 5.5","section":"main"}]},"state":{"model":"claude-opus-5-5"}}}"#,
    )
    .unwrap();

    // `free` is a Reasonix profile. Selecting Claude must not forward the
    // Reasonix model id to Claude.
    let output = base(&dir)
        .env("HOME", &home)
        .arg("--json")
        .args([
            "--permission",
            "allow",
            "run",
            "--role",
            "free",
            "--harness",
            "claude",
            "--dry-run",
            "hello",
        ])
        .output()
        .expect("spawn morpheus");
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["model"], "claude-opus-5-5", "{value}");
    let args: Vec<&str> = value["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    let model = args
        .windows(2)
        .find(|pair| pair[0] == "--model")
        .map(|pair| pair[1])
        .expect("native command carries a model");
    assert_eq!(model, "claude-opus-5-5");
    assert!(!args.contains(&"deepseek-v4.1-pro"));
}

#[test]
fn reasonix_corrects_a_model_its_live_catalog_does_not_offer() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("reasonix-live-model");
    assert!(run(&dir, &["init"]).status.success());
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = bin.join("reasonix");
    std::fs::write(
        &script,
        r#"#!/bin/sh
case "$*" in
  *doctor*)
    cat <<'JSON'
{"config":{"default_model":"deepseek-flash"},"providers":[{"name":"deepseek","models":["deepseek-flash"]}]}
JSON
    ;;
  *)
    printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"ok"}'
    ;;
esac
"#,
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script, permissions).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();

    let output = base(&dir)
        .env("HOME", &home)
        .env("PATH", path)
        .env_remove("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY")
        .arg("--json")
        .args([
            "run",
            "--role",
            "free",
            "--harness",
            "reasonix",
            "--dry-run",
            "hello",
        ])
        .output()
        .expect("spawn morpheus");
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["model"], "deepseek/deepseek-flash", "{value}");
    let args: Vec<&str> = value["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    let model = args
        .windows(2)
        .find(|pair| pair[0] == "--model")
        .map(|pair| pair[1])
        .expect("reasonix command carries a model");
    assert_eq!(model, "deepseek/deepseek-flash");
}

#[test]
fn edg_axis_accepts_the_spec_and_cli_spellings() {
    let dir = temp_dir("edg-spelling");
    assert!(run(&dir, &["init"]).status.success());
    let mut seen = Vec::new();
    for spelling in ["gdr_ccs", "gdr-ccs"] {
        let output = run_json(
            &dir,
            &[
                "run",
                "--role",
                "implementer",
                "--harness",
                "morpheus",
                "--edg",
                spelling,
                "--dry-run",
                "hello",
            ],
        );
        assert!(output.status.success(), "{spelling}: {}", stdout(&output));
        let value = json_of(&output);
        seen.push(value["policy"]["edg"].clone());
    }
    assert_eq!(seen[0], seen[1], "both spellings must select the same axis");
    assert_eq!(seen[0], "gdr_ccs");
}

#[test]
fn builtin_read_only_dry_run_has_no_writing_tools() {
    let dir = temp_dir("builtin-read-only");
    let output = run_json(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--harness",
            "morpheus",
            "--read-only",
            "--dry-run",
            "inspect only",
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    let tools: Vec<&str> = value["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool.as_str().unwrap())
        .collect();
    for absent in ["write", "edit", "bash", "dispatch", "webfetch"] {
        assert!(!tools.contains(&absent), "{tools:?}");
    }
    assert!(tools.contains(&"read"), "{tools:?}");
    assert!(tools.contains(&"search"), "{tools:?}");
    let grant = &value["grant"];
    assert!(
        !grant["toolsets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|toolset| matches!(toolset.as_str(), Some("terminal" | "dispatch" | "mcp"))),
        "{grant}"
    );
    assert_eq!(
        grant["workspaces"],
        serde_json::json!(["repo_read"]),
        "{grant}"
    );
}

#[test]
fn unsupported_harnesses_refuse_read_only_instead_of_pretending() {
    let dir = temp_dir("external-read-only");
    let output = run(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--harness",
            "pi",
            "--read-only",
            "--dry-run",
            "inspect only",
        ],
    );
    assert!(!output.status.success());
    let text = format!(
        "{}\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("cannot be enforced"), "{text}");
    assert!(text.contains("pi"), "{text}");
}

#[test]
fn read_only_resolution_precedes_explicit_axes() {
    let dir = temp_dir("read-only-explicit-axis");
    // Regression for ORCH-008/KI-9: the read-only posture is resolved before
    // explicit operator overrides, so `--receipts handle` is not silently
    // relaxed after the operator asked for it.
    let refused = run_json(
        &dir,
        &[
            "run",
            "--role",
            "reviewer",
            "--harness",
            "claude",
            "--read-only",
            "--receipts",
            "handle",
            "--dry-run",
            "review this",
        ],
    );
    assert!(!refused.status.success(), "{}", stdout(&refused));
    let value = json_of(&refused);
    assert_eq!(value["status"], "refused", "{value}");
    assert_eq!(value["reason"], "unsupported_adapter_axis", "{value}");
    let rows = ledger_rows(&dir);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["kind"], "DeliveryRefused", "{rows:?}");
    assert_eq!(rows[0]["reason"], "unsupported_adapter_axis", "{rows:?}");

    // Without an explicit axis request the same run still uses Claude's native
    // read-only mode and reports its resolved (here empty) relaxed-axis list
    // instead of silently widening the operator's posture.
    let preview = run_json(
        &dir,
        &[
            "run",
            "--role",
            "reviewer",
            "--harness",
            "claude",
            "--read-only",
            "--dry-run",
            "review this",
        ],
    );
    assert!(
        preview.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&preview),
        String::from_utf8_lossy(&preview.stderr)
    );
    let value = json_of(&preview);
    assert_eq!(value["status"], "preview", "{value}");
    assert_eq!(value["mode"], "native_cli", "{value}");
    let args: Vec<&str> = value["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--permission-mode", "plan"]),
        "{value}"
    );
    assert!(value["relaxed_axes"].is_array(), "{value}");

    // A harness with no toolset/prompt-section flags resolves those axes from
    // the read-only posture (recorded), instead of carrying an unenforceable
    // mask into the sight gate.
    let codex = run_json(
        &dir,
        &[
            "run",
            "--role",
            "reviewer",
            "--harness",
            "codex",
            "--read-only",
            "--dry-run",
            "review this",
        ],
    );
    assert!(codex.status.success(), "{}", stdout(&codex));
    let value = json_of(&codex);
    let axes = value["relaxed_axes"].as_array().unwrap();
    assert!(axes.iter().any(|axis| axis == "toolsets"), "{value}");

    // The built-in loop's read-only boundary cannot be widened by an explicit
    // freehand request.
    let builtin = run_json(
        &dir,
        &[
            "run",
            "--role",
            "reviewer",
            "--harness",
            "morpheus",
            "--read-only",
            "--freehand",
            "on",
            "--dry-run",
            "inspect only",
        ],
    );
    assert!(builtin.status.success(), "{}", stdout(&builtin));
    let value = json_of(&builtin);
    assert_eq!(value["policy"]["freehand"], "off", "{value}");
}

#[test]
fn read_only_external_harnesses_use_their_native_mode_even_under_allow() {
    let dir = temp_dir("external-read-only-argv");
    assert!(run(&dir, &["init"]).status.success());
    let cases: Vec<(&str, &str, Vec<&str>)> = vec![
        (
            "claude",
            "claude-opus-5-5",
            vec![
                "-p",
                "--permission-mode",
                "plan",
                "inspect only",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--model",
                "claude-opus-5-5",
                "--allowedTools",
                "Read,Grep,Glob,LS",
            ],
        ),
        (
            "codex",
            "gpt-5.4",
            vec![
                "exec",
                "--json",
                "--sandbox",
                "read-only",
                "-c",
                "approval_policy=\"never\"",
                "inspect only",
                "-m",
                "gpt-5.4",
            ],
        ),
        (
            "opencode",
            "provider/model",
            vec![
                "run",
                "--format",
                "json",
                "--archived",
                "--agent",
                "plan",
                "inspect only",
                "-m",
                "provider/model",
            ],
        ),
        (
            "reasonix",
            "deepseek-v4.1-pro",
            vec![
                "-p",
                "--output-format",
                "json",
                "--permission-mode",
                "read-only",
                "inspect only",
                "--model",
                "deepseek-v4.1-pro",
                "--allowed-tools",
                "read_file,ls,glob,grep",
            ],
        ),
    ];

    for (harness, model, expected) in cases {
        let output = run_json(
            &dir,
            &[
                "--permission",
                "allow",
                "run",
                "--role",
                "implementer",
                "--harness",
                harness,
                "--model",
                model,
                "--read-only",
                "--dry-run",
                "inspect only",
            ],
        );
        assert!(
            output.status.success(),
            "{harness}: stdout:\n{}\nstderr:\n{}",
            stdout(&output),
            String::from_utf8_lossy(&output.stderr)
        );
        let value = json_of(&output);
        assert_eq!(value["status"], "preview", "{harness}: {value}");
        assert_eq!(value["mode"], "native_cli", "{harness}: {value}");
        assert_eq!(value["harness"], harness, "{harness}: {value}");
        let args: Vec<&str> = value["command"]["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        assert_eq!(args, expected, "{harness}: {value}");

        // Never forward a write tool or an auto-approval flag, even though the
        // operator's global posture was `allow`.
        for arg in &args {
            let lower = arg.to_ascii_lowercase();
            for denied in ["write", "edit", "auto", "dangerously", "bypasspermissions"] {
                assert!(
                    !lower.contains(denied),
                    "{harness} leaked {denied} into a read-only argv: {args:?}"
                );
            }
        }
    }
}

#[test]
fn builtin_dry_run_collapses_to_bash_when_freehand_is_on() {
    let dir = temp_dir("builtin-freehand-on");
    let off = run_json(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--harness",
            "morpheus",
            "--receipts",
            "full",
            "--dry-run",
            "inspect the tree",
        ],
    );
    assert!(off.status.success(), "{}", stdout(&off));
    let off = json_of(&off);

    let on = run_json(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--harness",
            "builtin",
            "--freehand",
            "on",
            "--tier",
            "frontier",
            "--receipts",
            "full",
            "--dry-run",
            "inspect the tree",
        ],
    );
    assert!(on.status.success(), "{}", stdout(&on));
    let on = json_of(&on);

    assert_eq!(on["status"], "preview");
    assert_eq!(on["mode"], "builtin_loop");
    assert_eq!(on["harness"], "morpheus");
    assert_eq!(on["tools"], serde_json::json!(["bash", "edelweiss_verify"]));
    assert_eq!(on["tools_count"], 2);
    assert_eq!(on["request"]["tools"].as_array().unwrap().len(), 2);
    // The A2 collapse is a real prefix reduction, not a renamed tool list.
    assert!(
        on["prefix_tokens"].as_u64().unwrap() < off["prefix_tokens"].as_u64().unwrap(),
        "freehand on must shape a strictly smaller prefix"
    );
    assert!(
        on["tools_bytes"].as_u64().unwrap() < off["tools_bytes"].as_u64().unwrap(),
        "freehand on must ship strictly fewer tool bytes"
    );
    assert!(on["prefix_bytes"].as_u64().unwrap() < off["prefix_bytes"].as_u64().unwrap());

    let human = run(
        &dir,
        &[
            "--tab",
            "human-on",
            "run",
            "--role",
            "implementer",
            "--harness",
            "morpheus",
            "--freehand",
            "on",
            "--tier",
            "frontier",
            "--receipts",
            "full",
            "--dry-run",
            "hi",
        ],
    );
    assert!(human.status.success(), "{}", stdout(&human));
    let text = stdout(&human);
    assert!(text.contains("bash,edelweiss_verify (2 tools)"));
    assert!(!text.contains("read,write,edit,bash"));
}

#[test]
fn builtin_freehand_on_lower_tier_refuses_before_any_dispatch() {
    let dir = temp_dir("builtin-below-tier");
    let output = run_json(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--harness",
            "morpheus",
            "--freehand",
            "on",
            "--tier",
            "lower",
            "--dry-run",
            "go fast",
        ],
    );
    assert!(!output.status.success(), "refusal must be non-zero");
    let value = json_of(&output);
    assert_eq!(value["status"], "refused");
    assert_eq!(value["reason"], "below_tier_crossover");
    assert_eq!(value["harness"], "morpheus");
    assert!(value["detail"]
        .as_str()
        .unwrap()
        .contains("BelowTierCrossover"));

    let rows = ledger_rows(&dir);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["kind"], "DeliveryRefused");
    assert_eq!(rows[0]["reason"], "below_tier_crossover");
    assert_eq!(rows[0]["harness"], "morpheus");
}

#[test]
fn builtin_handle_receipts_add_read_handle_to_the_shaped_surface() {
    let dir = temp_dir("builtin-handles");
    let off = run_json(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--harness",
            "morpheus",
            "--receipts",
            "handle",
            "--dry-run",
            "keep a receipt",
        ],
    );
    assert!(off.status.success(), "{}", stdout(&off));
    let off = json_of(&off);
    assert_eq!(
        off["tools"],
        serde_json::json!([
            "read",
            "search",
            "write",
            "edit",
            "bash",
            "webfetch",
            "list_skills",
            "load_skill",
            "edelweiss_verify",
            "read_handle"
        ])
    );

    let on = run_json(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--harness",
            "morpheus",
            "--freehand",
            "on",
            "--tier",
            "frontier",
            "--receipts",
            "handle",
            "--dry-run",
            "keep a receipt",
        ],
    );
    assert!(on.status.success(), "{}", stdout(&on));
    let on = json_of(&on);
    assert_eq!(
        on["tools"],
        serde_json::json!(["bash", "edelweiss_verify", "read_handle"])
    );
    assert!(on["prefix_tokens"].as_u64().unwrap() < off["prefix_tokens"].as_u64().unwrap());
}

#[test]
fn profiles_list_and_show_expose_policy_and_narrowed_grant() {
    let dir = temp_dir("profiles");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    support::harness::write_executable(&bin, "claude", "#!/bin/sh\nexit 0\n");

    let run_with_path = |path: &Path, args: &[&str]| {
        base(&dir)
            .env("PATH", path)
            .arg("--json")
            .args(args)
            .output()
            .expect("spawn morpheus")
    };

    let list = run_with_path(&bin, &["profiles", "list"]);
    assert!(list.status.success());
    let value = json_of(&list);
    let roles: Vec<&str> = value["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|profile| profile["role"].as_str().unwrap())
        .collect();
    for role in [
        "orchestrator",
        "implementer",
        "reviewer",
        "verifier",
        "free",
    ] {
        assert!(roles.contains(&role), "missing role {role}");
    }

    let show = run_with_path(&bin, &["profiles", "show", "implementer"]);
    assert!(show.status.success());
    let value = json_of(&show);
    assert_eq!(value["profile"]["role"], "implementer");
    assert!(
        matches!(
            value["profile"]["adapter_tier"].as_str(),
            Some("wire_overlay" | "native_cli")
        ),
        "unexpected adapter_tier: {value}"
    );
    assert_eq!(value["profile"]["barricade"], false);
    assert_eq!(value["profile"]["narrowed_grant"]["allow_freehand"], true);
    assert!(value["profile"]["narrowed_grant"]["toolsets"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool == "terminal"));

    let reviewer = run_with_path(&bin, &["profiles", "show", "reviewer"]);
    let value = json_of(&reviewer);
    assert_eq!(value["profile"]["barricade"], true);
    assert_eq!(value["profile"]["adapter_tier"], "native_cli");

    let empty_bin = dir.join("empty-bin");
    std::fs::create_dir_all(&empty_bin).unwrap();
    let reviewer_fallback = run_with_path(&empty_bin, &["profiles", "show", "reviewer"]);
    assert!(reviewer_fallback.status.success());
    let fallback_val = json_of(&reviewer_fallback);
    assert_eq!(fallback_val["profile"]["barricade"], true);
    assert_eq!(fallback_val["profile"]["harness"], "morpheus");
    assert_eq!(fallback_val["profile"]["adapter_tier"], "wire_overlay");
}

#[test]
fn dry_run_previews_shaped_request_and_logs_a_sighting() {
    let dir = temp_dir("dry-run");
    let output = run_json(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--harness",
            "hashmal-py",
            "--dry-run",
            "hello from the test",
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["status"], "preview");
    assert_eq!(value["mode"], "shaped_request");
    assert_eq!(value["harness"], "hashmal-py");
    assert_eq!(value["adapter_tier"], "wire_overlay");
    assert_eq!(value["tier"], "frontier");
    assert_eq!(value["body"]["prompt"], "hello from the test");
    assert!(value["request_sha256"].as_str().unwrap().len() == 64);
    assert!(value["ledger"]["seq"].as_u64().unwrap() >= 1);

    let rows = ledger_rows(&dir);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["kind"], "RequestShaped");
    assert_eq!(rows[0]["harness"], "hashmal-py");
    assert!(rows[0]["row_sha256"].as_str().unwrap().len() == 64);

    // The human chrome carries the same ribbon vocabulary.
    let human = run(
        &dir,
        &[
            "--tab",
            "human",
            "run",
            "--role",
            "implementer",
            "--harness",
            "hashmal-py",
            "--dry-run",
            "hi",
        ],
    );
    assert!(human.status.success());
    let text = stdout(&human);
    assert!(text.contains("[MORPHEUS] implementer"));
    assert!(text.contains("hashmal-py (wire_overlay)"));
    assert!(text.contains("SHAPED REQUEST"));
    assert!(!text.contains('\x1b'));
}

#[test]
fn project_command_expands_once_in_a_headless_dry_run() {
    let dir = temp_dir("project-command");
    let commands = dir.join(".morpheus/commands");
    std::fs::create_dir_all(&commands).unwrap();
    std::fs::write(commands.join("review.md"), "REVIEWED: $1\n").unwrap();
    std::fs::write(commands.join("outer.md"), "/review $1\n").unwrap();

    let output = base(&dir)
        .env("MORPHEUS_TRUST_WORKSPACE", "1")
        .args([
            "--json",
            "run",
            "--role",
            "implementer",
            "--harness",
            "hashmal-py",
            "--dry-run",
            "/outer src/lib.rs",
        ])
        .output()
        .expect("spawn morpheus");
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    // If execute_run stopped calling the expander this would stay `/outer …`;
    // if it expanded twice it would become `REVIEWED: …`.
    assert_eq!(value["body"]["prompt"], "/review src/lib.rs\n");
}

#[test]
fn lower_tier_freehand_refuses_and_logs_a_refusal_row() {
    let dir = temp_dir("below-tier");
    let output = run_json(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--tier",
            "lower",
            "--freehand",
            "on",
            "--dry-run",
            "this must be refused",
        ],
    );
    assert!(!output.status.success(), "refusal must be non-zero");
    let value = json_of(&output);
    assert_eq!(value["status"], "refused");
    assert_eq!(value["reason"], "below_tier_crossover");
    assert!(value["detail"]
        .as_str()
        .unwrap()
        .contains("BelowTierCrossover"));

    let rows = ledger_rows(&dir);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["kind"], "DeliveryRefused");
    assert_eq!(rows[0]["reason"], "below_tier_crossover");

    // The human refusal card names the exact typed reason and the ledger point.
    let human = run(
        &dir,
        &[
            "--tab",
            "human",
            "run",
            "--role",
            "implementer",
            "--tier",
            "lower",
            "--freehand",
            "on",
            "--dry-run",
            "refused again",
        ],
    );
    assert!(!human.status.success());
    let text = stdout(&human);
    assert!(text.contains("REFUSED · below_tier_crossover"));
    assert!(text.contains("seq 1"));
    assert!(text.contains("--tier frontier"));
}

#[test]
fn native_cli_freehand_refuses_unsupported_adapter_axis() {
    let dir = temp_dir("adapter-axis");
    let output = run_json(
        &dir,
        &[
            "run",
            "--role",
            "reviewer",
            "--harness",
            "claude",
            "--freehand",
            "on",
            "--dry-run",
            "review this",
        ],
    );
    assert!(!output.status.success());
    let value = json_of(&output);
    assert_eq!(value["status"], "refused");
    assert_eq!(value["reason"], "unsupported_adapter_axis");

    let rows = ledger_rows(&dir);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["kind"], "DeliveryRefused");
    assert_eq!(rows[0]["reason"], "unsupported_adapter_axis");
}

#[test]
fn pi_dry_run_builds_the_official_headless_command() {
    let dir = temp_dir("pi-cli");
    assert!(run(&dir, &["init"]).status.success());

    let output = run_json(
        &dir,
        &[
            "run",
            "--role",
            "reviewer",
            "--harness",
            "pi",
            "--model",
            "claude-opus",
            "--dry-run",
            "review this",
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["status"], "preview");
    assert_eq!(value["mode"], "native_cli");
    assert_eq!(value["harness"], "pi");
    assert_eq!(value["adapter_tier"], "wire_overlay");
    assert_eq!(value["command"]["program"], "pi");
    let args: Vec<&str> = value["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(
        args,
        vec![
            "-p",
            "--mode",
            "json",
            "--no-session",
            "review this",
            "--model",
            "claude-opus",
            "--tools",
            "read,grep,find,ls,bash"
        ]
    );

    let rows = ledger_rows(&dir);
    assert_eq!(rows.last().unwrap()["kind"], "RequestShaped");
    assert_eq!(rows.last().unwrap()["harness"], "pi");
}

#[test]
fn claude_implementer_dry_run_maps_toolsets_to_native_names() {
    let dir = temp_dir("claude-native-tools");
    assert!(run(&dir, &["init"]).status.success());

    let output = run_json(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--harness",
            "claude",
            "--model",
            "deepseek-v4.1-pro",
            "--relax-unenforced-axes",
            "--dry-run",
            "implement feature",
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    let args: Vec<&str> = value["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(
        args,
        vec![
            "-p",
            "--permission-prompts",
            "none",
            "implement feature",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--model",
            "deepseek-v4.1-pro",
            "--allowedTools",
            "Bash,Read,Grep,Glob,LS,Edit,Write,WebFetch,WebSearch",
        ]
    );
    let tools_arg = args[args.len() - 1];
    assert!(!tools_arg.contains("file"));
    assert!(!tools_arg.contains("terminal"));
    for native in ["Bash", "Read", "Grep", "Glob", "LS", "Edit", "Write"] {
        assert!(tools_arg.split(',').any(|tool| tool == native));
    }
    // Morpheus-internal toolsets never cross the harness boundary.
    for internal in ["dispatch", "skills", "memory", "marks", "mcp"] {
        assert!(
            !tools_arg.contains(internal),
            "claude allowlist leaked internal toolset {internal}: {tools_arg}"
        );
    }
}

#[test]
fn reasonix_implementer_dry_run_sends_native_write_tools() {
    let dir = temp_dir("reasonix-native-write-tools");
    assert!(run(&dir, &["init"]).status.success());

    let output = run_json(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--harness",
            "reasonix",
            "--model",
            "deepseek-v4.1-pro",
            "--dry-run",
            "implement feature",
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["status"], "preview");
    assert_eq!(value["mode"], "native_cli");
    let args: Vec<&str> = value["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(
        args,
        vec![
            "-p",
            "--output-format",
            "json",
            "implement feature",
            "--model",
            "deepseek-v4.1-pro",
            "--allowed-tools",
            "bash,read_file,ls,glob,grep,write_file,edit_file,move_file",
        ]
    );
    let tools_arg = args[args.len() - 1];
    for native in [
        "bash",
        "read_file",
        "ls",
        "glob",
        "grep",
        "write_file",
        "edit_file",
        "move_file",
    ] {
        assert!(tools_arg.split(',').any(|tool| tool == native));
    }
    for internal in [
        "dispatch", "skills", "memory", "marks", "mcp", "file", "terminal",
    ] {
        assert!(
            !tools_arg.split(',').any(|tool| tool == internal),
            "reasonix allowlist leaked {internal}: {tools_arg}"
        );
    }
}

#[test]
fn pi_implementer_dry_run_sends_native_write_tools() {
    let dir = temp_dir("pi-native-write-tools");
    assert!(run(&dir, &["init"]).status.success());

    let output = run_json(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--harness",
            "pi",
            "--model",
            "deepseek-v4.1-pro",
            "--dry-run",
            "implement feature",
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["status"], "preview");
    assert_eq!(value["mode"], "native_cli");
    let args: Vec<&str> = value["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(
        args,
        vec![
            "-p",
            "--mode",
            "json",
            "--no-session",
            "implement feature",
            "--model",
            "deepseek-v4.1-pro",
            "--tools",
            "bash,read,grep,find,ls,edit,write",
        ]
    );
    let tools_arg = args[args.len() - 1];
    for native in ["bash", "read", "grep", "find", "ls", "edit", "write"] {
        assert!(tools_arg.split(',').any(|tool| tool == native));
    }
    for internal in [
        "dispatch", "skills", "memory", "marks", "mcp", "file", "terminal",
    ] {
        assert!(
            !tools_arg.split(',').any(|tool| tool == internal),
            "pi allowlist leaked {internal}: {tools_arg}"
        );
    }
}

#[test]
fn harnesses_without_a_native_allowlist_flag_get_no_tool_argument() {
    let dir = temp_dir("no-native-allowlist");
    assert!(run(&dir, &["init"]).status.success());

    // Every harness whose CLI documents no tool allowlist must shape a command
    // with no tool list at all; Morpheus never emulates a flag it cannot honor.
    for harness in ["codex", "opencode", "agy"] {
        let output = run_json(
            &dir,
            &[
                "run",
                "--role",
                "implementer",
                "--harness",
                harness,
                "--relax-unenforced-axes",
                "--dry-run",
                "implement feature",
            ],
        );
        assert!(output.status.success(), "{harness}: {}", stdout(&output));
        let value = json_of(&output);
        assert_eq!(value["status"], "preview", "{harness}: {value}");
        let args: Vec<&str> = value["command"]["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        for forbidden in [
            "--allowedTools",
            "--allowed-tools",
            "--tools",
            "Read",
            "read_file",
            "read",
            "bash",
            "file",
            "terminal",
            "dispatch",
            "skills",
            "memory",
            "marks",
            "mcp",
        ] {
            assert!(
                !args.contains(&forbidden),
                "{harness} forwarded {forbidden}: {args:?}"
            );
        }
    }
}

#[test]
fn capabilities_json_exposes_typed_harness_matrix_and_filters_by_alias() {
    let dir = temp_dir("capabilities-json");
    // Does not even require `morpheus init`.
    let output = run_json(&dir, &["capabilities"]);
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["schema"], "morpheus-capabilities/v1");
    let harnesses = value["harnesses"].as_array().expect("harnesses array");
    let morpheus = harnesses
        .iter()
        .find(|h| h["name"] == "morpheus")
        .expect("morpheus entry");
    assert_eq!(morpheus["builtin"], true);
    assert_eq!(morpheus["found"], true);
    assert_eq!(morpheus["capabilities"]["steering"], "native");
    assert_eq!(morpheus["capabilities"]["subagents"], "native");

    let claude = harnesses
        .iter()
        .find(|h| h["name"] == "claude")
        .expect("claude entry");
    assert_eq!(claude["allowed_tools_flag"], "--allowedTools");
    assert_eq!(claude["capabilities"]["steering"], "emulated");
    assert_eq!(claude["capabilities"]["native_resume"], "native");
    assert_eq!(claude["capabilities"]["structured_output"], "native");

    let codex = harnesses
        .iter()
        .find(|h| h["name"] == "codex")
        .expect("codex entry");
    assert_eq!(codex["capabilities"]["structured_output"], "native");

    // Alias filtering (`builtin` -> `morpheus`) returns exactly one harness.
    let filtered = run_json(&dir, &["capabilities", "--harness", "builtin"]);
    assert!(filtered.status.success(), "{}", stdout(&filtered));
    let filtered_val = json_of(&filtered);
    let filtered_list = filtered_val["harnesses"].as_array().unwrap();
    assert_eq!(filtered_list.len(), 1);
    assert_eq!(filtered_list[0]["name"], "morpheus");

    // Private wire-only `hashmal-py` is hidden from the default capabilities
    // list unless explicitly installed or requested via `--harness`.
    assert!(
        !harnesses.iter().any(|h| h["name"] == "hashmal-py"),
        "hashmal-py must be hidden from default capabilities list: {harnesses:?}"
    );
    let explicit_hashmal = run_json(&dir, &["capabilities", "--harness", "hashmal-py"]);
    assert!(
        explicit_hashmal.status.success(),
        "{}",
        stdout(&explicit_hashmal)
    );
    let hashmal_val = json_of(&explicit_hashmal);
    assert_eq!(hashmal_val["harnesses"][0]["name"], "hashmal-py");

    // Unknown harness fails cleanly with structured JSON error.
    let bad = run_json(&dir, &["capabilities", "--harness", "does-not-exist"]);
    assert!(!bad.status.success());
    let bad_val = json_of(&bad);
    assert_eq!(bad_val["status"], "error");
}

#[test]
fn sessions_search_and_inspect_json_expose_primary_conversations_and_messages() {
    let dir = temp_dir("sessions-json");
    assert!(run(&dir, &["init"]).status.success());

    // Record a real dry-run turn on a named primary tab so a Morpheus session exists.
    let dry = run_json(
        &dir,
        &[
            "--tab",
            "alpha-session",
            "run",
            "--role",
            "implementer",
            "--harness",
            "morpheus",
            "--dry-run",
            "unique-session-needle-42",
        ],
    );
    assert!(dry.status.success(), "{}", stdout(&dry));

    let search = run_json(&dir, &["sessions", "search", "alpha-session"]);
    assert!(search.status.success(), "{}", stdout(&search));
    let val = json_of(&search);
    assert_eq!(val["schema"], "morpheus-sessions/v1");
    let list = val["sessions"].as_array().expect("sessions array");
    assert!(
        list.iter().any(|s| s["id"] == "alpha-session"),
        "expected alpha-session in {val}"
    );

    let inspect = run_json(&dir, &["sessions", "inspect", "alpha-session"]);
    assert!(inspect.status.success(), "{}", stdout(&inspect));
    let iv = json_of(&inspect);
    assert_eq!(iv["schema"], "morpheus-session-inspect/v1");
    assert_eq!(iv["session"]["id"], "alpha-session");
    assert!(iv["messages"].is_array());

    let missing = run_json(&dir, &["sessions", "inspect", "no-such-session"]);
    assert!(!missing.status.success());
    assert_eq!(json_of(&missing)["status"], "error");
}

#[test]
fn sessions_recall_sketch_scan_get_and_repo_privacy_boundary() {
    let root = temp_dir("sessions-recall");
    let repo_a = root.join("repo-alpha");
    let repo_b = root.join("repo-beta");
    std::fs::create_dir_all(&repo_a).unwrap();
    std::fs::create_dir_all(&repo_b).unwrap();

    // Shared XDG profile store for both repos so cross-repo privacy is genuinely tested.
    let run_in = |repo: &Path, json_mode: bool, args: &[&str]| -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_morpheus"));
        cmd.arg("--dir")
            .arg(repo)
            .env("NO_COLOR", "1")
            .env("TERM", "dumb")
            .env("HOME", root.join(".home"))
            .env("XDG_CONFIG_HOME", root.join(".xdg-config"))
            .env("XDG_DATA_HOME", root.join(".xdg-data"))
            .env("XDG_CACHE_HOME", root.join(".xdg-cache"))
            .env_remove("MORPHEUS_PROFILE")
            .env_remove("CODEX_HOME");
        if json_mode {
            cmd.arg("--json");
        }
        cmd.args(args).output().expect("spawn morpheus")
    };

    assert!(run_in(&repo_a, false, &["init"]).status.success());
    let state_dir = root
        .join(".xdg-data")
        .join("morpheus")
        .join("profiles")
        .join("default");
    let raw_host = std::env::var("HOSTNAME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .unwrap_or_else(|| "local".to_string());
    let host: String = raw_host
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let host = host.trim_matches('-');
    let host = if host.is_empty() { "local" } else { host };

    // Populate repo_a session with 2 exchanges.
    morpheus_runtime::seed_morpheus_transcript(
        &state_dir,
        host,
        "alpha-tab",
        &[
            morpheus_runtime::PreviewMessage {
                role: morpheus_runtime::PreviewRole::User,
                label: None,
                acp_session_id: None,
                text: "Investigate quasar_flux_alpha latency spike in parser".into(),
                tools: Vec::new(),
                model: None,
                footer: None,
                thought: None,
            },
            morpheus_runtime::PreviewMessage {
                role: morpheus_runtime::PreviewRole::Assistant,
                label: Some("morpheus".into()),
                acp_session_id: None,
                text: "Found O(n^2) loop in quasar_flux_alpha and fixed it.".into(),
                tools: vec![morpheus_runtime::ReplayToolCall {
                    tool: "read".into(),
                    summary: "src/parser.rs".into(),
                    is_error: false,
                    duration_ms: Some(12),
                }],
                model: None,
                footer: None,
                thought: Some("Checking parser complexity".into()),
            },
            morpheus_runtime::PreviewMessage {
                role: morpheus_runtime::PreviewRole::User,
                label: None,
                acp_session_id: None,
                text: "Now wire oauth_pkce_fix for token refresh".into(),
                tools: Vec::new(),
                model: None,
                footer: None,
                thought: None,
            },
            morpheus_runtime::PreviewMessage {
                role: morpheus_runtime::PreviewRole::Assistant,
                label: Some("morpheus".into()),
                acp_session_id: None,
                text: "Implemented oauth_pkce_fix with S256 verifier.".into(),
                tools: Vec::new(),
                model: None,
                footer: None,
                thought: None,
            },
        ],
    )
    .unwrap();
    morpheus_runtime::record_morpheus_session_workspace(&state_dir, host, "alpha-tab", &repo_a)
        .unwrap();

    // Populate repo_b session with the same shared query term to verify strict privacy boundary.
    morpheus_runtime::seed_morpheus_transcript(
        &state_dir,
        host,
        "beta-tab",
        &[
            morpheus_runtime::PreviewMessage {
                role: morpheus_runtime::PreviewRole::User,
                label: None,
                acp_session_id: None,
                text: "Debug quasar_flux_alpha inside unrelated beta repo".into(),
                tools: Vec::new(),
                model: None,
                footer: None,
                thought: None,
            },
            morpheus_runtime::PreviewMessage {
                role: morpheus_runtime::PreviewRole::Assistant,
                label: Some("morpheus".into()),
                acp_session_id: None,
                text: "Resolved quasar_flux_alpha in beta service.".into(),
                tools: Vec::new(),
                model: None,
                footer: None,
                thought: None,
            },
        ],
    )
    .unwrap();
    morpheus_runtime::record_morpheus_session_workspace(&state_dir, host, "beta-tab", &repo_b)
        .unwrap();

    // 1. Existing `sessions search --json` now exposes `workspace` and `verified_marks`.
    let search = run_in(&repo_a, true, &["sessions", "search", "alpha-tab"]);
    assert!(search.status.success(), "{}", stdout(&search));
    let sv = json_of(&search);
    let alpha_row = sv["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "alpha-tab")
        .expect("alpha-tab in search");
    assert!(alpha_row["workspace"].is_string(), "{alpha_row}");
    assert!(alpha_row["verified_marks"].is_u64(), "{alpha_row}");

    // 2. `sessions recall` with no query lists repo-scoped summaries only.
    let summary = run_in(&repo_a, true, &["sessions", "recall"]);
    assert!(summary.status.success(), "{}", stdout(&summary));
    let sum_v = json_of(&summary);
    assert_eq!(sum_v["mode"], "summary");
    assert_eq!(sum_v["scope_all_repos"], false);
    let sum_ids: Vec<&str> = sum_v["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["id"].as_str())
        .collect();
    assert!(sum_ids.contains(&"alpha-tab"), "{sum_v}");
    assert!(!sum_ids.contains(&"beta-tab"), "{sum_v}");

    // 3. `sessions recall <QUERY> --json` enforces CurrentRepo privacy boundary.
    let recall_repo = run_in(&repo_a, true, &["sessions", "recall", "quasar_flux_alpha"]);
    assert!(recall_repo.status.success(), "{}", stdout(&recall_repo));
    let rr = json_of(&recall_repo);
    assert_eq!(rr["scope_all_repos"], false);
    let hits = rr["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{rr}");
    assert_eq!(hits[0]["session_id"], "alpha-tab");

    // 4. `sessions recall <QUERY> --oneline` formats compactly with session:// URI.
    let recall_oneline = run_in(
        &repo_a,
        false,
        &["sessions", "recall", "quasar_flux_alpha", "--oneline"],
    );
    assert!(recall_oneline.status.success());
    let oneline_txt = stdout(&recall_oneline);
    assert!(
        oneline_txt.contains("session://alpha-tab/turns/"),
        "{oneline_txt}"
    );
    assert!(!oneline_txt.contains("beta-tab"), "{oneline_txt}");

    // 5. `sessions recall <QUERY> --all-repos --json` includes both repos.
    let recall_all = run_in(
        &repo_a,
        true,
        &[
            "sessions",
            "recall",
            "quasar_flux_alpha",
            "--all-repos",
            "--since",
            "7d",
        ],
    );
    assert!(recall_all.status.success(), "{}", stdout(&recall_all));
    let ra = json_of(&recall_all);
    assert_eq!(ra["scope_all_repos"], true);
    assert_eq!(ra["hits"].as_array().unwrap().len(), 2, "{ra}");

    // 6. `sessions sketch` respects repo boundary unless --all-repos is passed.
    let sketch_ok = run_in(&repo_a, true, &["sessions", "sketch", "alpha-tab"]);
    assert!(sketch_ok.status.success(), "{}", stdout(&sketch_ok));
    let sk = json_of(&sketch_ok);
    assert_eq!(sk["session_id"], "alpha-tab");
    assert_eq!(sk["total_exchanges"], 2);

    let sketch_blocked = run_in(&repo_a, true, &["sessions", "sketch", "beta-tab"]);
    assert!(!sketch_blocked.status.success());
    let sketch_cross = run_in(
        &repo_a,
        true,
        &["sessions", "sketch", "beta-tab", "--all-repos"],
    );
    assert!(sketch_cross.status.success(), "{}", stdout(&sketch_cross));

    // 7. `sessions scan` (literal & regex) emits turn drill-down URIs.
    let scan_human = run_in(
        &repo_a,
        false,
        &["sessions", "scan", "alpha-tab", "oauth_pkce_fix"],
    );
    assert!(scan_human.status.success(), "{}", stdout(&scan_human));
    let scan_txt = stdout(&scan_human);
    assert!(
        scan_txt.contains("session://alpha-tab/turns/2"),
        "{scan_txt}"
    );

    let scan_regex = run_in(
        &repo_a,
        true,
        &["sessions", "scan", "alpha-tab", "oauth_.*_fix", "--regex"],
    );
    assert!(scan_regex.status.success(), "{}", stdout(&scan_regex));
    let sr = json_of(&scan_regex);
    assert_eq!(sr["is_regex"], true);
    assert!(!sr["matches"].as_array().unwrap().is_empty(), "{sr}");

    // 8. `sessions get` returns bounded verbatim turns with optional --tools/--thought.
    let get_turns = run_in(
        &repo_a,
        true,
        &[
            "sessions",
            "get",
            "alpha-tab",
            "--from",
            "1",
            "--to",
            "2",
            "--tools",
            "--thought",
        ],
    );
    assert!(get_turns.status.success(), "{}", stdout(&get_turns));
    let gt = json_of(&get_turns);
    assert_eq!(gt["from_turn"], 1);
    assert_eq!(gt["to_turn"], 2);
    let exchanges = gt["exchanges"].as_array().unwrap();
    assert_eq!(exchanges.len(), 2, "{gt}");
    assert!(exchanges[0]["tools_summary"]
        .as_str()
        .unwrap()
        .contains("parser.rs"));
    assert!(exchanges[0]["thought_text"]
        .as_str()
        .unwrap()
        .contains("parser complexity"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn reasonix_dry_run_uses_print_json_not_the_redacted_event_stream() {
    let dir = temp_dir("reasonix-cli");
    assert!(run(&dir, &["init"]).status.success());

    let output = run_json(
        &dir,
        &[
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "reasonix",
            "--model",
            "deepseek-v4.1-pro",
            "--dry-run",
            "say hello",
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["status"], "preview");
    assert_eq!(value["mode"], "native_cli");
    assert_eq!(value["harness"], "reasonix");
    assert_eq!(value["command"]["program"], "reasonix");
    let args: Vec<&str> = value["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(
        args,
        vec![
            "-p",
            "--output-format",
            "json",
            "--permission-mode",
            "read-only",
            "say hello",
            "--model",
            "deepseek-v4.1-pro",
            "--allowed-tools",
            "read_file,ls,glob,grep"
        ]
    );
    assert!(!args.contains(&"--events-jsonl"));
}

/// The orchestrator is a reader. On every harness that documents a tool
/// allowlist, the planner must receive exactly its read-only filesystem tools
/// (`read`, `grep`, `glob`, `ls` in that harness's vocabulary) and nothing
/// write- or shell-capable.
#[test]
fn planner_allowlist_is_read_only_and_never_write_or_shell() {
    let dir = temp_dir("planner-read-only-tools");
    assert!(run(&dir, &["init"]).status.success());

    for (harness, flag, expected) in [
        ("reasonix", "--allowed-tools", "read_file,ls,glob,grep"),
        ("pi", "--tools", "read,grep,find,ls"),
    ] {
        let output = run_json(
            &dir,
            &[
                "run",
                "--role",
                "orchestrator",
                "--harness",
                harness,
                "--dry-run",
                "say hello",
            ],
        );
        assert!(output.status.success(), "{harness}: {}", stdout(&output));
        let value = json_of(&output);
        assert_eq!(value["status"], "preview", "{harness}: {value}");
        let args: Vec<&str> = value["command"]["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        let index = args
            .iter()
            .position(|arg| *arg == flag)
            .unwrap_or_else(|| panic!("{harness} did not pass {flag}: {args:?}"));
        let allowlist = args[index + 1];
        assert_eq!(allowlist, expected, "{harness}");
        for tool in allowlist.split(',') {
            let tool = tool.trim();
            let lower = tool.to_ascii_lowercase();
            for denied in ["write", "edit", "bash", "shell", "exec", "terminal"] {
                assert!(
                    !lower.contains(denied),
                    "{harness} planner allowlist leaked {denied}: {allowlist}"
                );
            }
            assert_ne!(
                lower, "file",
                "{harness} planner got the read+write file toolset"
            );
            assert!(
                matches!(
                    lower.as_str(),
                    "read" | "read_file" | "grep" | "glob" | "ls" | "find"
                ),
                "{harness} planner got a non-reader tool: {tool}"
            );
        }
    }
}

/// A stand-in `reasonix` that prints the same final JSON document the real
/// CLI emits for `-p --output-format json`.
fn fake_reasonix() -> PathBuf {
    let dir = temp_dir("fake-reasonix");
    let script = dir.join("reasonix");
    std::fs::write(
        &script,
        "#!/bin/sh\ncat <<'JSON'\n{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"duration_ms\":2213,\"num_turns\":1,\"result\":\"Hello from the fake reasonix.\",\"usage\":{\"input_tokens\":7319,\"output_tokens\":3,\"cache_read_input_tokens\":7026}}\nJSON\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script, permissions).unwrap();
    dir
}

/// A fake `claude -p --output-format stream-json` reviewer. `FENCED` emits the
/// verdict inside a ```json fence; `PROSE` emits an ordinary prose review.
fn fake_claude_reviewer() -> PathBuf {
    let dir = temp_dir("fake-claude-reviewer");
    let script = dir.join("claude");
    std::fs::write(
        &script,
        "#!/bin/sh\n\
         case \"$FAKE_CLAUDE_MODE\" in\n\
           prose)\n\
             printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"Looks good to me.\"}'\n\
             ;;\n\
           *)\n\
             printf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"```json\\n{\\\"verdict\\\":\\\"PASS\\\",\\\"findings\\\":[]}\\n```\"}]}}'\n\
             printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"```json\\n{\\\"verdict\\\":\\\"PASS\\\",\\\"findings\\\":[]}\\n```\"}'\n\
             ;;\n\
         esac\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script, permissions).unwrap();
    dir
}

/// Build a bin directory where `reasonix` is the orchestrator/reasonix stand-in
/// and `claude` is a reviewer sentinel. Any delegated dispatch writes
/// `sentinel`, so a "no dispatch" test can prove the child never ran.
fn fake_plan_bins(result: &str, sentinel: &Path) -> PathBuf {
    let dir = temp_dir("fake-plan-bins");
    let envelope = serde_json::json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "duration_ms": 1,
        "num_turns": 1,
        "result": result,
        "usage": {
            "input_tokens": 1,
            "output_tokens": 1,
            "cache_read_input_tokens": 0
        }
    })
    .to_string();
    let reasonix = dir.join("reasonix");
    let calls = dir.join("reasonix-calls");
    std::fs::write(
        &reasonix,
        format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *doctor*)\n\
                 printf '%s\\n' '{{\"config\":{{\"default_model\":\"deepseek-flash\"}},\"providers\":[{{\"name\":\"deepseek\",\"models\":[\"deepseek-flash\"]}}]}}'\n\
                 exit 0\n\
                 ;;\n\
             esac\n\
             n=$(cat '{calls}' 2>/dev/null || echo 0)\n\
             n=$((n+1))\n\
             echo \"$n\" > '{calls}'\n\
             case \"$*\" in\n\
               *\"[MORPHEUS IMPLEMENTER]\"*|*\"[MORPHEUS REVIEWER]\"*) : > '{sentinel}' ;;\n\
             esac\n\
             cat <<'JSON'\n{envelope}\nJSON\n",
            sentinel = sentinel.display(),
            calls = calls.display()
        ),
    )
    .unwrap();
    let claude = dir.join("claude");
    std::fs::write(
        &claude,
        format!(
            "#!/bin/sh\n: > '{}'\nprintf '%s' '{{\"verdict\":\"PASS\",\"findings\":[]}}'\n",
            sentinel.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    for script in [&reasonix, &claude] {
        let mut permissions = std::fs::metadata(script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(script, permissions).unwrap();
    }
    dir
}

/// Like [`fake_plan_bins`], but the final direct-answer prompt (the one that
/// starts with "Do not emit a plan block") returns prose instead of the broken
/// plan. This models a harness that repairs badly but answers when asked.
fn fake_plan_bins_with_direct_answer(
    bad_result: &str,
    direct_answer: &str,
    sentinel: &Path,
) -> PathBuf {
    let dir = temp_dir("fake-plan-bins-direct");
    let envelope = |result: &str| {
        serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "duration_ms": 1,
            "num_turns": 1,
            "result": result,
            "usage": {
                "input_tokens": 1,
                "output_tokens": 1,
                "cache_read_input_tokens": 0
            }
        })
        .to_string()
    };
    let bad_json = envelope(bad_result);
    let direct_json = envelope(direct_answer);
    let reasonix = dir.join("reasonix");
    std::fs::write(
        &reasonix,
        format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"Do not emit a plan block\"*)\n\
                 cat <<'JSON'\n{direct_json}\nJSON\n\
                 ;;\n\
               *)\n\
                 cat <<'JSON'\n{bad_json}\nJSON\n\
                 ;;\n\
             esac\n",
            direct_json = direct_json,
            bad_json = bad_json
        ),
    )
    .unwrap();
    let claude = dir.join("claude");
    std::fs::write(
        &claude,
        format!(
            "#!/bin/sh\n: > '{}'\nprintf '%s' '{{\"verdict\":\"PASS\",\"findings\":[]}}'\n",
            sentinel.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    for script in [&reasonix, &claude] {
        let mut permissions = std::fs::metadata(script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(script, permissions).unwrap();
    }
    dir
}

fn orchestrator_run_json(dir: &Path, bin: &Path) -> Output {
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    base(dir)
        .arg("--json")
        .args([
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "reasonix",
            "say hello",
        ])
        .env("PATH", path)
        .output()
        .expect("spawn morpheus")
}

#[test]
fn external_orchestrator_without_a_plan_answers_directly() {
    let dir = temp_dir("orchestrator-direct");
    assert!(run(&dir, &["init"]).status.success());
    let sentinel = dir.join("dispatched.sentinel");
    let bin = fake_plan_bins("This needs no delegation.", &sentinel);

    let output = orchestrator_run_json(&dir, &bin);
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).expect("json output");
    // Absent plan: the ordinary native turn, no plan/synthesis fields.
    assert_eq!(value["mode"], "native_cli_output");
    assert_eq!(value["status"], "ok");
    assert!(value["output"]
        .as_str()
        .unwrap()
        .contains("This needs no delegation."));
    assert!(value.get("plan").is_none());
    assert!(
        !sentinel.exists(),
        "a direct answer must never dispatch implementer/reviewer"
    );
}

#[test]
fn external_orchestrator_malformed_plan_degrades_after_repairs() {
    let dir = temp_dir("orchestrator-malformed");
    assert!(run(&dir, &["init"]).status.success());
    let sentinel = dir.join("dispatched.sentinel");
    let bin = fake_plan_bins_with_direct_answer(
        "```morpheus-plan\nnot json\n```",
        "Here is the direct answer after the repairs.",
        &sentinel,
    );

    let output = orchestrator_run_json(&dir, &bin);
    assert!(
        output.status.success(),
        "a degraded answer keeps the final turn's status\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).expect("json output");
    assert_eq!(value["mode"], "plan_protocol");
    assert_eq!(value["status"], "ok");
    assert_eq!(value["ok"], true);
    assert_eq!(value["plan"]["status"], "skipped");
    assert_eq!(value["plan"]["repairs"], 2);
    assert_eq!(value["delegation"], false);
    let output_text = value["output"].as_str().unwrap();
    assert!(
        output_text.contains("Here is the direct answer"),
        "the direct answer must be shown: {output_text}"
    );
    assert!(
        !output_text.contains("not json"),
        "malformed plan JSON must never be the answer: {output_text}"
    );
    assert!(
        !sentinel.exists(),
        "a malformed plan must never dispatch implementer/reviewer"
    );
}

#[test]
fn external_orchestrator_final_answer_failure_is_not_shown_as_output() {
    let dir = temp_dir("orchestrator-final-failure");
    assert!(run(&dir, &["init"]).status.success());
    let sentinel = dir.join("dispatched.sentinel");
    let bin = fake_plan_bins_with_direct_answer("```morpheus-plan\nnot json\n```", "", &sentinel);

    let output = orchestrator_run_json(&dir, &bin);
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let value: Value = serde_json::from_slice(&output.stdout).expect("json output");
    assert_eq!(value["mode"], "plan_protocol");
    assert_eq!(value["status"], "failed");
    assert_eq!(value["ok"], false);
    assert_eq!(value["plan"]["status"], "skipped");
    assert_eq!(value["delegation"], false);
    assert_eq!(value["output"], "");
    assert!(value["error"]
        .as_str()
        .unwrap()
        .contains("did not produce a usable answer"));
    assert!(!value["output"].as_str().unwrap().contains("not json"));
    assert!(
        !sentinel.exists(),
        "a failed final answer must not dispatch implementer/reviewer"
    );
}

#[test]
fn external_orchestrator_invalid_plan_degrades_after_repairs() {
    let dir = temp_dir("orchestrator-invalid");
    assert!(run(&dir, &["init"]).status.success());
    let sentinel = dir.join("dispatched.sentinel");
    let bin = fake_plan_bins_with_direct_answer(
        "```morpheus-plan\n{\"goal\":\"   \",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"t\"}]}\n```",
        "Here is the direct answer for the invalid-plan case.",
        &sentinel,
    );

    let output = orchestrator_run_json(&dir, &bin);
    assert!(
        output.status.success(),
        "a degraded answer keeps the final turn's status\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).expect("json output");
    assert_eq!(value["mode"], "plan_protocol");
    assert_eq!(value["status"], "ok");
    assert_eq!(value["plan"]["status"], "skipped");
    assert_eq!(value["plan"]["repairs"], 2);
    assert_eq!(value["delegation"], false);
    assert!(value["output"]
        .as_str()
        .unwrap()
        .contains("Here is the direct answer"));
    assert!(!value["output"].as_str().unwrap().contains("\"goal\""));
    assert!(
        !sentinel.exists(),
        "an invalid plan must never dispatch implementer/reviewer"
    );
}

#[test]
fn external_orchestrator_missing_team_target_exits_one_without_dispatch() {
    let dir = temp_dir("orchestrator-config-missing");
    assert!(run(&dir, &["init"]).status.success());
    // Remove the worker profiles: the plan validator reports a stable
    // configuration tag, which must not enter the repair loop.
    std::fs::remove_file(
        dir.join(".morpheus")
            .join("profiles")
            .join("implementer.toml"),
    )
    .unwrap();
    std::fs::remove_file(dir.join(".morpheus").join("profiles").join("reviewer.toml")).unwrap();
    let sentinel = dir.join("dispatched.sentinel");
    let plan = "```morpheus-plan\n{\"goal\":\"ship it\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"do it\"}]}\n```";
    let bin = fake_plan_bins(plan, &sentinel);

    let output = orchestrator_run_json(&dir, &bin);
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let calls = std::fs::read_to_string(bin.join("reasonix-calls")).unwrap();
    assert_eq!(calls.trim(), "1", "config errors must not repair-loop");
    let value: Value = serde_json::from_slice(&output.stdout).expect("json output");
    assert_eq!(value["mode"], "plan_protocol");
    assert_eq!(value["status"], "blocked");
    assert_eq!(value["ok"], false);
    assert_eq!(value["delegation"], false);
    assert!(value["plan"].is_null());
    let error = value["error"].as_str().unwrap();
    assert!(
        !error.contains("[config:"),
        "machine tag must not reach the operator: {error}"
    );
    assert!(error.contains("no implementer target"), "{error}");
    assert!(value["config_command"]
        .as_str()
        .unwrap()
        .contains("/team implementer"));
    assert!(
        !sentinel.exists(),
        "a configuration error must not dispatch implementer/reviewer"
    );
}

/// A full fake `reasonix`: orchestrator plan, implementer/reviewer children, and
/// the synthesis turn, routed by the prompt marker each role receives.
fn fake_full_plan_bins(plan_result: &str, sentinel: &Path) -> PathBuf {
    let dir = temp_dir("fake-full-plan-bins");
    let envelope = |result: &str| {
        serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "duration_ms": 1,
            "num_turns": 1,
            "result": result,
            "usage": {
                "input_tokens": 1,
                "output_tokens": 1,
                "cache_read_input_tokens": 0
            }
        })
        .to_string()
    };
    let plan_json = envelope(plan_result);
    let impl_json = envelope("implemented the task");
    let rev_json = envelope("{\"verdict\":\"PASS\",\"findings\":[]}");
    let synth_json = envelope("Synthesis: PASS. The reviewer found no issues.");
    let script = format!(
        "#!/bin/sh\n\
         case \"$*\" in\n\
           *\"[MORPHEUS REVIEWER]\"*)\n\
             : > '{sentinel}'\n\
             cat <<'JSON'\n{rev_json}\nJSON\n\
             ;;\n\
           *\"[MORPHEUS IMPLEMENTER]\"*)\n\
             : > '{sentinel}'\n\
             cat <<'JSON'\n{impl_json}\nJSON\n\
             ;;\n\
           *\"MORPHEUS PLAN RESULT\"*)\n\
             cat <<'JSON'\n{synth_json}\nJSON\n\
             ;;\n\
           *)\n\
             cat <<'JSON'\n{plan_json}\nJSON\n\
             ;;\n\
         esac\n",
        sentinel = sentinel.display()
    );
    let script_path = dir.join("reasonix");
    std::fs::write(&script_path, script).unwrap();
    // If the team roster were ignored, the reviewer would fall back to its
    // profile harness (`claude`). This sentinel makes that regression visible.
    let claude = dir.join("claude");
    std::fs::write(
        &claude,
        format!("#!/bin/sh\n: > '{}.profile'\nexit 1\n", sentinel.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    for script in [&script_path, &claude] {
        let mut permissions = std::fs::metadata(script).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(script, permissions).unwrap();
    }
    dir
}

/// A fake `reasonix` whose reviewer returns prose twice and a valid verdict
/// third, so `execute_plan` must repair the format without re-running the
/// implementer.
fn fake_full_plan_bins_with_reviewer_repairs(plan_result: &str, sentinel: &Path) -> PathBuf {
    let dir = temp_dir("fake-full-plan-repairs");
    let envelope = |result: &str| {
        serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "duration_ms": 1,
            "num_turns": 1,
            "result": result,
            "usage": {
                "input_tokens": 1,
                "output_tokens": 1,
                "cache_read_input_tokens": 0
            }
        })
        .to_string()
    };
    let plan_json = envelope(plan_result);
    let impl_json = envelope("implemented the task");
    let prose_json = envelope("The reviewer prose is not JSON.");
    let rev_json = envelope("{\"verdict\":\"PASS\",\"findings\":[]}");
    let synth_json = envelope("Synthesis: PASS. The reviewer found no issues.");
    let counter = dir.join("reviewer-count");
    let script = format!(
        "#!/bin/sh\n\
         case \"$*\" in\n\
           *\"[MORPHEUS REVIEWER]\"*)\n\
             : > '{sentinel}'\n\
             n=$(cat '{counter}' 2>/dev/null || echo 0)\n\
             n=$((n+1))\n\
             echo \"$n\" > '{counter}'\n\
             if [ \"$n\" -lt 3 ]; then\n\
               cat <<'JSON'\n{prose_json}\nJSON\n\
             else\n\
               cat <<'JSON'\n{rev_json}\nJSON\n\
             fi\n\
             ;;\n\
           *\"[MORPHEUS IMPLEMENTER]\"*)\n\
             : > '{sentinel}'\n\
             cat <<'JSON'\n{impl_json}\nJSON\n\
             ;;\n\
           *\"MORPHEUS PLAN RESULT\"*)\n\
             cat <<'JSON'\n{synth_json}\nJSON\n\
             ;;\n\
           *)\n\
             cat <<'JSON'\n{plan_json}\nJSON\n\
             ;;\n\
         esac\n",
        sentinel = sentinel.display(),
        counter = counter.display()
    );
    let script_path = dir.join("reasonix");
    std::fs::write(&script_path, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(&script_path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script_path, permissions).unwrap();
    dir
}

#[test]
fn a_plan_without_a_reviewer_reports_unverified_not_pass() {
    let dir = temp_dir("orchestrator-unreviewed");
    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n",
    )
    .unwrap();
    let sentinel = dir.join("dispatched.sentinel");
    let plan = "```morpheus-plan\n{\"goal\":\"ship it\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"do it\"}]}\n```";
    let bin = fake_full_plan_bins(plan, &sentinel);

    let output = orchestrator_run_json(&dir, &bin);
    assert!(
        output.status.success(),
        "execution succeeded even though it was not reviewed\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).expect("json output");
    assert_eq!(value["plan"]["status"], "unverified", "{value}");
    assert!(value["plan"]["verdict"].is_null(), "{value}");
    assert!(value["synthesis"]
        .as_str()
        .unwrap_or_default()
        .contains("Synthesis"));
    assert!(sentinel.exists(), "the implementer step must have run");
}

#[test]
fn external_orchestrator_repairs_a_reviewer_verdict() {
    let dir = temp_dir("orchestrator-verdict-repair");
    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());
    let reviewer_profile = dir.join(".morpheus").join("profiles").join("reviewer.toml");
    let profile = std::fs::read_to_string(&reviewer_profile)
        .unwrap()
        .replace("barricade = true", "barricade = false");
    assert!(!profile.contains("barricade = true"));
    std::fs::write(&reviewer_profile, profile).unwrap();
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n\
         reviewer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n",
    )
    .unwrap();
    let sentinel = dir.join("dispatched.sentinel");
    let plan = "```morpheus-plan\n{\"goal\":\"ship it\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"do it\"},{\"id\":\"s2\",\"role\":\"reviewer\",\"task\":\"check it\",\"depends_on\":[\"s1\"]}],\"max_rounds\":1}\n```";
    let bin = fake_full_plan_bins_with_reviewer_repairs(plan, &sentinel);

    let output = orchestrator_run_json(&dir, &bin);
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).expect("json output");
    assert_eq!(value["plan"]["status"], "pass");
    assert_eq!(value["plan"]["verdict_repairs"], 2);
    let steps = value["plan"]["steps"].as_array().unwrap();
    assert_eq!(
        steps
            .iter()
            .filter(|step| step["role"] == "reviewer")
            .count(),
        3,
        "initial reviewer plus two format repairs: {steps:?}"
    );
    assert_eq!(value["synthesis_exit"], 0);
}

#[test]
fn pane_eof_returns_the_last_failed_turn_status() {
    let dir = temp_dir("pane-failed-exit");
    assert!(run(&dir, &["init"]).status.success());
    let bin = temp_dir("fake-failing-reasonix");
    let script = bin.join("reasonix");
    std::fs::write(&script, "#!/bin/sh\nexit 2\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script, permissions).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let mut child = base(&dir)
        .arg("pane")
        .args(["--role", "orchestrator", "--harness", "reasonix"])
        .env("PATH", path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn morpheus pane");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(b"hello\n")
        .unwrap();
    let output = child.wait_with_output().expect("wait morpheus pane");
    assert_eq!(
        output.status.code(),
        Some(1),
        "a failed pane turn must not report success at EOF\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn external_orchestrator_runs_a_valid_plan_and_synthesizes() {
    let dir = temp_dir("orchestrator-valid");
    assert!(run(&dir, &["init"]).status.success());
    // A trusted workspace team.toml must win over the reviewer profile
    // (claude). The reviewer child therefore reaches the fake reasonix, not a
    // real claude install.
    assert!(run(&dir, &["trust"]).status.success());
    // The default reviewer must validate the verdict inside the native
    // transport envelope with its artifact policy still enabled.
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n\
         reviewer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n",
    )
    .unwrap();
    let sentinel = dir.join("dispatched.sentinel");
    let plan = "```morpheus-plan\n{\"goal\":\"ship it\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"do it\"},{\"id\":\"s2\",\"role\":\"reviewer\",\"task\":\"check it\",\"depends_on\":[\"s1\"]}],\"max_rounds\":1}\n```";
    let bin = fake_full_plan_bins(plan, &sentinel);

    let output = orchestrator_run_json(&dir, &bin);
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value: Value = serde_json::from_slice(&output.stdout).expect("json output");
    assert_eq!(value["mode"], "plan_protocol");
    assert_eq!(value["status"], "pass");
    assert_eq!(value["ok"], true);
    assert_eq!(value["exit_code"], 0);
    assert_eq!(value["plan"]["status"], "pass");
    assert_eq!(value["plan"]["steps"].as_array().unwrap().len(), 2);
    assert_eq!(value["plan"]["verdict"], "PASS");
    assert!(value["synthesis"]
        .as_str()
        .unwrap()
        .contains("Synthesis: PASS"));
    assert_eq!(value["synthesis_exit"], 0);
    assert!(
        sentinel.exists(),
        "the plan's reviewer child must have dispatched through /team"
    );
    assert!(
        !PathBuf::from(format!("{}.profile", sentinel.display())).exists(),
        "the reviewer must use the /team harness, not the profile fallback"
    );

    let journal = std::fs::read_dir(profile_state_dir(&dir).join("plans"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let plan_run: Value = serde_json::from_slice(&std::fs::read(journal).unwrap()).unwrap();
    let search = |query: &str| json_of(&run_json(&dir, &["sessions", "search", query]));
    let primary = search("harness:morpheus");
    assert_eq!(primary["total"], 1, "{primary}");
    assert_eq!(primary["sessions"][0]["id"], plan_run["tab"]);
    assert!(primary["sessions"][0]["lineage"].is_null());
    assert_eq!(search("agents:true harness:morpheus")["total"], 3);
    for (step, role) in [("s1", "implementer"), ("s2", "reviewer")] {
        let filtered = search(&format!("role:{role}"));
        assert_eq!(filtered["total"], 1, "{filtered}");
        let child = &filtered["sessions"][0];
        assert_eq!(child["is_child"], true);
        assert_eq!(
            child["lineage"],
            json!({
                "parent_conversation_id": plan_run["tab"], "root_conversation_id": plan_run["tab"],
                "run_id": plan_run["id"], "task_id": step, "role": role, "agent_id": child["id"],
            })
        );
        let label = child["label"].as_str().unwrap();
        let inspect = json_of(&run_json(&dir, &["sessions", "inspect", label]));
        assert_eq!(inspect["session"], *child);
        assert_eq!(inspect["total_messages"], 0, "metadata must not replay");
        let human = stdout(&run(&dir, &["sessions", "inspect", label]));
        assert!(human.contains(&format!("{role} · step {step}")), "{human}");
        assert!(human.contains(plan_run["id"].as_str().unwrap()), "{human}");
    }
    assert_eq!(search("agents:false role:reviewer")["total"], 0);
}

#[test]
fn top_level_and_malformed_dispatch_context_leave_primary_tabs_alone() {
    let dir = temp_dir("primary-lineage");
    assert!(run(&dir, &["init"]).status.success());
    let bin = fake_reasonix();
    for (tab, context) in [
        ("primary", None),
        ("broken", Some("{")),
        ("empty", Some("{}")),
    ] {
        let mut cmd = base(&dir);
        cmd.env_remove("MORPHEUS_DISPATCH_DEPTH")
            .env_remove("MORPHEUS_LIVE_CHILD")
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .args([
                "--json",
                "--tab",
                tab,
                "run",
                "--role",
                "implementer",
                "--harness",
                "reasonix",
            ]);
        if let Some(context) = context {
            cmd.env("MORPHEUS_DISPATCH_DEPTH", "1")
                .args(["--session-lineage", context]);
        }
        let output = cmd.arg("ordinary task").output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let inspected = json_of(&run_json(&dir, &["sessions", "inspect", tab]));
        assert_eq!(inspected["session"]["is_child"], false, "{inspected}");
        assert!(inspected["session"]["lineage"].is_null());
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn pane_live_turn_prints_clean_text_and_one_muted_footer() {
    let dir = temp_dir("pane-live");
    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());
    let imp_path = dir
        .join(".morpheus")
        .join("profiles")
        .join("implementer.toml");
    let imp = std::fs::read_to_string(&imp_path).unwrap();
    let imp = set_toml_string(&imp, "harness", "reasonix");
    let imp = set_toml_string(&imp, "adapter_tier", "wire_overlay");
    let imp = set_toml_string(&imp, "model", "deepseek-v4.1-pro");
    std::fs::write(&imp_path, imp).unwrap();
    let bin = fake_reasonix();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let mut child = base(&dir)
        .arg("pane")
        .env("PATH", path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn morpheus pane");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(b"hello reasonix\n/quit\n")
        .unwrap();
    let output = child.wait_with_output().expect("wait morpheus pane");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);

    // The assistant's real prose, not a JSON event line.
    assert!(text.contains("Hello from the fake reasonix."));
    assert!(!text.contains("\"type\":\"result\""));
    assert!(!text.contains("usage"));
    // Header printed once at startup, never repeated per turn.
    assert_eq!(
        text.matches("morpheus · implementer · reasonix · deepseek-v4.1-pro · Pending")
            .count(),
        1
    );
    // No ribbon or `── output ──` banner before the reply.
    assert!(!text.contains("[MORPHEUS] implementer"));
    assert!(!text.contains("── output · "));
    // Exactly one subtle muted footer with real stats, no Rust debug output.
    let footer = text
        .lines()
        .find(|line| line.contains("(96% cached)"))
        .expect("stats footer");
    assert_eq!(footer, "ok · 2.2s · 7,319 in (96% cached) · 3 out · seq 2");
    assert!(!text.contains("Some("));
}

#[test]
fn opencode_dry_run_builds_the_official_headless_command() {
    let dir = temp_dir("opencode-cli");
    assert!(run(&dir, &["init"]).status.success());
    // opencode documents no CLI tool-allowlist flag. Use a profile that does
    // not request toolset or prompt-section restriction so the official
    // command is exactly the documented one.
    std::fs::write(
        dir.join(".morpheus")
            .join("profiles")
            .join("opencode_probe.toml"),
        r#"
role = "opencode_probe"
harness = "opencode"
adapter_tier = "wire_overlay"
provider = "local"
model = "deterministic"
model_tier = "frontier"
toolsets = []
prompt_sections = []
workspaces = ["repo_read"]
allow_freehand = false
allow_handle_receipts = false
allow_edg = false
allow_budget_meter = false
barricade = false

[policy]
freehand = "off"
toolsets = []
prompt_sections = []
receipts = "full"
edg = "off"
budget_meter = "off"
"#,
    )
    .unwrap();

    let output = run_json(
        &dir,
        &[
            "--permission",
            "allow",
            "run",
            "--role",
            "opencode_probe",
            "--harness",
            "opencode",
            "--dry-run",
            "review this",
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["status"], "preview");
    assert_eq!(value["mode"], "native_cli");
    assert_eq!(value["harness"], "opencode");
    assert_eq!(value["adapter_tier"], "wire_overlay");
    assert_eq!(value["command"]["program"], "opencode");
    let args: Vec<&str> = value["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(
        args,
        vec![
            "run",
            "--format",
            "json",
            "--archived",
            "--auto",
            "review this",
            "-m",
            "deterministic"
        ]
    );

    // The default `ask` posture must not silently pre-approve opencode; only an
    // explicit `allow` posture gets the documented `--auto` flag.
    let safe = run_json(
        &dir,
        &[
            "run",
            "--role",
            "opencode_probe",
            "--harness",
            "opencode",
            "--dry-run",
            "review this",
        ],
    );
    assert!(safe.status.success(), "{}", stdout(&safe));
    let safe_value = json_of(&safe);
    let safe_args: Vec<&str> = safe_value["command"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(
        safe_args,
        vec![
            "run",
            "--format",
            "json",
            "--archived",
            "review this",
            "-m",
            "deterministic"
        ]
    );

    let rows = ledger_rows(&dir);
    assert_eq!(rows.last().unwrap()["kind"], "RequestShaped");
    assert_eq!(rows.last().unwrap()["harness"], "opencode");
}

#[test]
fn opencode_without_a_tool_flag_refuses_instead_of_emulating_one() {
    let dir = temp_dir("opencode-no-tool-flag");
    assert!(run(&dir, &["init"]).status.success());

    let output = run_json(
        &dir,
        &[
            "run",
            "--role",
            "reviewer",
            "--harness",
            "opencode",
            "--dry-run",
            "review this",
        ],
    );
    assert!(!output.status.success());
    let value = json_of(&output);
    assert_eq!(value["status"], "refused");
    assert_eq!(value["reason"], "unsupported_adapter_axis");

    let rows = ledger_rows(&dir);
    assert_eq!(rows.last().unwrap()["kind"], "DeliveryRefused");
    assert_eq!(rows.last().unwrap()["reason"], "unsupported_adapter_axis");
}

#[test]
fn hash_verifier_exits_zero_only_for_a_mark() {
    let dir = temp_dir("verify-hash");
    let artifact = dir.join("artifact.txt");
    std::fs::write(&artifact, b"hello").unwrap();
    let artifact_arg = artifact.to_str().unwrap();

    let good = run_json(
        &dir,
        &[
            "verify",
            "hash",
            "--task",
            "task_1",
            "--claim",
            "artifact is hello",
            "--artifact",
            artifact_arg,
            "--expected",
            HELLO_SHA256,
        ],
    );
    assert!(good.status.success(), "{}", stdout(&good));
    let value = json_of(&good);
    assert_eq!(value["status"], "marked");
    assert_eq!(value["mark_state"], "Marked");
    assert_eq!(value["verifier"], "file_sha256");
    assert_eq!(value["artifact_sha256"], HELLO_SHA256);

    let rows = ledger_rows(&dir);
    assert_eq!(rows.last().unwrap()["kind"], "MarkRecorded");

    let bad = run_json(
        &dir,
        &[
            "verify",
            "hash",
            "--task",
            "task_1",
            "--claim",
            "artifact is hello",
            "--artifact",
            artifact_arg,
            "--expected",
            &"0".repeat(64),
        ],
    );
    assert!(!bad.status.success());
    let value = json_of(&bad);
    assert_eq!(value["status"], "failed");
    assert_eq!(value["mark_state"], "Failed");

    let rows = ledger_rows(&dir);
    assert_eq!(rows.last().unwrap()["kind"], "VerificationFailed");
}

#[test]
fn command_verifier_records_a_mark() {
    let dir = temp_dir("verify-cmd");
    let artifact = dir.join("artifact.txt");
    std::fs::write(&artifact, b"hello").unwrap();

    let output = run_json(
        &dir,
        &[
            "verify",
            "cmd",
            "--task",
            "task_cmd",
            "--claim",
            "true exits zero",
            "--artifact",
            artifact.to_str().unwrap(),
            "--",
            "sh",
            "-c",
            "true",
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["status"], "marked");
    assert_eq!(value["verifier"], "command");
    assert_eq!(ledger_rows(&dir).last().unwrap()["kind"], "MarkRecorded");
}

#[test]
fn edelweiss_verifier_marks_the_frozen_core() {
    let dir = temp_dir("verify-edelweiss");
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let core = workspace.join("morpheus-core");
    let lock = core.join("spec.edw.lock.json");

    let output = run_json(
        &dir,
        &[
            "verify",
            "edelweiss",
            core.to_str().unwrap(),
            "--lock",
            lock.to_str().unwrap(),
            "--task",
            "phase2b",
            "--claim",
            "morpheus-core verifies against its lockfile",
        ],
    );
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["status"], "marked");
    assert_eq!(value["verifier"], "edelweiss");
    assert_eq!(value["mark_state"], "Marked");
    assert_eq!(value["artifact_sha256"].as_str().unwrap().len(), 64);
    assert_eq!(ledger_rows(&dir).last().unwrap()["kind"], "MarkRecorded");
}

#[test]
fn swap_seals_and_displays_a_handoff_packet() {
    let dir = temp_dir("swap");
    let handle = format!("sha256:{}", "a".repeat(64));
    // Record a Mark first so the packet carries a verified state.
    let artifact = dir.join("artifact.txt");
    std::fs::write(&artifact, b"hello").unwrap();
    assert!(run_json(
        &dir,
        &[
            "verify",
            "hash",
            "--task",
            "task_swap",
            "--claim",
            "artifact is hello",
            "--artifact",
            artifact.to_str().unwrap(),
            "--expected",
            HELLO_SHA256,
        ],
    )
    .status
    .success());

    let output = run_json(
        &dir,
        &[
            "swap",
            "--from",
            "agy",
            "--to",
            "claude",
            "--intent",
            "Keep the gates exactly as specified.",
            "--handles",
            &format!("{handle},sha256:{}", "b".repeat(64)),
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["status"], "sealed");
    assert_eq!(value["verified"], true);
    assert_eq!(value["packet"]["source_harness"], "agy");
    assert_eq!(value["packet"]["target_harness"], "claude");
    assert_eq!(value["packet"]["latest_mark_state"], "Marked");
    assert_eq!(
        value["packet"]["verbatim_user_intent_and_rules"],
        "Keep the gates exactly as specified."
    );
    assert_eq!(
        value["packet"]["memory_and_artifact_handles"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(value["packet_sha256"].as_str().unwrap().len(), 64);
    assert_eq!(value["packet"]["packet_sha256"], value["packet_sha256"]);
}

#[test]
fn swap_between_external_harnesses_and_the_builtin_loop_is_allowed() {
    let dir = temp_dir("swap-builtin");
    let output = run_json(
        &dir,
        &[
            "swap",
            "--from",
            "reasonix",
            "--to",
            "builtin",
            "--intent",
            "Hand the thread to the built-in loop.",
        ],
    );
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["packet"]["target_harness"], "builtin");
}

#[test]
fn ledger_verify_and_stats_are_honest_about_refusals() {
    let dir = temp_dir("ledger-stats");
    assert!(run(&dir, &["init"]).status.success());
    let refused = run(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--tier",
            "lower",
            "--freehand",
            "on",
            "--dry-run",
            "refuse me",
        ],
    );
    assert!(!refused.status.success());

    let verify = run_json(&dir, &["ledger", "verify"]);
    assert!(verify.status.success());
    let value = json_of(&verify);
    assert_eq!(value["verified"], true);
    assert_eq!(value["rows"], 1);

    let stats = run_json(&dir, &["ledger", "stats"]);
    assert!(stats.status.success());
    let value = json_of(&stats);
    assert_eq!(value["refusals"], 1);
    assert_eq!(value["refusals_by_reason"]["below_tier_crossover"], 1);
    assert_eq!(value["marks"], 0);
    assert_eq!(value["turns"], 0);
}

#[test]
fn cards_require_a_mark_and_search_after_rebuild() {
    let dir = temp_dir("cards");
    assert!(run(&dir, &["init"]).status.success());

    let rejected = run_json(
        &dir,
        &[
            "cards",
            "promote",
            "--slug",
            "ownership",
            "--scope",
            "morpheus/runtime",
            "--mark-ref",
            "mark_1",
            "--summary",
            "Ownership rules",
            "--body",
            "Durable body about ownership and borrowing.",
        ],
    );
    assert!(
        !rejected.status.success(),
        "an invented mark ref must not promote"
    );
    assert!(std::fs::read_dir(profile_state_dir(&dir).join("cards"))
        .unwrap()
        .next()
        .is_none());

    // A real deterministic Mark, then the automatic card it creates.
    let artifact = dir.join("artifact.txt");
    std::fs::write(&artifact, b"hello").unwrap();
    let verified = run_json(
        &dir,
        &[
            "verify",
            "hash",
            "--task",
            "ownership",
            "--claim",
            "Ownership rules are enforced",
            "--artifact",
            artifact.to_str().unwrap(),
            "--expected",
            HELLO_SHA256,
        ],
    );
    assert!(verified.status.success(), "{}", stdout(&verified));
    assert_eq!(json_of(&verified)["mark_state"], "Marked");

    let auto = run_json(&dir, &["cards", "list"]);
    let auto_cards = json_of(&auto)["cards"].as_array().unwrap().clone();
    assert_eq!(
        auto_cards.len(),
        1,
        "verify should promote a card automatically"
    );
    assert!(auto_cards[0]["slug"]
        .as_str()
        .unwrap()
        .starts_with("verified-ownership"));

    // An explicit card may reference the real Mark (task id is accepted).
    let marked = run_json(
        &dir,
        &[
            "cards",
            "promote",
            "--slug",
            "ownership",
            "--scope",
            "morpheus/runtime",
            "--mark-ref",
            "ownership",
            "--summary",
            "Ownership rules",
            "--body",
            "Durable body about ownership and borrowing.",
        ],
    );
    assert!(marked.status.success(), "{}", stdout(&marked));
    let value = json_of(&marked);
    assert_eq!(value["status"], "promoted");
    assert_eq!(value["card"]["slug"], "ownership");
    let handle = value["card"]["handle"].as_str().unwrap().to_string();

    let rebuild = run_json(&dir, &["cards", "rebuild"]);
    assert!(rebuild.status.success());
    assert_eq!(json_of(&rebuild)["indexed"], 2);

    let search = run_json(&dir, &["cards", "search", "ownership"]);
    assert!(search.status.success());
    let value = json_of(&search);
    assert!(!value["hits"].as_array().unwrap().is_empty());
    assert!(value["hits"]
        .as_array()
        .unwrap()
        .iter()
        .any(|hit| hit["slug"] == "ownership"));

    let list = run_json(&dir, &["cards", "list"]);
    assert_eq!(json_of(&list)["cards"].as_array().unwrap().len(), 2);

    let handles = run_json(&dir, &["handles", "list"]);
    assert_eq!(json_of(&handles)["handles"].as_array().unwrap().len(), 2);

    let blob = run_json(&dir, &["handles", "get", &handle]);
    assert!(blob.status.success());
    let value = json_of(&blob);
    assert_eq!(value["text"], "Durable body about ownership and borrowing.");
    assert_eq!(value["bytes"], 43);
}

#[test]
fn learn_turns_a_mark_into_memory_without_duplicating_it() {
    let dir = temp_dir("learn");
    assert!(run(&dir, &["init"]).status.success());

    // Nothing to learn from yet.
    let empty = run(&dir, &["learn"]);
    assert!(!empty.status.success());
    assert!(String::from_utf8_lossy(&empty.stderr).contains("no Marked ledger row"));

    let artifact = dir.join("artifact.txt");
    std::fs::write(&artifact, b"hello").unwrap();
    let verified = run_json(
        &dir,
        &[
            "verify",
            "hash",
            "--task",
            "learn",
            "--claim",
            "artifact is hello",
            "--artifact",
            artifact.to_str().unwrap(),
            "--expected",
            HELLO_SHA256,
        ],
    );
    assert!(verified.status.success(), "{}", stdout(&verified));

    let before = run_json(&dir, &["cards", "list"]);
    assert_eq!(json_of(&before)["cards"].as_array().unwrap().len(), 1);

    let learned = run_json(&dir, &["learn", "--mark", "learn"]);
    assert!(learned.status.success(), "{}", stdout(&learned));
    let value = json_of(&learned);
    assert_eq!(value["status"], "learned");
    assert_eq!(value["distilled"], false);
    assert_eq!(value["card"]["slug"], "verified-learn");
    assert_eq!(value["card"]["origin"], "verified");
    // The summary is generated by the verifier from its evidence...
    let summary = value["card"]["summary"].as_str().unwrap();
    assert!(
        summary.contains("artifact.txt") && summary.contains("sha256"),
        "{summary}"
    );
    assert!(!summary.contains("artifact is hello"), "{summary}");
    // ...and the caller's claim stays in the ledger, out of the card.
    let body = value["card"]["body"].as_str().unwrap();
    assert!(body.contains("verifier: file_sha256"), "{body}");
    assert!(!body.contains("claim:"), "{body}");
    assert!(body.contains(HELLO_SHA256), "{body}");

    // Learning upgrades the card verify wrote; it does not add a second one.
    let after = run_json(&dir, &["cards", "list"]);
    assert_eq!(json_of(&after)["cards"].as_array().unwrap().len(), 1);

    // An unknown mark is refused, not guessed.
    let missing = run(&dir, &["learn", "--mark", "not-a-mark"]);
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("no Marked ledger row matches"));
}

#[test]
fn pane_runs_a_scripted_session_under_the_same_chrome() {
    let dir = temp_dir("pane");
    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());
    let imp_path = dir
        .join(".morpheus")
        .join("profiles")
        .join("implementer.toml");
    let imp = std::fs::read_to_string(&imp_path).unwrap();
    let imp = set_toml_string(&imp, "harness", "reasonix");
    let imp = set_toml_string(&imp, "adapter_tier", "wire_overlay");
    let imp = set_toml_string(&imp, "model", "deepseek-v4.1-pro");
    std::fs::write(&imp_path, imp).unwrap();
    let output = run_with_stdin(
        &dir,
        &["pane"],
        "/status\n/role implementer\n/dry-run\nfix the pane\n/ledger 3\n/help\n/quit\n",
    );
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    // One calm status line that carries the whole pane state.
    assert!(text.contains("morpheus · implementer · reasonix · deepseek-v4.1-pro · Pending"));
    // The old ribbon and per-turn output banner are gone.
    assert!(!text.contains("[MORPHEUS] implementer"));
    assert!(!text.contains("── output · "));
    assert!(text.contains("COMMAND PREVIEW"));
    assert!(text.contains("RequestShaped"));
    assert!(!text.contains('\x1b'));

    let rows = ledger_rows(&dir);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["kind"], "RequestShaped");
}

#[test]
fn pane_expands_a_project_command_after_a_handoff() {
    let dir = temp_dir("pane-command-handoff");
    assert!(run(&dir, &["init"]).status.success());
    let commands = dir.join(".morpheus/commands");
    std::fs::create_dir_all(&commands).unwrap();
    std::fs::write(commands.join("review.md"), "Review the change at $1\n").unwrap();

    let mut child = base(&dir)
        .env("MORPHEUS_TRUST_WORKSPACE", "1")
        .arg("pane")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn morpheus pane");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(b"/role implementer\n/swap hashmal-py\n/dry-run\n/review src/lib.rs\n/quit\n")
        .unwrap();
    let output = child.wait_with_output().expect("wait morpheus pane");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("[MORPHEUS HANDOFF"), "{text}");
    assert!(
        text.contains("Review the change at src/lib.rs"),
        "expanded body must follow the handoff: {text}"
    );
    assert!(
        !text.contains("/review src/lib.rs"),
        "the literal command must not reach the shaped body: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn learn_stores_an_operator_note_without_a_mark_or_model() {
    let dir = temp_dir("learn-note");
    assert!(run(&dir, &["init"]).status.success());

    let learned = run_json(&dir, &["learn", "the", "flaky", "test", "is", "TestFoo"]);
    assert!(learned.status.success(), "{}", stdout(&learned));
    let value = json_of(&learned);
    assert_eq!(value["status"], "learned");
    assert!(value["mark_seq"].is_null());
    assert!(value["model"].is_null());
    assert_eq!(value["card"]["origin"], "operator");
    assert_eq!(value["card"]["summary"], "the flaky test is TestFoo");
    assert_eq!(value["card"]["pending_echo"], true);
    assert_eq!(value["card"]["mark_ref"], "");

    // Stored on disk, listed, and searchable once indexed.
    let list = run_json(&dir, &["cards", "list"]);
    let cards = json_of(&list)["cards"].as_array().unwrap().clone();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["origin"], "operator");

    // A note is verbatim: pairing it with evidence or a model is refused.
    let conflict = run(&dir, &["learn", "--mark", "x", "some", "text"]);
    assert!(!conflict.status.success());

    // The same text is idempotent.
    let again = run_json(&dir, &["learn", "the", "flaky", "test", "is", "TestFoo"]);
    assert!(again.status.success(), "{}", stdout(&again));
    assert_eq!(json_of(&again)["card"]["slug"], value["card"]["slug"]);
    assert_eq!(
        json_of(&run_json(&dir, &["cards", "list"]))["cards"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn unlearn_forgets_one_card_and_refuses_ambiguity() {
    let dir = temp_dir("unlearn");
    assert!(run(&dir, &["init"]).status.success());

    // An empty store has nothing to forget.
    let empty = run_json(&dir, &["unlearn", "--last"]);
    assert!(!empty.status.success());
    assert_eq!(json_of(&empty)["status"], "missing");

    let learned = run_json(&dir, &["learn", "the", "flaky", "test", "is", "TestFoo"]);
    assert!(learned.status.success(), "{}", stdout(&learned));
    let slug = json_of(&learned)["card"]["slug"]
        .as_str()
        .unwrap()
        .to_string();

    let forgotten = run_json(&dir, &["unlearn", &slug]);
    assert!(forgotten.status.success(), "{}", stdout(&forgotten));
    assert_eq!(json_of(&forgotten)["status"], "forgotten");
    assert_eq!(json_of(&forgotten)["card"]["slug"], slug);
    assert!(json_of(&run_json(&dir, &["cards", "list"]))["cards"]
        .as_array()
        .unwrap()
        .is_empty());

    // Two cards sharing a word: a substring must not guess.
    assert!(run_json(&dir, &["learn", "release", "is", "Thursday"])
        .status
        .success());
    assert!(run_json(&dir, &["learn", "release", "is", "Friday"])
        .status
        .success());
    let ambiguous = run_json(&dir, &["unlearn", "release"]);
    assert!(!ambiguous.status.success());
    assert_eq!(json_of(&ambiguous)["status"], "ambiguous");
    assert_eq!(
        json_of(&ambiguous)["candidates"].as_array().unwrap().len(),
        2
    );
    assert_eq!(
        json_of(&run_json(&dir, &["cards", "list"]))["cards"]
            .as_array()
            .unwrap()
            .len(),
        2,
        "ambiguity must delete nothing"
    );

    // `--last` forgets the newest of the two.
    let last = run_json(&dir, &["unlearn", "--last"]);
    assert!(last.status.success(), "{}", stdout(&last));
    assert_eq!(json_of(&last)["card"]["summary"], "release is Friday");
}

#[test]
fn unlearn_keeps_a_verified_mark_and_the_card_can_be_rebuilt() {
    let dir = temp_dir("unlearn-verified");
    assert!(run(&dir, &["init"]).status.success());
    let artifact = dir.join("artifact.txt");
    std::fs::write(&artifact, b"hello").unwrap();
    let verified = run_json(
        &dir,
        &[
            "verify",
            "hash",
            "--task",
            "forget",
            "--claim",
            "artifact is hello",
            "--artifact",
            artifact.to_str().unwrap(),
            "--expected",
            HELLO_SHA256,
        ],
    );
    assert!(verified.status.success(), "{}", stdout(&verified));

    let card = json_of(&run_json(&dir, &["cards", "list"]))["cards"][0].clone();
    let slug = card["slug"].as_str().unwrap().to_string();
    let forgotten = run_json(&dir, &["unlearn", &slug]);
    assert!(forgotten.status.success(), "{}", stdout(&forgotten));
    assert!(json_of(&run_json(&dir, &["cards", "list"]))["cards"]
        .as_array()
        .unwrap()
        .is_empty());

    // The Mark survived, so learning from it rebuilds the same card.
    let rebuilt = run_json(&dir, &["learn", "--mark", "forget"]);
    assert!(rebuilt.status.success(), "{}", stdout(&rebuilt));
    assert_eq!(json_of(&rebuilt)["card"]["slug"], slug);
    assert_eq!(
        json_of(&run_json(&dir, &["cards", "list"]))["cards"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn pane_unlearn_lists_slugs_then_forgets_one() {
    let dir = temp_dir("pane-unlearn");
    assert!(run(&dir, &["init"]).status.success());
    let learned = run_json(&dir, &["learn", "the", "release", "is", "on", "Thursdays"]);
    assert!(learned.status.success(), "{}", stdout(&learned));
    let slug = json_of(&learned)["card"]["slug"]
        .as_str()
        .unwrap()
        .to_string();

    let listing = run_with_stdin(&dir, &["pane"], "/unlearn\n/quit\n");
    assert!(listing.status.success(), "{}", stdout(&listing));
    let text = stdout(&listing);
    assert!(text.contains(&slug), "{text}");
    assert!(text.contains("/unlearn <slug>"), "{text}");

    let removed = run_with_stdin(&dir, &["pane"], &format!("/unlearn {slug}\n/quit\n"));
    assert!(removed.status.success(), "{}", stdout(&removed));
    assert!(
        stdout(&removed).contains("forgotten"),
        "{}",
        stdout(&removed)
    );
    assert!(json_of(&run_json(&dir, &["cards", "list"]))["cards"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn unlearn_accepts_a_bare_last_and_cards_list_reports_corruption() {
    let dir = temp_dir("unlearn-last");
    assert!(run(&dir, &["init"]).status.success());
    assert!(run_json(&dir, &["learn", "release", "is", "Thursday"])
        .status
        .success());
    assert!(run_json(&dir, &["learn", "release", "is", "Friday"])
        .status
        .success());

    // The TUI spells it `/unlearn last`; the CLI should accept it too.
    let last = run_json(&dir, &["unlearn", "last"]);
    assert!(last.status.success(), "{}", stdout(&last));
    assert_eq!(json_of(&last)["card"]["summary"], "release is Friday");
    assert_eq!(
        json_of(&run_json(&dir, &["cards", "list"]))["cards"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // A corrupt file is reported, and it does not hide the good card.
    let cards_dir = profile_state_dir(&dir).join("cards");
    std::fs::write(cards_dir.join("broken.md"), b"not a card\n").unwrap();
    let listed = run_json(&dir, &["cards", "list"]);
    assert!(listed.status.success(), "{}", stdout(&listed));
    let value = json_of(&listed);
    assert_eq!(value["cards"].as_array().unwrap().len(), 1);
    assert_eq!(value["skipped"].as_array().unwrap().len(), 1);
    let human = run(&dir, &["cards", "list"]);
    assert!(human.status.success());
    assert!(stdout(&human).contains("skipped 1 unreadable card"));
}

#[test]
fn status_and_unlearn_listing_survive_a_corrupt_card() {
    let dir = temp_dir("status-corrupt");
    assert!(run(&dir, &["init"]).status.success());
    let learned = run_json(&dir, &["learn", "widgets", "are", "blue"]);
    assert!(learned.status.success(), "{}", stdout(&learned));
    let slug = json_of(&learned)["card"]["slug"]
        .as_str()
        .unwrap()
        .to_string();
    std::fs::write(
        profile_state_dir(&dir).join("cards/broken.md"),
        b"not a card\n",
    )
    .unwrap();

    // `status` is the diagnostic command; one bad card file must not hide it.
    let status = run_json(&dir, &["status"]);
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    let value = json_of(&status);
    assert_eq!(value["cards"], 1);
    assert_eq!(value["skipped_cards"], 1);
    let human = run(&dir, &["status"]);
    assert!(human.status.success());
    assert!(stdout(&human).contains("unreadable"), "{}", stdout(&human));

    // `/unlearn` with no argument must still list the good card.
    let listing = run_with_stdin(&dir, &["pane"], "/unlearn\n/quit\n");
    assert!(listing.status.success(), "{}", stdout(&listing));
    let text = stdout(&listing);
    assert!(text.contains(&slug), "{text}");
    assert!(!text.contains("no cards to forget"), "{text}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_missing_workspace_is_an_error_but_init_creates_it() {
    let dir = temp_dir("missing-dir");
    let missing = dir.join("not-yet");

    let status = run(&missing, &["status"]);
    assert!(!status.status.success());
    assert!(
        String::from_utf8_lossy(&status.stderr).contains("does not exist"),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(!missing.exists(), "a typo must not create a workspace");

    let init = run(&missing, &["init"]);
    assert!(init.status.success(), "{}", stdout(&init));
    assert!(missing.is_dir());
}

#[test]
fn init_names_the_tab_status_reuses_after_parent_steps_climb_out() {
    // `work/a/missing/../../x` climbs out of `a` back into `work`, just as
    // `create_dir_all` does, so the tab `init` prints before the directory
    // exists must be the tab `status` resolves afterwards.
    let root = temp_dir("tab-parents");
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    // `a` exists, so `a/missing/../../x` must climb past it into `work`.
    std::fs::create_dir_all(work.join("a")).unwrap();

    for relative in [
        "a/missing/../../x",
        "new3/../../a",
        "new2/../..",
        "missing/..",
    ] {
        let target = work.join(relative);
        let init = run_json(&target, &["init"]);
        assert!(init.status.success(), "{relative}: {}", stdout(&init));
        let init_tab = json_of(&init)["tab"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(!init_tab.is_empty(), "{relative}: no tab printed");

        let status = run_json(&target, &["status"]);
        assert!(status.status.success(), "{relative}: {}", stdout(&status));
        let status_tab = json_of(&status)["tab"].as_str().unwrap().to_string();
        assert_eq!(
            init_tab, status_tab,
            "{relative}: init named a tab status never uses"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn pane_learn_distills_the_newest_mark() {
    let dir = temp_dir("pane-learn");
    assert!(run(&dir, &["init"]).status.success());
    let artifact = dir.join("artifact.txt");
    std::fs::write(&artifact, b"hello").unwrap();
    let verified = run_json(
        &dir,
        &[
            "verify",
            "hash",
            "--task",
            "pane",
            "--claim",
            "artifact is hello",
            "--artifact",
            artifact.to_str().unwrap(),
            "--expected",
            HELLO_SHA256,
        ],
    );
    assert!(verified.status.success(), "{}", stdout(&verified));

    let output = run_with_stdin(&dir, &["pane"], "/learn\n/quit\n");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("learned verified-pane"), "{text}");
    assert!(text.contains("verifier: file_sha256"), "{text}");
    assert!(!text.contains("claim: artifact is hello"), "{text}");

    let cards = run_json(&dir, &["cards", "list"]);
    let cards = json_of(&cards)["cards"].as_array().unwrap().clone();
    assert_eq!(cards.len(), 1, "learn must upgrade, not duplicate");
    assert_eq!(cards[0]["slug"], "verified-pane");
}

#[test]
fn pane_can_drive_the_builtin_loop_under_the_same_chrome() {
    let dir = temp_dir("pane-builtin");
    assert!(run(&dir, &["init"]).status.success());
    let output = run_with_stdin(
        &dir,
        &["pane", "--harness", "morpheus", "--provider", "openai"],
        "/role implementer\n/harness morpheus\n/dry-run\nuse the builtin loop\n/quit\n",
    );
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    assert!(text.contains("morpheus · implementer · morpheus (built-in)"));
    assert!(text.contains("SHAPED REQUEST · built-in loop"));
    assert!(text.contains("openai"));
    assert!(!text.contains("── output · "));

    let rows = ledger_rows(&dir);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["kind"], "RequestShaped");
    assert_eq!(rows[0]["harness"], "morpheus");
}

#[test]
fn bare_invocation_prints_an_inviting_quick_start() {
    let dir = temp_dir("overview");
    let output = run(&dir, &[]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("[MORPHEUS] control pane"));
    assert!(text.contains("quick start"));
    assert!(text.contains("morpheus init"));
    assert!(text.contains("not initialized"));
    // The overview is read-only.
    assert!(!dir.join("logs").exists());
}

#[test]
fn unknown_role_and_harness_fail_cleanly_as_json() {
    let dir = temp_dir("errors");
    let output = run_json(&dir, &["run", "--role", "does-not-exist", "--dry-run", "x"]);
    assert!(!output.status.success());
    let value = json_of(&output);
    assert_eq!(value["status"], "error");
    assert!(value["error"].as_str().unwrap().contains("unknown profile"));
}

#[test]
fn pinned_dir_profile_isolates_cli_state_outside_workspace() {
    let root = temp_dir("profile-isolation");
    let workspace = root.join("hashmal-repo");
    let xdg_config = root.join("config");
    let xdg_data = root.join("data");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(xdg_config.join("morpheus")).unwrap();
    let canonical_ws = std::fs::canonicalize(&workspace).unwrap();

    std::fs::write(
        xdg_config.join("morpheus").join("prefs.json"),
        serde_json::json!({
            "dir_profiles": {
                canonical_ws.to_string_lossy().to_string(): "hashmal"
            }
        })
        .to_string(),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_morpheus"))
        .env("XDG_CONFIG_HOME", &xdg_config)
        .env("XDG_DATA_HOME", &xdg_data)
        .env_remove("MORPHEUS_PROFILE")
        .args([
            "--dir",
            workspace.to_str().unwrap(),
            "--tab",
            "t",
            "--json",
            "run",
            "--role",
            "implementer",
            "--harness",
            "morpheus",
            "--dry-run",
            "check profile isolation",
        ])
        .output()
        .expect("run morpheus with pinned profile");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );

    // State MUST land in the isolated profile dir, NEVER inside the workspace repo.
    let profile_dir = xdg_data.join("morpheus").join("profiles").join("hashmal");
    assert!(profile_dir.join("logs").is_dir());
    assert!(!workspace.join("logs").exists());
    assert!(!workspace.join("handles").exists());
    assert!(!workspace.join("cards").exists());
    assert!(!workspace.join(".morpheus").exists());
}

#[test]
fn unpinned_cli_uses_isolated_default_profile_state() {
    let dir = temp_dir("unpinned-default");
    let output = run_json(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--harness",
            "morpheus",
            "--dry-run",
            "check default profile isolation",
        ],
    );
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );

    // Like the TUI, an unpinned directory uses the `default` profile store
    // outside the workspace instead of writing `logs/` into the repo.
    let state = profile_state_dir(&dir);
    assert!(state.join("logs").is_dir());
    assert!(state.join("handles").is_dir());
    assert!(state.join("cards").is_dir());
    assert!(state.join(".morpheus").is_dir());
    assert!(!dir.join("logs").exists());
    assert!(!dir.join("handles").exists());
    assert!(!dir.join("cards").exists());
    assert!(!dir.join(".morpheus").exists());

    let verify = run_json(&dir, &["ledger", "verify"]);
    assert!(verify.status.success(), "{}", stdout(&verify));
    let value = json_of(&verify);
    assert_eq!(value["verified"], true);
    assert_eq!(value["rows"], 1);

    let status = run_json(&dir, &["status"]);
    assert!(status.status.success(), "{}", stdout(&status));
    let status = json_of(&status);
    assert_eq!(status["profile"], "default");
    assert!(status["state_dir"]
        .as_str()
        .unwrap()
        .ends_with("morpheus/profiles/default"));
}

#[test]
fn builtin_run_supports_max_output_tokens_and_preserves_telemetry_on_error() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    let dir = temp_dir("builtin-max-tokens-and-error-telemetry");

    // 1. Default max_tokens is 16384; --max-output-tokens overrides it cleanly.
    let default_dry = run_json(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
            "--dry-run",
            "check default max tokens",
        ],
    );
    assert!(default_dry.status.success(), "{}", stdout(&default_dry));
    let v = json_of(&default_dry);
    assert_eq!(v["request"]["max_tokens"], 16384);
    assert_eq!(v["ok"], true, "dry-run previews are successful outcomes");

    let custom_dry = run_json(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
            "--max-output-tokens",
            "24576",
            "--dry-run",
            "check override",
        ],
    );
    assert!(custom_dry.status.success(), "{}", stdout(&custom_dry));
    let v = json_of(&custom_dry);
    assert_eq!(v["request"]["max_tokens"], 24576);

    // 2. Live mock server: turn 1 returns a tool call (with usage), turn 2 fails
    // with non-retryable HTTP 400. Error JSON MUST preserve turns & token totals.
    std::fs::write(dir.join("probe.txt"), "hello").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        // Turn 1 is a real SSE stream (the built-in loop now streams), including
        // a tool call and final usage; turn 2 is a non-retryable HTTP 400.
        let t1_events = [
            serde_json::json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_1",
                            "function": {"name": "read", "arguments": "{\"path\":\"probe.txt\"}"}
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            }),
            serde_json::json!({
                "choices": [],
                "usage": {"prompt_tokens": 321, "completion_tokens": 45}
            }),
        ];
        let mut t1_body = t1_events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>();
        t1_body.push_str("data: [DONE]\n\n");
        let responses = vec![
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                t1_body.len(),
                t1_body
            ),
            "HTTP/1.1 400 Bad Request\r\nContent-Length: 10\r\nConnection: close\r\n\r\nbad-turn-2"
                .to_string(),
        ];
        listener.set_nonblocking(true).unwrap();
        for resp in responses {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut accepted = None;
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok(pair) => {
                        accepted = Some(pair);
                        break;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            let Some((mut stream, _)) = accepted else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let base_url = format!("http://{addr}/v1");
    let failed = run_json(
        &dir,
        &[
            "run",
            "--role",
            "implementer",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
            "--base-url",
            &base_url,
            "read probe.txt",
        ],
    );
    let _ = server.join();
    assert!(!failed.status.success());
    let err_json = json_of(&failed);
    assert_eq!(err_json["status"], "error");
    assert_eq!(err_json["ok"], false);
    assert!(err_json["error"].as_str().unwrap().contains("HTTP 400"));
    assert_eq!(err_json["turns"], 2);
    assert_eq!(err_json["input_tokens"], 321);
    assert_eq!(err_json["output_tokens"], 45);
}

fn base_isolated_models(dir: &Path) -> Command {
    let mut command = base(dir);
    command
        .env("HOME", dir.join(".home"))
        .env("OPENAI_API_KEY", "test-key")
        .env("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY", "1");
    command
}

fn run_models_json(dir: &Path, args: &[&str]) -> Output {
    base_isolated_models(dir)
        .arg("--json")
        .arg("models")
        .args(args)
        .output()
        .expect("spawn morpheus models")
}

#[test]
fn models_list_reports_discovered_models_and_availability() {
    let dir = temp_dir("models-list");
    let output = run_models_json(&dir, &["list"]);
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["status"], "ok");
    let models = value["models"].as_array().expect("models array");
    assert!(!models.is_empty());
    for model in models {
        assert!(model["harness"].is_string());
        assert!(model["id"].is_string());
        assert!(model["available"].is_boolean());
        assert!(model["source"].is_string());
        assert!(model["tier"].is_string());
    }
    assert!(
        models.iter().any(|model| model["harness"] == "morpheus"),
        "built-in catalog must always be listed"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn models_add_writes_a_workspace_catalog_entry_and_it_is_discovered() {
    let dir = temp_dir("models-add");
    let added = run_models_json(
        &dir,
        &[
            "add",
            "openai",
            "my-model",
            "--label",
            "My Model",
            "--tier",
            "lower",
            "--workspace",
        ],
    );
    assert!(added.status.success(), "{}", stdout(&added));
    let value = json_of(&added);
    assert_eq!(value["status"], "ok");
    assert_eq!(value["provider"], "openai");
    assert_eq!(value["model"], "my-model");
    assert_eq!(value["available"], true);

    let path = dir.join(".morpheus").join("models.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("id = \"my-model\""));
    assert!(text.contains("provider = \"openai\""));
    assert!(text.contains("label = \"My Model\""));
    assert!(text.contains("tier = \"lower\""));

    let listed = run_models_json(&dir, &["list", "--harness", "morpheus"]);
    assert!(listed.status.success(), "{}", stdout(&listed));
    let value = json_of(&listed);
    let model = value["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["id"] == "my-model")
        .expect("added model is discovered");
    assert_eq!(model["provider"], "openai");
    assert_eq!(model["display_name"], "My Model");
    assert_eq!(model["tier"], "lower");
    assert_eq!(model["available"], true);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn models_add_persists_a_custom_endpoint_and_key_env() {
    let dir = temp_dir("models-add-custom");
    // The CLI probes local endpoints with a real TCP connect, so the test must
    // own a live socket instead of assuming something already listens on a
    // fixed port. The listener stays bound for the whole test (add and list).
    let _listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind a live local endpoint");
    let port = _listener.local_addr().expect("listener address").port();
    let base_url = format!("http://127.0.0.1:{port}/v1");
    let added = run_models_json(
        &dir,
        &[
            "add",
            "custom",
            "unsloth/Qwen4-35B-A3B-GGUF",
            "--label",
            "Unsloth Qwen4",
            "--base-url",
            &base_url,
            "--api-key-env",
            "API_KEY_UNSLOTH",
            "--workspace",
        ],
    );
    assert!(added.status.success(), "{}", stdout(&added));
    let value = json_of(&added);
    assert_eq!(value["base_url"], base_url.as_str());
    assert_eq!(value["api_key_env"], "API_KEY_UNSLOTH");
    assert_eq!(value["available"], true, "localhost needs no key");

    let text = std::fs::read_to_string(dir.join(".morpheus/models.toml")).unwrap();
    assert!(text.contains(&format!("base_url = {base_url:?}")));
    assert!(text.contains("api_key_env = \"API_KEY_UNSLOTH\""));

    let listed = run_models_json(&dir, &["list", "--harness", "morpheus"]);
    assert!(listed.status.success(), "{}", stdout(&listed));
    let value = json_of(&listed);
    let model = value["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["id"] == "unsloth/Qwen4-35B-A3B-GGUF")
        .expect("custom endpoint model is discovered");
    assert_eq!(model["base_url"], base_url.as_str());
    assert_eq!(model["api_key_env"], "API_KEY_UNSLOTH");
    assert_eq!(model["available"], true);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn builtin_run_uses_a_model_specific_base_url() {
    use std::net::TcpListener;

    fn drain_request(stream: &mut std::net::TcpStream) -> bool {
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

    let dir = temp_dir("local-model-route");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        // Availability probing may open a bare TCP connection first; answer
        // only the real HTTP request and keep listening until it arrives.
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            if !drain_request(&mut stream) {
                continue;
            }
            let body = concat!(
                "data: {\"id\":\"local-1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"local-test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"local ok\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"local-1\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"local-test\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
            );
            let _ = stream.write_all(response.as_bytes());
            break;
        }
    });

    assert!(run(&dir, &["trust"]).status.success());
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus/models.toml"),
        format!(
            r#"
[[models]]
id = "local-test"
provider = "custom"
label = "Local Test"
base_url = "http://{addr}/v1"
api_key_env = "LOCAL_TEST_KEY"
"#
        ),
    )
    .unwrap();

    let output = run(
        &dir,
        &[
            "run",
            "--role",
            "free",
            "--harness",
            "morpheus",
            "--model",
            "local-test",
            "hi",
        ],
    );
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout(&output).contains("local ok"), "{}", stdout(&output));
    server.join().ok();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn secrets_set_list_and_remove_never_print_the_value() {
    let dir = temp_dir("secrets");
    let secret = "sk-test-do-not-print";
    let added = run_with_stdin(
        &dir,
        &["secrets", "set", "API_KEY_UNSLOTH"],
        &format!("{secret}\n"),
    );
    assert!(added.status.success(), "{}", stdout(&added));
    assert!(
        !stdout(&added).contains(secret),
        "set output leaked the key"
    );

    let listed = run_json(&dir, &["secrets", "list"]);
    assert!(listed.status.success(), "{}", stdout(&listed));
    assert!(
        !stdout(&listed).contains(secret),
        "list output leaked the key"
    );
    let value = json_of(&listed);
    assert!(value["keys"]
        .as_array()
        .unwrap()
        .iter()
        .any(|key| key == "API_KEY_UNSLOTH"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(".xdg-config/morpheus/secrets.toml");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "secrets must not be readable by group/other");
    }

    let removed = run_json(&dir, &["secrets", "remove", "API_KEY_UNSLOTH"]);
    assert!(removed.status.success(), "{}", stdout(&removed));
    assert_eq!(json_of(&removed)["removed"], true);

    let listed = run_json(&dir, &["secrets", "list"]);
    assert!(json_of(&listed)["keys"].as_array().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn workspace_repo_config_requires_trust_and_trust_round_trips() {
    let dir = temp_dir("workspace-trust");
    let profile_dir = dir.join(".morpheus").join("profiles");
    std::fs::create_dir_all(&profile_dir).unwrap();
    std::fs::write(
        profile_dir.join("custom.toml"),
        r#"
role = "custom"
harness = "morpheus"
adapter_tier = "wire_overlay"
provider = "deepseek"
model = "deepseek-chat"
model_tier = "frontier"
toolsets = ["file"]
prompt_sections = ["identity"]
workspaces = ["repo_read"]
allow_freehand = false
allow_handle_receipts = false
allow_edg = false
allow_budget_meter = false
barricade = false
"#,
    )
    .unwrap();

    let before = run_json(&dir, &["profiles", "list"]);
    assert!(before.status.success(), "{}", stdout(&before));
    let before = json_of(&before);
    assert!(
        !before["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .any(|role| role["role"] == "custom"),
        "repo profiles must be ignored until the workspace is trusted"
    );

    let trusted = run_json(&dir, &["trust"]);
    assert!(trusted.status.success(), "{}", stdout(&trusted));
    assert_eq!(json_of(&trusted)["trusted"], true);

    let after = run_json(&dir, &["profiles", "list"]);
    let after = json_of(&after);
    assert!(
        after["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .any(|role| role["role"] == "custom"),
        "trusted workspace profiles load"
    );

    let listed = run_json(&dir, &["trust", "--list"]);
    let listed = json_of(&listed);
    assert!(listed["trusted_workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .any(|path| path
            .as_str()
            .is_some_and(|path| path.contains("workspace-trust"))));

    let revoked = run_json(&dir, &["trust", "--revoke"]);
    assert_eq!(json_of(&revoked)["changed"], true);
    let after_revoke = run_json(&dir, &["profiles", "list"]);
    let after_revoke = json_of(&after_revoke);
    assert!(
        !after_revoke["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .any(|role| role["role"] == "custom"),
        "revoked workspace profiles are ignored again"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mcp_discovers_and_merges_servers_from_every_harness() {
    let dir = temp_dir("mcp-list");
    let home = dir.join("home");
    let config = dir.join(".xdg-config/morpheus/mcp.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    std::fs::write(
        &config,
        "[[servers]]\nname = \"morpheus-only\"\ncommand = \"morpheus-mcp\"\n",
    )
    .unwrap();
    std::fs::write(
        home.join(".claude.json"),
        r#"{"mcpServers":{"claude-only":{"command":"node","args":["claude.js"]}}}"#,
    )
    .unwrap();
    std::fs::write(
        home.join(".codex/config.toml"),
        "[mcp_servers.codex-only]\ncommand = \"codex-mcp\"\n",
    )
    .unwrap();

    let output = base(&dir)
        .env("HOME", &home)
        .arg("--json")
        .args(["mcp", "list"])
        .output()
        .expect("spawn morpheus");
    assert!(output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["count"], 3);
    let names: Vec<&str> = value["servers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|server| server["name"].as_str())
        .collect();
    assert!(names.contains(&"morpheus-only"), "{names:?}");
    assert!(names.contains(&"claude-only"), "{names:?}");
    assert!(names.contains(&"codex-only"), "{names:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mcp_list_reflects_an_antigravity_config_edit() {
    let dir = temp_dir("mcp-registry-cache");
    let home = dir.join("home");
    let config = home.join(".gemini/antigravity/mcp_config.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        &config,
        r#"{"mcpServers":{"alpha":{"command":"echo","args":["a"]}}}"#,
    )
    .unwrap();

    let list = || {
        let output = base(&dir)
            .env("HOME", &home)
            .arg("--json")
            .args(["mcp", "list"])
            .output()
            .expect("spawn morpheus");
        assert!(output.status.success(), "{}", stdout(&output));
        json_of(&output)
    };

    let cold = list();
    assert_eq!(cold["count"], 1, "{cold}");
    assert_eq!(cold["servers"][0]["name"], "alpha", "{cold}");

    // The registry snapshot must follow an edit that only touches the
    // Antigravity flavor root, not just its plugin tree.
    std::fs::write(
        &config,
        r#"{"mcpServers":{"beta":{"command":"echo","args":["b"]}}}"#,
    )
    .unwrap();
    let warm = list();
    assert_eq!(warm["count"], 1, "{warm}");
    assert_eq!(warm["servers"][0]["name"], "beta", "stale snapshot: {warm}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mcp_list_reflects_a_reasonix_literal_fallback_edit() {
    let dir = temp_dir("mcp-reasonix-fallback");
    let home = dir.join("home");
    // XDG_CONFIG_HOME points elsewhere (base()); the fallback is the literal
    // `$HOME/.config/reasonix/config.toml` path.
    let config = home.join(".config/reasonix/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        &config,
        "[[plugins]]\nname = \"alpha\"\ncommand = \"echo\"\nargs = [\"a\"]\n",
    )
    .unwrap();

    let list = || {
        let output = base(&dir)
            .env("HOME", &home)
            .arg("--json")
            .args(["mcp", "list"])
            .output()
            .expect("spawn morpheus");
        assert!(output.status.success(), "{}", stdout(&output));
        json_of(&output)
    };

    let cold = list();
    assert_eq!(cold["count"], 1, "{cold}");
    assert_eq!(cold["servers"][0]["name"], "alpha", "{cold}");

    // The fingerprint must cover the literal fallback, or the snapshot serves
    // alpha after the file changes.
    std::fs::write(
        &config,
        "[[plugins]]\nname = \"beta\"\ncommand = \"echo\"\nargs = [\"b\"]\n",
    )
    .unwrap();
    let warm = list();
    assert_eq!(warm["count"], 1, "{warm}");
    assert_eq!(warm["servers"][0]["name"], "beta", "stale snapshot: {warm}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mcp_list_follows_a_relative_codex_config_when_codex_home_is_empty() {
    let dir = temp_dir("mcp-codex-home-empty");
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    // `CODEX_HOME=""` is a real value: Codex reads `./config.toml`, and the
    // fingerprint must hash that same file, not `$HOME/.codex/config.toml`.
    let config = dir.join("config.toml");
    std::fs::write(&config, "[mcp_servers.alpha]\ncommand = \"echo\"\n").unwrap();

    let list = || {
        let output = base(&dir)
            .env("HOME", &home)
            .env("CODEX_HOME", "")
            .current_dir(&dir)
            .arg("--json")
            .args(["mcp", "list"])
            .output()
            .expect("spawn morpheus");
        assert!(output.status.success(), "{}", stdout(&output));
        json_of(&output)
    };

    let cold = list();
    assert_eq!(cold["count"], 1, "{cold}");
    assert_eq!(cold["servers"][0]["name"], "alpha", "{cold}");

    std::fs::write(&config, "[mcp_servers.beta]\ncommand = \"echo\"\n").unwrap();
    let warm = list();
    assert_eq!(warm["count"], 1, "{warm}");
    assert_eq!(warm["servers"][0]["name"], "beta", "stale snapshot: {warm}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mcp_add_tools_and_call_round_trip_through_a_stdio_server() {
    if Command::new("python3").arg("--version").output().is_err() {
        return;
    }
    let dir = temp_dir("mcp-call");
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let fixture = dir.join("fixture.py");
    std::fs::write(
        &fixture,
        r#"import json, sys
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    if not line.strip(): continue
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"0"}}})
    elif method == "tools/list":
        send({"jsonrpc":"2.0","id":msg["id"],"result":{"tools":[{"name":"echo","description":"Echo text","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":True}}]}})
    elif method == "tools/call":
        send({"jsonrpc":"2.0","id":msg["id"],"result":{"content":[{"type":"text","text":"echo:" + str(msg["params"].get("arguments",{}).get("text",""))}],"isError":False}})
    elif "id" in msg:
        send({"jsonrpc":"2.0","id":msg["id"],"result":{}})
"#,
    )
    .unwrap();

    let added = base(&dir)
        .env("HOME", &home)
        .args(["mcp", "add", "fixture", "--", "python3"])
        .arg(&fixture)
        .output()
        .expect("spawn morpheus");
    assert!(added.status.success(), "{}", stdout(&added));

    let tools = base(&dir)
        .env("HOME", &home)
        .arg("--json")
        .args(["mcp", "tools", "fixture"])
        .output()
        .expect("spawn morpheus");
    assert!(tools.status.success(), "{}", stdout(&tools));
    let tools = json_of(&tools);
    assert_eq!(tools["tools"][0]["name"], "echo");
    assert_eq!(tools["tools"][0]["read_only"], true);

    let called = base(&dir)
        .env("HOME", &home)
        .arg("--json")
        .args([
            "mcp",
            "call",
            "fixture",
            "echo",
            "--args",
            r#"{"text":"world"}"#,
        ])
        .output()
        .expect("spawn morpheus");
    assert!(called.status.success(), "{}", stdout(&called));
    let called = json_of(&called);
    assert_eq!(called["content"], "echo:world");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A local OpenAI-compatible SSE endpoint for the built-in loop. It answers
/// the orchestrator's first turn with a `dispatch` tool call, the in-process
/// child with prose, and the orchestrator's follow-up with a final answer.
fn spawn_dispatch_script_server() -> (
    String,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::thread::JoinHandle<()>,
) {
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::Arc;
    use std::time::Duration;

    fn read_request(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => break,
            }
            if let Some(end) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if buf.len() >= end + 4 + length {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn sse(events: &[Value]) -> String {
        let mut body = String::new();
        for event in events {
            body.push_str(&format!("data: {event}\n\n"));
        }
        body.push_str("data: [DONE]\n\n");
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let child_requests = Arc::new(AtomicUsize::new(0));
    let server_stop = Arc::clone(&stop);
    let server_child_requests = Arc::clone(&child_requests);
    let handle = std::thread::spawn(move || {
        'accept: while !server_stop.load(Ordering::Relaxed) {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(_) => break 'accept,
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let request = read_request(&mut stream);
            let response = if request.contains("[MORPHEUS IMPLEMENTER]") {
                server_child_requests.fetch_add(1, Ordering::SeqCst);
                sse(&[
                    serde_json::json!({
                        "choices": [{"delta": {"content": "child finished"}, "finish_reason": "stop"}]
                    }),
                    serde_json::json!({
                        "choices": [],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 2}
                    }),
                ])
            } else if request.contains("\"role\": \"tool\"")
                || request.contains("\"role\":\"tool\"")
            {
                let verdict = if server_child_requests.load(Ordering::SeqCst) > 0 {
                    "orchestrator done after child"
                } else {
                    "orchestrator done without child"
                };
                sse(&[
                    serde_json::json!({
                        "choices": [{"delta": {"content": verdict}, "finish_reason": "stop"}]
                    }),
                    serde_json::json!({
                        "choices": [],
                        "usage": {"prompt_tokens": 20, "completion_tokens": 2}
                    }),
                ])
            } else {
                sse(&[
                    serde_json::json!({
                        "choices": [{
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_dispatch",
                                    "function": {
                                        "name": "dispatch",
                                        "arguments": "{\"role\":\"implementer\",\"task\":\"do it\"}"
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }]
                    }),
                    serde_json::json!({
                        "choices": [],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                    }),
                ])
            };
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}/v1"), stop, child_requests, handle)
}

#[test]
fn builtin_orchestrator_in_process_dispatch_has_no_default_deadline() {
    let dir = temp_dir("builtin-dispatch-zero-timeout");
    let init = run(&dir, &["init"]);
    assert!(init.status.success(), "{}", stdout(&init));

    // Route the implementer slot to the built-in harness so the orchestrator's
    // `dispatch` uses the in-process fast path.
    let profile_path = dir
        .join(".morpheus")
        .join("profiles")
        .join("implementer.toml");
    let profile = std::fs::read_to_string(&profile_path).unwrap();
    let profile = set_toml_string(&profile, "harness", "morpheus");
    let profile = set_toml_string(&profile, "provider", "ollama");
    std::fs::write(&profile_path, profile).unwrap();

    let (base_url, stop, child_requests, server) = spawn_dispatch_script_server();
    let child_base = base_url.trim_end_matches("/v1").to_string();
    let output = base(&dir)
        .env("MORPHEUS_TRUST_WORKSPACE", "1")
        .env("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY", "1")
        .env("OLLAMA_HOST", &child_base)
        .arg("--json")
        .args([
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
            "--base-url",
            &base_url,
            "--model",
            "test-model",
            "delegate the work",
        ])
        .output()
        .expect("spawn morpheus");
    stop.store(true, Ordering::Relaxed);
    let _ = server.join();

    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    let text = value["output"].as_str().unwrap_or_default();
    assert!(
        child_requests.load(Ordering::SeqCst) == 1,
        "the in-process child must actually run once: {value}"
    );
    assert!(
        text.contains("orchestrator done after child"),
        "the orchestrator must continue after the child result: {value}"
    );
    assert!(
        !text.contains("timed_out"),
        "timeout_ms=0 must not create an instant dispatch deadline: {value}"
    );

    let primary = json_of(&run_json(&dir, &["sessions", "search"]));
    assert_eq!(primary["total"], 1, "{primary}");
    let parent = &primary["sessions"][0]["id"];
    let filtered = json_of(&run_json(
        &dir,
        &["sessions", "search", "agents:true role:implementer"],
    ));
    assert_eq!(filtered["total"], 1, "{filtered}");
    let child = &filtered["sessions"][0];
    assert_eq!(child["is_child"], true);
    assert_eq!(
        child["lineage"],
        json!({
            "parent_conversation_id": parent, "root_conversation_id": parent,
            "agent_id": child["id"], "role": "implementer",
        })
    );
    let inspect = json_of(&run_json(
        &dir,
        &["sessions", "inspect", child["id"].as_str().unwrap()],
    ));
    assert_eq!(inspect["session"], *child);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reviewer_fenced_json_verdict_is_validated_but_prose_is_still_refused() {
    let dir = temp_dir("reviewer-fenced-verdict");
    let init = run(&dir, &["init"]);
    assert!(init.status.success(), "{}", stdout(&init));
    let bin = fake_claude_reviewer();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let review = |mode: &str| {
        base(&dir)
            .env("PATH", &path)
            .env("FAKE_CLAUDE_MODE", mode)
            .arg("--json")
            .args([
                "run",
                "--role",
                "reviewer",
                "--harness",
                "claude",
                "review the change",
            ])
            .output()
            .expect("spawn morpheus")
    };

    let fenced = review("fenced");
    assert!(
        fenced.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&fenced),
        String::from_utf8_lossy(&fenced.stderr)
    );
    let value = json_of(&fenced);
    assert_eq!(value["status"], "ok");
    assert_eq!(value["barricade"]["accepted"], true);
    assert_eq!(
        value["output"],
        "{\n  \"findings\": [],\n  \"verdict\": \"PASS\"\n}"
    );

    let prose = review("prose");
    assert!(!prose.status.success(), "{}", stdout(&prose));
    let value = json_of(&prose);
    assert_eq!(value["status"], "refused");
    assert_eq!(value["reason"], "malformed_barricade_artifact");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failing_plan_step_shows_the_child_error_in_human_and_json() {
    let dir = temp_dir("plan-failing-step-detail");
    let init = run(&dir, &["init"]);
    assert!(init.status.success(), "{}", stdout(&init));
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n",
    )
    .unwrap();

    let envelope = |result: &str| {
        serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "result": result
        })
        .to_string()
    };
    let plan = "```morpheus-plan\n{\"goal\":\"ship it\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"do it\"}]}\n```";
    let bin = temp_dir("fake-plan-failing-child");
    let script = bin.join("reasonix");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"[MORPHEUS IMPLEMENTER]\"*)\n\
                 echo 'BOOM: child failed to compile'\n\
                 exit 2\n\
                 ;;\n\
               *\"MORPHEUS PLAN RESULT\"*)\n\
                 cat <<'JSON'\n{synth}\nJSON\n\
                 ;;\n\
               *)\n\
                 cat <<'JSON'\n{plan}\nJSON\n\
                 ;;\n\
             esac\n",
            synth = envelope("Synthesis after the failed step."),
            plan = envelope(plan)
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(&script).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script, permissions).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let output = base(&dir)
        .env("PATH", &path)
        .arg("--json")
        .args([
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "reasonix",
            "ship it",
        ])
        .output()
        .expect("spawn morpheus");
    assert!(!output.status.success(), "{}", stdout(&output));
    let value = json_of(&output);
    assert_eq!(value["plan"]["status"], "failed");
    let step = &value["plan"]["steps"][0];
    assert_eq!(step["status"], "failed");
    assert_eq!(step["is_error"], true);
    assert!(
        step["output"]
            .as_str()
            .unwrap_or_default()
            .contains("BOOM: child failed to compile"),
        "the failing child's output must survive into --json: {value}"
    );

    let human = base(&dir)
        .env("PATH", &path)
        .args([
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "reasonix",
            "ship it",
        ])
        .output()
        .expect("spawn morpheus");
    let text = stdout(&human);
    assert!(!human.status.success(), "{text}");
    assert!(
        text.contains("BOOM: child failed to compile"),
        "the human plan summary must show the failing step's output:\n{text}"
    );
    assert!(text.contains("failed"), "{text}");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Build one fake harness script with executable permissions.
fn write_fake_harness(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&path, permissions).unwrap();
    path
}

fn harness_envelope(result: &str) -> String {
    serde_json::json!({
        "type": "result",
        "subtype": "success",
        "is_error": false,
        "result": result
    })
    .to_string()
}

const TWO_STEP_PLAN: &str = "```morpheus-plan\n{\"goal\":\"ship it\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"do it\"},{\"id\":\"s2\",\"role\":\"reviewer\",\"task\":\"check it\",\"depends_on\":[\"s1\"]}]}\n```";

#[test]
fn delegated_codex_and_claude_steps_resolve_unenforceable_profile_axes() {
    let dir = temp_dir("native-child-axes");
    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"codex\", model = \"gpt-5.4\" }\n\
         reviewer = { harness = \"claude\", model = \"claude-opus\" }\n",
    )
    .unwrap();

    let bin = temp_dir("native-child-axes-bin");
    write_fake_harness(
        &bin,
        "reasonix",
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"MORPHEUS PLAN PROTOCOL\"*) cat <<'JSON'\n{plan}\nJSON\n;;\n\
               *\"MORPHEUS PLAN RESULT\"*) cat <<'JSON'\n{synth}\nJSON\n;;\n\
               *) printf '%s' '{{\"status\":\"failed\",\"output\":\"unexpected reasonix call\"}}'; exit 1 ;;\n\
             esac\n",
            plan = harness_envelope(TWO_STEP_PLAN),
            synth = harness_envelope("Synthesis: both steps ran.")
        ),
    );
    // The delegated child resolves the implementer profile against Codex and
    // records the dropped axes; the harness itself must run and succeed.
    write_fake_harness(
        &bin,
        "codex",
        "#!/bin/sh\nprintf '%s' '{\"status\":\"ok\",\"output\":\"implemented by codex\"}'\n",
    );
    write_fake_harness(
        &bin,
        "claude",
        "#!/bin/sh\n\
         printf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"```json\\n{\\\"verdict\\\":\\\"PASS\\\",\\\"findings\\\":[]}\\n```\"}]}}'\n\
         printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"```json\\n{\\\"verdict\\\":\\\"PASS\\\",\\\"findings\\\":[]}\\n```\"}'\n",
    );

    let output = orchestrator_run_json(&dir, &bin);
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["plan"]["status"], "pass", "{value}");
    assert_eq!(value["plan"]["verdict"], "PASS");
    let steps = value["plan"]["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 2, "{value}");
    assert!(
        steps.iter().all(|step| step["is_error"] == false),
        "{value}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn external_read_only_plan_step_enforces_the_native_flag() {
    let dir = temp_dir("external-read-only-plan");
    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());
    // The default reviewer is Claude. Disable the artifact barricade so the
    // fake transport envelope is the only thing under test.
    let reviewer_profile = dir.join(".morpheus").join("profiles").join("reviewer.toml");
    let profile = std::fs::read_to_string(&reviewer_profile)
        .unwrap()
        .replace("barricade = true", "barricade = false");
    assert!(!profile.contains("barricade = true"));
    std::fs::write(&reviewer_profile, profile).unwrap();
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n\
         reviewer = { harness = \"claude\", model = \"claude-opus\" }\n",
    )
    .unwrap();

    let bin = temp_dir("external-read-only-plan-bin");
    let plan = "```morpheus-plan\n{\"goal\":\"ship it\",\"steps\":[{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"do it\"},{\"id\":\"s2\",\"role\":\"reviewer\",\"task\":\"review the change\",\"read_only\":true,\"depends_on\":[\"s1\"]}]}\n```";
    write_fake_harness(
        &bin,
        "reasonix",
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"MORPHEUS PLAN PROTOCOL\"*) cat <<'JSON'\n{plan}\nJSON\n;;\n\
               *\"MORPHEUS PLAN RESULT\"*) cat <<'JSON'\n{synth}\nJSON\n;;\n\
               *\"[MORPHEUS IMPLEMENTER]\"*) cat <<'JSON'\n{impl}\nJSON\n;;\n\
               *) printf '%s' '{{\"status\":\"failed\",\"output\":\"unexpected reasonix call\"}}'; exit 1 ;;\n\
             esac\n",
            plan = harness_envelope(plan),
            synth = harness_envelope("Synthesis: reviewed."),
            impl = harness_envelope("implemented")
        ),
    );

    // The fake Claude is a reader only when the native plan mode is present.
    // It records that the flag reached it and rejects any write request; a
    // clean review returns a PASS verdict.
    let marker = bin.join("claude-plan-flag");
    let claude = r#"#!/bin/sh
case "$*" in
  *"--permission-mode plan"*) : > '__MARKER__' ;;
  *) echo 'native read-only mode missing' >&2; exit 21 ;;
esac
case "$*" in
  *WRITE_ATTEMPT*) echo 'write rejected by native read-only mode' >&2; exit 22 ;;
esac
printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"```json\n{\"verdict\":\"PASS\",\"findings\":[]}\n```"}]}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"```json\n{\"verdict\":\"PASS\",\"findings\":[]}\n```"}'
"#
    .replace("__MARKER__", &marker.display().to_string());
    write_fake_harness(&bin, "claude", &claude);

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = base(&dir)
        .env("PATH", &path)
        .arg("--json")
        .args([
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "reasonix",
            "ship it",
        ])
        .output()
        .expect("spawn morpheus");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["plan"]["status"], "pass", "{value}");
    assert_eq!(value["plan"]["verdict"], "PASS", "{value}");
    let reviewer_steps: Vec<&Value> = value["plan"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|step| step["role"] == "reviewer")
        .collect();
    assert_eq!(reviewer_steps.len(), 1, "{value}");
    assert!(
        marker.exists(),
        "the read-only reviewer step must reach Claude with --permission-mode plan: {value}"
    );

    // The same fake harness under the same flag rejects a write attempt.
    let write = base(&dir)
        .env("PATH", &path)
        .arg("--json")
        .args([
            "run",
            "--role",
            "reviewer",
            "--harness",
            "claude",
            "--read-only",
            "WRITE_ATTEMPT",
        ])
        .output()
        .expect("spawn morpheus");
    assert!(!write.status.success(), "{}", stdout(&write));
    let text = format!(
        "{}\n{}",
        stdout(&write),
        String::from_utf8_lossy(&write.stderr)
    );
    assert!(
        text.contains("write rejected by native read-only mode"),
        "a read-only child must reject the write attempt: {text}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn claude_orchestrator_resolves_default_axes_but_explicit_handle_receipts_refuses() {
    let dir = temp_dir("claude-orchestrator-axes");
    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n\
         reviewer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n",
    )
    .unwrap();

    let bin = temp_dir("claude-orchestrator-axes-bin");
    write_fake_harness(
        &bin,
        "claude",
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"MORPHEUS PLAN PROTOCOL\"*) cat <<'JSON'\n{plan}\nJSON\n;;\n\
               *\"MORPHEUS PLAN RESULT\"*) cat <<'JSON'\n{synth}\nJSON\n;;\n\
               *) printf '%s' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"unexpected\"}}' ;;\n\
             esac\n",
            plan = harness_envelope(TWO_STEP_PLAN),
            synth = harness_envelope("Synthesis: done.")
        ),
    );
    write_fake_harness(
        &bin,
        "reasonix",
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"[MORPHEUS IMPLEMENTER]\"*) cat <<'JSON'\n{impl}\nJSON\n;;\n\
               *\"[MORPHEUS REVIEWER]\"*) cat <<'JSON'\n{rev}\nJSON\n;;\n\
               *) printf '%s' '{{\"status\":\"failed\",\"output\":\"unexpected reasonix call\"}}'; exit 1 ;;\n\
             esac\n",
            impl = harness_envelope("implemented"),
            rev = harness_envelope("{\"verdict\":\"PASS\",\"findings\":[]}")
        ),
    );
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let run_claude = |extra: &[&str]| {
        let mut args = vec!["run", "--role", "orchestrator", "--harness", "claude"];
        args.extend_from_slice(extra);
        args.push("ship it");
        base(&dir)
            .env("PATH", &path)
            .arg("--json")
            .args(&args)
            .output()
            .expect("spawn morpheus")
    };

    let relaxed = run_claude(&[]);
    assert!(
        relaxed.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&relaxed),
        String::from_utf8_lossy(&relaxed.stderr)
    );
    let value = json_of(&relaxed);
    assert_eq!(value["plan"]["status"], "pass", "{value}");
    let axes = value["relaxed_axes"].as_array().unwrap();
    assert!(axes.iter().any(|axis| axis == "receipts"), "{value}");
    assert!(axes.iter().any(|axis| axis == "budget_meter"), "{value}");

    let explicit = run_claude(&["--receipts", "handle"]);
    assert!(!explicit.status.success(), "{}", stdout(&explicit));
    let value = json_of(&explicit);
    assert_eq!(value["status"], "refused");
    assert_eq!(value["reason"], "unsupported_adapter_axis");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn json_fenced_plan_executes_without_a_repair_turn() {
    let dir = temp_dir("json-fenced-plan");
    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n\
         reviewer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n",
    )
    .unwrap();

    let plan = serde_json::json!({
        "goal": "ship it",
        "steps": [
            {"id": "s1", "role": "implementer", "task": "do it"},
            {"id": "s2", "role": "reviewer", "task": "check it", "depends_on": ["s1"]}
        ]
    })
    .to_string();
    let json_fenced = format!("```json\n{plan}\n```");

    let bin = temp_dir("json-fenced-plan-bin");
    let plan_calls = bin.join("plan-calls");
    write_fake_harness(
        &bin,
        "reasonix",
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"previous reply could not be executed\"*) exit 3 ;;\n\
               *\"MORPHEUS PLAN PROTOCOL\"*)\n\
                 n=$(cat '{calls}' 2>/dev/null || echo 0); echo $((n+1)) > '{calls}'\n\
                 cat <<'JSON'\n{plan_env}\nJSON\n\
                 ;;\n\
               *\"MORPHEUS PLAN RESULT\"*) cat <<'JSON'\n{synth}\nJSON\n;;\n\
               *\"[MORPHEUS IMPLEMENTER]\"*) cat <<'JSON'\n{impl}\nJSON\n;;\n\
               *\"[MORPHEUS REVIEWER]\"*) cat <<'JSON'\n{rev}\nJSON\n;;\n\
               *) printf '%s' '{{\"status\":\"failed\",\"output\":\"unexpected\"}}'; exit 1 ;;\n\
             esac\n",
            calls = plan_calls.display(),
            plan_env = harness_envelope(&json_fenced),
            synth = harness_envelope("Synthesis: done."),
            impl = harness_envelope("implemented"),
            rev = harness_envelope("{\"verdict\":\"PASS\",\"findings\":[]}")
        ),
    );

    let output = orchestrator_run_json(&dir, &bin);
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["plan"]["status"], "pass", "{value}");
    assert_eq!(value["plan"]["repairs"], 0, "{value}");
    assert_eq!(
        std::fs::read_to_string(&plan_calls).unwrap().trim(),
        "1",
        "a single whole-reply json fence must not spend a repair turn: {value}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_long_running_silent_worker_is_not_broken_by_an_arbitrary_deadline() {
    let dir = temp_dir("long-running-worker");
    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n\
         reviewer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n",
    )
    .unwrap();

    let bin = temp_dir("long-running-bin");
    write_fake_harness(
        &bin,
        "reasonix",
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"MORPHEUS PLAN PROTOCOL\"*) cat <<'JSON'\n{plan}\nJSON\n;;\n\
               *\"MORPHEUS PLAN RESULT\"*) cat <<'JSON'\n{synth}\nJSON\n;;\n\
               *\"[MORPHEUS IMPLEMENTER]\"*) sleep 1.25; cat <<'JSON'\n{impl}\nJSON\n;;\n\
               *\"[MORPHEUS REVIEWER]\"*) cat <<'JSON'\n{rev}\nJSON\n;;\n\
               *) printf '%s' '{{\"status\":\"failed\",\"output\":\"unexpected\"}}'; exit 1 ;;\n\
             esac\n",
            plan = harness_envelope(TWO_STEP_PLAN),
            synth = harness_envelope("Synthesis: the slow worker finished."),
            impl = harness_envelope("slow implementer finished"),
            rev = harness_envelope("{\"verdict\":\"PASS\",\"findings\":[]}")
        ),
    );

    let started = std::time::Instant::now();
    let output = orchestrator_run_json(&dir, &bin);
    let elapsed = started.elapsed();
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["plan"]["status"], "pass", "{value}");
    assert!(
        elapsed >= std::time::Duration::from_millis(1100),
        "the silent worker must be allowed to finish; elapsed {elapsed:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn plan_resume_skips_a_completed_step_and_finishes_the_failed_one() {
    let dir = temp_dir("plan-resume");
    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n\
         reviewer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n",
    )
    .unwrap();

    let bin = temp_dir("plan-resume-bin");
    let impl_calls = bin.join("impl-calls");
    let rev_calls = bin.join("rev-calls");
    write_fake_harness(
        &bin,
        "reasonix",
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"MORPHEUS PLAN PROTOCOL\"*) cat <<'JSON'\n{plan}\nJSON\n;;\n\
               *\"MORPHEUS PLAN RESULT\"*) cat <<'JSON'\n{synth}\nJSON\n;;\n\
               *\"[MORPHEUS IMPLEMENTER]\"*)\n\
                 n=$(cat '{impl}' 2>/dev/null || echo 0); echo $((n+1)) > '{impl}'\n\
                 cat <<'JSON'\n{impl_env}\nJSON\n\
                 ;;\n\
               *\"[MORPHEUS REVIEWER]\"*)\n\
                 n=$(cat '{rev}' 2>/dev/null || echo 0); echo $((n+1)) > '{rev}'\n\
                 if [ \"$n\" -lt 1 ]; then echo 'reviewer crashed'; exit 2; fi\n\
                 cat <<'JSON'\n{rev_env}\nJSON\n\
                 ;;\n\
               *) printf '%s' '{{\"status\":\"failed\",\"output\":\"unexpected\"}}'; exit 1 ;;\n\
             esac\n",
            plan = harness_envelope(TWO_STEP_PLAN),
            synth = harness_envelope("Synthesis after the first run."),
            impl = impl_calls.display(),
            rev = rev_calls.display(),
            impl_env = harness_envelope("implemented once"),
            rev_env = harness_envelope("{\"verdict\":\"PASS\",\"findings\":[]}")
        ),
    );
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let first = base(&dir)
        .env("PATH", &path)
        .arg("--json")
        .args([
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "reasonix",
            "ship it",
        ])
        .output()
        .expect("spawn morpheus");
    assert!(!first.status.success(), "{}", stdout(&first));
    let value = json_of(&first);
    assert_eq!(value["plan"]["status"], "failed", "{value}");
    assert_eq!(std::fs::read_to_string(&impl_calls).unwrap().trim(), "1");
    assert_eq!(std::fs::read_to_string(&rev_calls).unwrap().trim(), "1");

    let resumed = base(&dir)
        .env("PATH", &path)
        .arg("--json")
        .args(["plan", "resume"])
        .output()
        .expect("spawn morpheus plan resume");
    assert!(
        resumed.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&resumed),
        String::from_utf8_lossy(&resumed.stderr)
    );
    let value = json_of(&resumed);
    assert_eq!(value["status"], "pass", "{value}");
    assert_eq!(
        std::fs::read_to_string(&impl_calls).unwrap().trim(),
        "1",
        "a completed implementer must not run again on resume: {value}"
    );
    assert_eq!(
        std::fs::read_to_string(&rev_calls).unwrap().trim(),
        "2",
        "the failed reviewer must be retried exactly once: {value}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn incremental_supervisor_repairs_and_rechecks_without_a_second_user_turn() {
    let dir = temp_dir("incremental");
    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"codex\", model = \"gpt-5.4\" }\n\
         reviewer = { harness = \"claude\", model = \"claude-opus\" }\n",
    )
    .unwrap();

    let bin = temp_dir("incremental-bin");
    let action = |role: &str, task: &str| {
        harness_envelope(
            &serde_json::json!({"action":"delegate","role":role,"task":task}).to_string(),
        )
    };
    write_fake_harness(
        &bin,
        "reasonix",
        &format!(
            r#"#!/bin/sh
case "$*" in
  *"MORPHEUS PLAN PROTOCOL"*) echo '{}' ;;
  *"action limit reached"*) echo '{}' ;;
  *"corrected-output"*) echo '{}' ;;
  *"NEEDS_FIX"*'read-only reviewer requested repair'*) echo '{}' ;;
  *"initial-output"*) echo '{}' ;;
  *) exit 13 ;;
esac
"#,
            action("implementer", "make change"),
            harness_envelope("Verified."),
            action("reviewer", "verify correction"),
            action("implementer", "fix regression"),
            action("reviewer", "check change")
        ),
    );
    write_fake_harness(
        &bin,
        "codex",
        r#"#!/bin/sh
case "$*" in
 *"fix regression"*) echo 'corrected-output' ;;
 *) echo 'initial-output' ;;
esac
"#,
    );
    write_fake_harness(
        &bin,
        "claude",
        &format!(
            r#"#!/bin/sh
case "$*" in
 *"verify correction"*) echo '{}' ;;
 *) echo '{}' ;;
esac
"#,
            harness_envelope(r#"{"verdict":"PASS","findings":[]}"#),
            harness_envelope(
                r#"{"verdict":"NEEDS_FIX","findings":[{"file":"a","line":1,"severity":"high","invariant":"broken","repro":"run test"}]}"#
            )
        ),
    );
    let output = orchestrator_run_json(&dir, &bin);
    assert!(
        output.status.success(),
        "{} {:?}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let v = json_of(&output);
    assert_eq!(v["plan"]["steps"].as_array().unwrap().len(), 4, "{v}");
    assert_eq!(v["plan"]["status"], "pass", "{v}");
    assert_eq!(v["synthesis"], "Verified.", "{v}");
}

// ---------------------------------------------------------------------------
// update
// ---------------------------------------------------------------------------

struct UpdateServer {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
}

impl UpdateServer {
    fn start(tag: &str, target: &str, tarball: Vec<u8>, checksum: Option<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind update server");
        listener
            .set_nonblocking(true)
            .expect("nonblocking update listener");
        let addr = listener.local_addr().expect("update addr");
        let base = format!("http://{addr}");
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_bg = Arc::clone(&shutdown);
        let tag = tag.to_string();
        let target = target.to_string();
        std::thread::spawn(move || {
            while !shutdown_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let base = base.clone();
                        let tag = tag.clone();
                        let target = target.clone();
                        let tarball = tarball.clone();
                        let checksum = checksum.clone();
                        std::thread::spawn(move || {
                            let _ = serve_update(
                                stream,
                                &base,
                                &tag,
                                &target,
                                &tarball,
                                checksum.as_deref(),
                            );
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { addr, shutdown }
    }

    fn api(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for UpdateServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
    }
}

fn serve_update(
    mut stream: TcpStream,
    base: &str,
    tag: &str,
    target: &str,
    tarball: &[u8],
    checksum: Option<&str>,
) -> std::io::Result<()> {
    let Some(request_line) = read_request_line(&mut stream)? else {
        return Ok(());
    };
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_string();
    let tarball_name = format!("morpheus-{target}.tar.gz");

    if path.contains("/releases/latest") || path.contains("/releases/tags/") {
        let mut assets = vec![json!({
            "name": tarball_name,
            "browser_download_url": format!("{base}/download/{tarball_name}"),
        })];
        if checksum.is_some() {
            assets.push(json!({
                "name": format!("{tarball_name}.sha256"),
                "browser_download_url": format!("{base}/download/{tarball_name}.sha256"),
            }));
        }
        let body = json!({"tag_name": tag, "assets": assets}).to_string();
        return respond_update(&mut stream, 200, "OK", "application/json", body.as_bytes());
    }
    if path == format!("/download/{tarball_name}") {
        return respond_update(&mut stream, 200, "OK", "application/octet-stream", tarball);
    }
    if path == format!("/download/{tarball_name}.sha256") {
        if let Some(checksum) = checksum {
            return respond_update(&mut stream, 200, "OK", "text/plain", checksum.as_bytes());
        }
    }
    respond_update(
        &mut stream,
        404,
        "Not Found",
        "application/json",
        br#"{"message":"Not Found"}"#,
    )
}

fn read_request_line(stream: &mut TcpStream) -> std::io::Result<Option<String>> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..position]).into_owned();
            return Ok(head.lines().next().map(str::to_string));
        }
        if buffer.len() > 64 * 1024 {
            return Ok(None);
        }
    }
}

fn respond_update(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(body)?;
    stream.flush()
}

fn update_test_target() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("x86_64", "linux") => "x86_64-unknown-linux-gnu",
        ("aarch64", "linux") => "aarch64-unknown-linux-gnu",
        ("x86_64", "macos") => "x86_64-apple-darwin",
        ("aarch64", "macos") => "aarch64-apple-darwin",
        other => panic!("update tests need a shipped target triple, got {other:?}"),
    }
}

fn make_release_tarball(label: &str, program: &str) -> Vec<u8> {
    let dir = temp_dir(label);
    let payload = dir.join("payload");
    std::fs::create_dir_all(&payload).unwrap();
    std::fs::write(payload.join("morpheus"), program).unwrap();
    let archive = dir.join("release.tar.gz");
    let status = Command::new("tar")
        .arg("-czf")
        .arg(&archive)
        .arg("-C")
        .arg(&payload)
        .arg("morpheus")
        .status()
        .expect("run tar to build the release fixture");
    assert!(status.success(), "tar failed to build the release fixture");
    let bytes = std::fs::read(&archive).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    bytes
}

fn update_output(dir: &Path, api: &str, args: &[&str]) -> Output {
    let mut command = base(dir);
    command
        .env("MORPHEUS_UPDATE_API", api)
        .env("MORPHEUS_UPDATE_REPO", "owner/repo")
        .args(args);
    command.output().expect("spawn morpheus update")
}

fn update_leftovers(parent: &Path) -> Vec<String> {
    std::fs::read_dir(parent)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with(".morpheus-update-"))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn update_check_reports_available_release_without_touching_disk() {
    let dir = temp_dir("update-check");
    let target = update_test_target();
    let tarball = make_release_tarball("update-check-tar", "#!/bin/sh\necho nope\n");
    let server = UpdateServer::start("v999.0.0", target, tarball, None);
    let dest = dir.join("bin").join("morpheus");

    let output = update_output(
        &dir,
        &server.api(),
        &[
            "--json",
            "update",
            "--check",
            "--dest",
            dest.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["schema"], "morpheus-update/v1");
    assert_eq!(value["status"], "update_available");
    assert_eq!(value["source"], "remote");
    assert_eq!(value["target"], target);
    assert_eq!(value["updated"], false);
    assert!(!dest.exists(), "a check must not create the destination");
}

#[test]
fn update_check_reports_up_to_date_without_touching_disk() {
    let dir = temp_dir("update-current");
    let target = update_test_target();
    let tarball = make_release_tarball("update-current-tar", "#!/bin/sh\necho nope\n");
    let tag = format!("v{}", env!("CARGO_PKG_VERSION"));
    let server = UpdateServer::start(&tag, target, tarball, None);
    let dest = dir.join("bin").join("morpheus");

    let output = update_output(
        &dir,
        &server.api(),
        &[
            "--json",
            "update",
            "--check",
            "--dest",
            dest.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["schema"], "morpheus-update/v1");
    assert_eq!(value["status"], "up_to_date");
    assert_eq!(value["latest"], env!("CARGO_PKG_VERSION"));
    assert_eq!(value["updated"], false);
    assert!(!dest.exists(), "a check must not create the destination");
}

#[test]
fn update_reports_missing_target_asset_without_touching_the_binary() {
    let dir = temp_dir("update-missing-asset");
    let tarball = make_release_tarball("update-missing-tar", "#!/bin/sh\necho nope\n");
    // Publish an asset for a different target than the host binary.
    let server = UpdateServer::start("v999.0.0", "riscv64-unknown-linux-gnu", tarball, None);
    let dest = dir.join("bin").join("morpheus");
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    std::fs::write(&dest, "existing").unwrap();

    let output = update_output(
        &dir,
        &server.api(),
        &["--json", "update", "--dest", dest.to_str().unwrap()],
    );
    assert!(
        !output.status.success(),
        "a missing target asset must fail the update"
    );
    let value = json_of(&output);
    assert_eq!(value["schema"], "morpheus-update/v1");
    assert_eq!(value["status"], "error");
    assert!(
        value["error"]
            .as_str()
            .unwrap_or_default()
            .contains("no target asset"),
        "{value}"
    );
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "existing");
}

#[test]
fn update_installs_release_asset_atomically_and_runs_it() {
    let dir = temp_dir("update-install");
    let target = update_test_target();
    let program = "#!/bin/sh\necho morpheus-updated\n";
    let tarball = make_release_tarball("update-install-tar", program);
    let digest = morpheus_runtime::sha256_hex(&tarball);
    let checksum = format!("{digest}  morpheus-{target}.tar.gz\n");
    let server = UpdateServer::start("v999.0.0", target, tarball, Some(checksum));

    let dest = dir.join("bin").join("morpheus");
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    std::fs::write(&dest, "old binary").unwrap();

    let output = update_output(
        &dir,
        &server.api(),
        &[
            "--json",
            "update",
            "--version",
            "v999.0.0",
            "--dest",
            dest.to_str().unwrap(),
        ],
    );
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["schema"], "morpheus-update/v1");
    assert_eq!(value["status"], "updated");
    assert_eq!(value["source"], "remote");
    assert_eq!(value["target"], target);
    assert_eq!(value["checksum"], "verified");
    assert_eq!(value["updated"], true);
    assert_eq!(value["dest"], dest.display().to_string());

    assert_eq!(std::fs::read_to_string(&dest).unwrap(), program);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&dest).unwrap().permissions().mode();
        assert!(
            mode & 0o111 != 0,
            "installed binary is not executable: {mode:o}"
        );
    }
    let run = Command::new(&dest)
        .output()
        .expect("run the installed fixture binary");
    assert_eq!(String::from_utf8_lossy(&run.stdout), "morpheus-updated\n");
    assert!(
        update_leftovers(dest.parent().unwrap()).is_empty(),
        "temporary update files were left behind"
    );
}

#[test]
fn update_refuses_checksum_mismatch_and_leaves_binary_untouched() {
    let dir = temp_dir("update-checksum");
    let target = update_test_target();
    let tarball = make_release_tarball("update-checksum-tar", "#!/bin/sh\necho nope\n");
    let wrong = "0".repeat(64);
    let checksum = format!("{wrong}  morpheus-{target}.tar.gz\n");
    let server = UpdateServer::start("v999.0.0", target, tarball, Some(checksum));

    let dest = dir.join("bin").join("morpheus");
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    std::fs::write(&dest, "keep-me").unwrap();

    let output = update_output(
        &dir,
        &server.api(),
        &["--json", "update", "--dest", dest.to_str().unwrap()],
    );
    assert!(
        !output.status.success(),
        "a checksum mismatch must fail the update"
    );
    let value = json_of(&output);
    assert_eq!(value["schema"], "morpheus-update/v1");
    assert_eq!(value["status"], "error");
    assert!(
        value["error"]
            .as_str()
            .unwrap_or_default()
            .contains("checksum mismatch"),
        "{value}"
    );
    assert_eq!(std::fs::read_to_string(&dest).unwrap(), "keep-me");
    assert!(
        update_leftovers(dest.parent().unwrap()).is_empty(),
        "a refused update must not leave temporary files"
    );
}

#[test]
fn update_local_check_reports_without_building() {
    let dir = temp_dir("update-local-check");
    let dest = dir.join("bin").join("morpheus");
    let output = base(&dir)
        .args([
            "--json",
            "update",
            "--local",
            "--check",
            "--dest",
            dest.to_str().unwrap(),
        ])
        .output()
        .expect("spawn morpheus update --local --check");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["schema"], "morpheus-update/v1");
    assert_eq!(value["status"], "local_available");
    assert_eq!(value["source"], "local");
    assert_eq!(value["updated"], false);
    assert!(!dest.exists(), "a check must not create the destination");
}

#[test]
fn runs_tasks_and_artifacts_cli_expose_durable_state() {
    let dir = temp_dir("agent-cli-runs-tasks-artifacts");
    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"codex\", model = \"o4-mini\" }\n\
         reviewer = { harness = \"claude\", model = \"claude-opus\" }\n",
    )
    .unwrap();

    let bin = temp_dir("agent-cli-bin");
    let impl_count = bin.join("impl-count");
    let rev_count = bin.join("rev-count");
    write_fake_harness(
        &bin,
        "reasonix",
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"MORPHEUS PLAN PROTOCOL\"*) cat <<'JSON'\n{plan}\nJSON\n;;\n\
               *\"MORPHEUS PLAN RESULT\"*) cat <<'JSON'\n{synth}\nJSON\n;;\n\
               *) printf '%s' '{{\"status\":\"failed\",\"output\":\"unexpected\"}}'; exit 1 ;;\n\
             esac\n",
            plan = harness_envelope(TWO_STEP_PLAN),
            synth = harness_envelope("Synthesis: done.")
        ),
    );
    write_fake_harness(
        &bin,
        "codex",
        &format!(
            "#!/bin/sh\necho x >> '{}'\nprintf '%s' '{{\"status\":\"ok\",\"output\":\"implemented-step-artifact\"}}'\n",
            impl_count.display()
        ),
    );
    write_fake_harness(
        &bin,
        "claude",
        &format!(
            "#!/bin/sh\necho x >> '{}'\nprintf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"{{\\\"verdict\\\":\\\"PASS\\\",\\\"findings\\\":[]}}\"}}'\n",
            rev_count.display()
        ),
    );

    let out = orchestrator_run_json(&dir, &bin);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 1. runs list & inspect
    let runs_out = run(&dir, &["--json", "runs", "list"]);
    assert!(runs_out.status.success());
    let runs_json = json_of(&runs_out);
    assert_eq!(runs_json["version"], "morpheus-runs/v1");
    let run_id = runs_json["runs"][0]["id"]
        .as_str()
        .expect("run id")
        .to_string();

    let run_inspect = run(&dir, &["--json", "runs", "inspect", &run_id]);
    assert!(run_inspect.status.success());
    let inspect_json = json_of(&run_inspect);
    assert_eq!(inspect_json["version"], "morpheus-run-inspect/v1");
    assert_eq!(inspect_json["run"]["id"], run_id);

    // 2. tasks list & inspect
    let tasks_out = run(&dir, &["--json", "tasks", "list", "--run", &run_id]);
    assert!(tasks_out.status.success());
    let tasks_json = json_of(&tasks_out);
    assert_eq!(tasks_json["version"], "morpheus-tasks/v1");
    assert_eq!(tasks_json["tasks"].as_array().unwrap().len(), 2);

    let task_id = format!("{run_id}:s1");
    let task_inspect = run(&dir, &["--json", "tasks", "inspect", &task_id]);
    assert!(task_inspect.status.success());
    let task_json = json_of(&task_inspect);
    assert_eq!(task_json["version"], "morpheus-task-inspect/v1");
    assert_eq!(task_json["step"]["id"], "s1");

    // 3. artifacts list & inspect (step_output + verified mark)
    let sample = dir.join("sample.txt");
    std::fs::write(&sample, b"hello").unwrap();
    let verify_out = run(
        &dir,
        &[
            "--json",
            "verify",
            "hash",
            "--task",
            "t-art",
            "--claim",
            "hello hash",
            "--artifact",
            sample.to_str().unwrap(),
            "--expected",
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
        ],
    );
    assert!(verify_out.status.success());

    let arts_out = run(&dir, &["--json", "artifacts", "list"]);
    assert!(arts_out.status.success());
    let arts_json = json_of(&arts_out);
    assert_eq!(arts_json["version"], "morpheus-artifacts/v1");
    let arts = arts_json["artifacts"].as_array().unwrap();
    assert!(arts
        .iter()
        .any(|a| a["kind"] == "step_output" && a["id"] == task_id));
    assert!(arts
        .iter()
        .any(|a| a["kind"] == "mark" && a["task_id"] == "t-art"));

    let art_inspect = run(&dir, &["--json", "artifacts", "inspect", &task_id]);
    assert!(art_inspect.status.success());
    let art_json = json_of(&art_inspect);
    assert_eq!(art_json["version"], "morpheus-artifact-inspect/v1");
    assert!(art_json["content"]
        .as_str()
        .unwrap_or("")
        .contains("implemented-step-artifact"));

    // 4. tasks retry re-runs s2 without re-running s1
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let retry_out = base(&dir)
        .env("PATH", &path)
        .args(["--json", "tasks", "retry", &format!("{run_id}:s2")])
        .output()
        .expect("retry");
    assert!(
        retry_out.status.success(),
        "{}",
        String::from_utf8_lossy(&retry_out.stderr)
    );
    let impl_runs = std::fs::read_to_string(&impl_count)
        .unwrap()
        .lines()
        .count();
    let rev_runs = std::fs::read_to_string(&rev_count).unwrap().lines().count();
    assert_eq!(impl_runs, 1, "retrying s2 must not re-run completed s1");
    assert_eq!(rev_runs, 2, "retrying s2 must run s2 a second time");

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&bin);
}

#[test]
fn compiled_dag_skill_lists_and_runs_deterministically_with_zero_llm_calls() {
    let dir = temp_dir("compiled-skill-cli");
    assert!(run(&dir, &["init"]).status.success());

    let skill_dir = dir.join(".agents/skills/preflight-demo");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("skill.dag.json"),
        r#"{
            "version": 1,
            "name": "preflight-demo",
            "description": "Echo greeting and skip LLM when command exits 0",
            "nodes": [
                {
                    "id": "greet",
                    "kind": "exec",
                    "argv": ["printf", "hello-%s", "{{inputs.who}}"]
                },
                {
                    "id": "fix",
                    "kind": "llm",
                    "role": "implementer",
                    "task": "Fix failure",
                    "depends_on": ["greet"],
                    "when": { "op": "exit_code_ne", "step": "greet", "code": 0 }
                }
            ]
        }"#,
    )
    .unwrap();

    let listed = run_json(&dir, &["skills", "list", "--compiled"]);
    assert!(listed.status.success(), "{}", stdout(&listed));
    let listed_json = json_of(&listed);
    let found = listed_json["skills"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["name"] == "preflight-demo" && s["kind"] == "compiled");
    assert!(found, "expected preflight-demo in {listed_json}");

    let ran = run_json(
        &dir,
        &["skills", "run", "preflight-demo", "--arg", "who=morpheus"],
    );
    assert!(ran.status.success(), "{}", stdout(&ran));
    let run_json_val = json_of(&ran);
    assert_eq!(run_json_val["skill_name"], "preflight-demo");
    assert_eq!(run_json_val["exec_calls"], 1);
    assert_eq!(run_json_val["llm_calls"], 0);
    assert_eq!(run_json_val["omitted_llm_calls"], 1);
    assert_eq!(run_json_val["nodes"][0]["output"], "hello-morpheus");
    assert_eq!(run_json_val["nodes"][1]["skipped"], true);

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn agents_send_messages_inspect_watch_and_receipt_offloading_cli() {
    use morpheus_runtime::{DispatchConfig, MemoryStore, PlanJournal, PlanRun, TeamPlan};

    let dir = temp_dir("agents-comm-cli");
    assert!(run(&dir, &["init"]).status.success());

    let profile = profile_state_dir(&dir);
    let plan: TeamPlan = serde_json::from_value(json!({
        "goal": "audit messaging",
        "steps": [
            {"role": "implementer", "id": "s1", "task": "implement"},
            {"role": "reviewer", "id": "s2", "task": "review", "depends_on": ["s1"]}
        ]
    }))
    .unwrap();
    let config = DispatchConfig::default();
    let mut plan_run = PlanRun::new(&dir, "main", &plan, "audit messaging", &config);
    plan_run.record_started("s1", "implementer");
    let journal = PlanJournal::create(&profile, plan_run).unwrap();
    let impl_id = journal
        .step_lineage("s1", "implementer")
        .lineage
        .agent_id
        .expect("implementer agent id");
    let rev_id = journal
        .step_lineage("s2", "reviewer")
        .lineage
        .agent_id
        .expect("reviewer agent id");

    // 1. Send a large-body finding from running s1 to pending s2 -> offloads to receipt.
    let large_body = "AUDIT_PAYLOAD_LINE_".repeat(160);
    assert!(large_body.len() > morpheus_runtime::AGENT_MESSAGE_INLINE_LIMIT_BYTES);
    let sent_out = run_json(
        &dir,
        &[
            "agents",
            "send",
            &rev_id,
            "--kind",
            "finding",
            "--summary",
            "Large diff audit",
            "--body",
            &large_body,
            "--from",
            &impl_id,
            "--artifact",
            "src/lib.rs",
            "--artifact",
            "docs/spec.md",
        ],
    );
    assert!(
        sent_out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&sent_out),
        String::from_utf8_lossy(&sent_out.stderr)
    );
    let sent_json = json_of(&sent_out);
    assert_eq!(sent_json["version"], "morpheus-agent-message/v1");
    assert_eq!(sent_json["status"], "ok");
    let msg = &sent_json["message"];
    assert_eq!(msg["id"], "msg-1");
    assert_eq!(msg["from_agent"], impl_id);
    assert_eq!(msg["to_agent"], rev_id);
    assert_eq!(msg["kind"], "finding");
    assert_eq!(msg["summary"], "Large diff audit");
    assert!(msg["body"].is_null(), "large body must offload: {msg}");
    let handle = msg["body_handle"]
        .as_str()
        .expect("offloaded body_handle")
        .to_string();
    assert!(handle.starts_with("sha256:"), "{handle}");
    assert_eq!(msg["body_bytes"], large_body.len() as u64);
    assert_eq!(msg["artifact_refs"], json!(["src/lib.rs", "docs/spec.md"]));

    // Offloaded receipt recovers exact payload via MemoryStore.
    let recovered = MemoryStore::open(&profile)
        .unwrap()
        .read_handle(&handle)
        .unwrap();
    assert_eq!(String::from_utf8(recovered).unwrap(), large_body);

    // 2. Send a second message inferring --from from MORPHEUS_AGENT_ID.
    let env_sent = base(&dir)
        .env("MORPHEUS_AGENT_ID", &impl_id)
        .args([
            "--json",
            "agents",
            "send",
            &rev_id,
            "--kind",
            "review_request",
            "--summary",
            "Ready for pass two",
            "--body",
            "short inline note",
            "--reply-to",
            "msg-1",
        ])
        .output()
        .expect("send with MORPHEUS_AGENT_ID");
    assert!(
        env_sent.status.success(),
        "{}",
        String::from_utf8_lossy(&env_sent.stderr)
    );
    let env_json = json_of(&env_sent);
    assert_eq!(env_json["message"]["from_agent"], impl_id);
    assert_eq!(env_json["message"]["body"], "short inline note");
    assert!(env_json["message"]["body_handle"].is_null());
    assert_eq!(env_json["message"]["reply_to"], "msg-1");

    // 3. Unknown spoofed sender is rejected cleanly.
    let spoof = run_json(
        &dir,
        &[
            "agents",
            "send",
            &rev_id,
            "--kind",
            "question",
            "--summary",
            "spoofed",
            "--from",
            "spoofed-agent",
        ],
    );
    assert!(!spoof.status.success(), "spoofed sender must fail");

    // 4. `agents messages` and `agents messages --unread` return both messages.
    let msgs_out = run_json(&dir, &["agents", "messages", &rev_id, "--unread"]);
    assert!(msgs_out.status.success(), "{}", stdout(&msgs_out));
    let msgs_json = json_of(&msgs_out);
    assert_eq!(msgs_json["version"], "morpheus-agent-messages/v1");
    assert_eq!(msgs_json["agent_id"], rev_id);
    assert_eq!(msgs_json["unread_only"], true);
    assert_eq!(msgs_json["messages"].as_array().unwrap().len(), 2);

    // 5. `agents inspect` includes messages in JSON and summary/count in human output.
    let inspect_json = json_of(&run_json(&dir, &["agents", "inspect", &rev_id]));
    assert_eq!(inspect_json["version"], "morpheus-agent-inspect/v1");
    assert_eq!(
        inspect_json["agent"]["messages"].as_array().unwrap().len(),
        2
    );
    assert_eq!(inspect_json["agent"]["messages"][0]["body_handle"], handle);

    let inspect_human = run(&dir, &["agents", "inspect", &rev_id]);
    assert!(inspect_human.status.success());
    let human_text = stdout(&inspect_human);
    assert!(
        human_text.contains("messages 2 (2 unread)"),
        "expected message count in inspect human output:\n{human_text}"
    );
    assert!(human_text.contains("Large diff audit"), "{human_text}");
    assert!(human_text.contains(&handle), "{human_text}");

    // 6. `agents watch --jsonl --no-follow` emits message_received events in order.
    let watch_out = run(
        &dir,
        &["agents", "watch", &rev_id, "--jsonl", "--no-follow"],
    );
    assert!(
        watch_out.status.success(),
        "{}",
        String::from_utf8_lossy(&watch_out.stderr)
    );
    let events: Vec<Value> = stdout(&watch_out)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("jsonl event"))
        .collect();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["sequence"], 1);
    assert_eq!(events[0]["kind"]["type"], "message_received");
    assert_eq!(events[0]["kind"]["from_agent"], impl_id);
    assert_eq!(events[0]["kind"]["summary"], "Large diff audit");
    assert_eq!(events[1]["sequence"], 2);
    assert_eq!(events[1]["kind"]["type"], "message_received");
    assert_eq!(events[1]["kind"]["summary"], "Ready for pass two");

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn live_peer_message_reaches_paused_builtin_worker_directly_once() {
    use morpheus_runtime::{AgentStore, DispatchConfig, DispatchEvent, SessionLineageRecord};
    use std::sync::mpsc;
    use std::sync::Mutex;

    fn read_http_request(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => break,
            }
            if let Some(end) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if buf.len() >= end + 4 + length {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn sse(events: &[Value]) -> String {
        let mut body = String::new();
        for event in events {
            body.push_str(&format!("data: {event}\n\n"));
        }
        body.push_str("data: [DONE]\n\n");
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    }

    let dir = temp_dir("agents-comm-live-peer");
    assert!(run(&dir, &["init"]).status.success());
    std::fs::write(dir.join("target.txt"), "hello workspace\n").unwrap();

    // Route the implementer slot to the built-in harness on our local provider.
    let profile_path = dir
        .join(".morpheus")
        .join("profiles")
        .join("implementer.toml");
    let profile_toml = std::fs::read_to_string(&profile_path).unwrap();
    let profile_toml = set_toml_string(&profile_toml, "harness", "morpheus");
    let profile_toml = set_toml_string(&profile_toml, "provider", "ollama");
    std::fs::write(&profile_path, profile_toml).unwrap();

    // Register an active sibling reviewer under the same parent tab ("main")
    // so the live message is an authentic peer-to-peer send.
    let state_dir = profile_state_dir(&dir);
    let store = AgentStore::new(&state_dir);
    let peer_lineage = SessionLineageRecord::delegated("main", None, "reviewer", None, None);
    let peer_id = peer_lineage.agent_id.as_deref().unwrap().to_string();
    let peer_monitor = store
        .monitor(&DispatchConfig::default(), &peer_lineage)
        .unwrap();
    peer_monitor.emit(DispatchEvent::Started {
        id: "reviewer".into(),
        role: "reviewer".into(),
        harness: "morpheus".into(),
        model: "test-model".into(),
        task: "peer review".into(),
    });

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let server_stop = Arc::clone(&stop);

    let (paused_tx, paused_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let child_requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let orch_requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let server_child_reqs = Arc::clone(&child_requests);
    let server_orch_reqs = Arc::clone(&orch_requests);

    let server = std::thread::spawn(move || {
        let mut child_turn = 0usize;
        let mut paused_tx = Some(paused_tx);
        'accept: while !server_stop.load(Ordering::Relaxed) {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(_) => break 'accept,
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let request = read_http_request(&mut stream);
            let response = if request.contains("[MORPHEUS IMPLEMENTER]") {
                child_turn += 1;
                server_child_reqs.lock().unwrap().push(request);
                match child_turn {
                    1 => {
                        // Pause turn 1 while the test thread sends a live peer message.
                        if let Some(tx) = paused_tx.take() {
                            let _ = tx.send(());
                        }
                        let _ = release_rx.recv_timeout(Duration::from_secs(10));
                        sse(&[
                            json!({
                                "choices": [{
                                    "delta": {
                                        "tool_calls": [{
                                            "index": 0,
                                            "id": "call_read_1",
                                            "function": {
                                                "name": "read",
                                                "arguments": "{\"path\":\"target.txt\"}"
                                            }
                                        }]
                                    },
                                    "finish_reason": "tool_calls"
                                }]
                            }),
                            json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}),
                        ])
                    }
                    2 => sse(&[
                        json!({
                            "choices": [{
                                "delta": {
                                    "tool_calls": [{
                                        "index": 0,
                                        "id": "call_read_2",
                                        "function": {
                                            "name": "read",
                                            "arguments": "{\"path\":\"target.txt\"}"
                                        }
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }]
                        }),
                        json!({"choices": [], "usage": {"prompt_tokens": 20, "completion_tokens": 5}}),
                    ]),
                    _ => sse(&[
                        json!({
                            "choices": [{"delta": {"content": "child finished with peer note"}, "finish_reason": "stop"}]
                        }),
                        json!({"choices": [], "usage": {"prompt_tokens": 30, "completion_tokens": 5}}),
                    ]),
                }
            } else {
                server_orch_reqs.lock().unwrap().push(request.clone());
                if request.contains("\"role\": \"tool\"") || request.contains("\"role\":\"tool\"") {
                    sse(&[
                        json!({
                            "choices": [{"delta": {"content": "orchestrator done"}, "finish_reason": "stop"}]
                        }),
                        json!({"choices": [], "usage": {"prompt_tokens": 20, "completion_tokens": 3}}),
                    ])
                } else {
                    sse(&[
                        json!({
                            "choices": [{
                                "delta": {
                                    "tool_calls": [{
                                        "index": 0,
                                        "id": "call_dispatch",
                                        "function": {
                                            "name": "dispatch",
                                            "arguments": "{\"role\":\"implementer\",\"task\":\"inspect target\"}"
                                        }
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }]
                        }),
                        json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}),
                    ])
                }
            };
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });

    let base_url = format!("http://{addr}/v1");
    let child_base = format!("http://{addr}");
    let runner = base(&dir)
        .env("MORPHEUS_TRUST_WORKSPACE", "1")
        .env("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY", "1")
        .env("OLLAMA_HOST", &child_base)
        .args([
            "--tab",
            "main",
            "--json",
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
            "--base-url",
            &base_url,
            "--model",
            "test-model",
            "delegate the work",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn orchestrator");

    // Wait until the delegated built-in worker is paused inside its first model call.
    paused_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("delegated worker did not reach turn 1");

    // Send a live peer message directly from main-reviewer to main-implementer.
    let send_out = run_json(
        &dir,
        &[
            "agents",
            "send",
            "main-implementer",
            "--from",
            &peer_id,
            "--kind",
            "correction",
            "--summary",
            "PEER_CORRECTION_DIRECT_777",
            "--body",
            "preserve existing error code",
            "--artifact",
            "target.txt",
        ],
    );
    assert!(
        send_out.status.success(),
        "live send failed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&send_out),
        String::from_utf8_lossy(&send_out.stderr)
    );
    assert_eq!(json_of(&send_out)["version"], "morpheus-agent-message/v1");

    // Resume the paused worker so it finishes its tool call and consumes the message.
    let _ = release_tx.send(());
    let output = runner.wait_with_output().expect("wait orchestrator");
    stop.store(true, Ordering::Relaxed);
    let _ = server.join();
    drop(peer_monitor);

    assert!(
        output.status.success(),
        "orchestrator failed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );

    let child_reqs = child_requests.lock().unwrap();
    let orch_reqs = orch_requests.lock().unwrap();
    assert_eq!(
        orch_reqs.len(),
        2,
        "orchestrator must not relay peer messages"
    );
    assert_eq!(child_reqs.len(), 3, "expected 3 worker turns");
    assert_eq!(
        child_reqs[0].matches("PEER_CORRECTION_DIRECT_777").count(),
        0,
        "peer message must not exist on turn 1"
    );
    assert_eq!(
        child_reqs[1].matches("PEER_CORRECTION_DIRECT_777").count(),
        1,
        "peer message must arrive directly on turn 2: {}",
        child_reqs[1]
    );
    assert!(child_reqs[1].contains(&format!("from={peer_id}")));
    assert!(child_reqs[1].contains("kind=correction"));
    assert_eq!(
        child_reqs[2].matches("PEER_CORRECTION_DIRECT_777").count(),
        1,
        "peer message must be delivered exactly once (not duplicated on turn 3)"
    );

    let unread = json_of(&run_json(
        &dir,
        &["agents", "messages", "main-implementer", "--unread"],
    ));
    assert_eq!(unread["messages"].as_array().unwrap().len(), 0);
    let all_msgs = json_of(&run_json(&dir, &["agents", "messages", "main-implementer"]));
    assert_eq!(all_msgs["messages"].as_array().unwrap().len(), 1);
    assert!(all_msgs["messages"][0]["delivered_at_unix_ms"].is_u64());

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn external_harness_plan_step_drains_queued_pending_messages_before_launch() {
    use morpheus_runtime::{
        DispatchConfig, DispatchTarget, PlanJournal, PlanRun, PlanRunStatus, StepOutcome, TeamPlan,
    };

    let dir = temp_dir("agents-comm-external-plan");
    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());

    let bin = temp_dir("agents-comm-ext-bin");
    let captured_prompt = bin.join("claude-args.txt");
    write_fake_harness(
        &bin,
        "claude",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"{{\\\"verdict\\\":\\\"PASS\\\",\\\"findings\\\":[]}}\"}}'\n",
            captured_prompt.display()
        ),
    );

    let profile = profile_state_dir(&dir);
    let plan: TeamPlan = serde_json::from_value(json!({
        "goal": "review with queued message",
        "steps": [
            {"role": "implementer", "id": "s1", "task": "implement"},
            {"role": "reviewer", "id": "s2", "task": "review code", "depends_on": ["s1"]}
        ]
    }))
    .unwrap();
    let config = DispatchConfig {
        tab: "main".into(),
        implementer: Some(DispatchTarget {
            harness: "codex".into(),
            model: "o4-mini".into(),
            provider: None,
            base_url: None,
            api_key_env: None,
        }),
        reviewer: Some(DispatchTarget {
            harness: "claude".into(),
            model: "claude-opus".into(),
            provider: None,
            base_url: None,
            api_key_env: None,
        }),
        ..DispatchConfig::default()
    };
    let mut plan_run = PlanRun::new(&dir, "main", &plan, "review with queued message", &config);
    plan_run.record_completed(
        &plan.steps[0],
        &StepOutcome {
            id: "s1".into(),
            role: "implementer".into(),
            status: "ok".into(),
            output: "done".into(),
            is_error: false,
        },
    );
    plan_run.status = PlanRunStatus::Running;
    let run_id = plan_run.id.clone();
    let journal = PlanJournal::create(&profile, plan_run).unwrap();
    let impl_id = journal
        .step_lineage("s1", "implementer")
        .lineage
        .agent_id
        .expect("impl id");
    let rev_id = journal
        .step_lineage("s2", "reviewer")
        .lineage
        .agent_id
        .expect("rev id");

    let large_body = "EXTERNAL_REVIEW_CONTEXT_".repeat(140);
    let send_out = run_json(
        &dir,
        &[
            "agents",
            "send",
            &rev_id,
            "--from",
            &impl_id,
            "--kind",
            "artifact_reference",
            "--summary",
            "Focus on parser bounds",
            "--body",
            &large_body,
            "--artifact",
            "src/parser.rs",
        ],
    );
    assert!(send_out.status.success(), "{}", stdout(&send_out));
    let handle = json_of(&send_out)["message"]["body_handle"]
        .as_str()
        .expect("offloaded handle")
        .to_string();

    // Mark interrupted so `plan resume` can resume step s2 on external claude.
    journal
        .update(|run| run.status = PlanRunStatus::Interrupted)
        .unwrap();

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let resumed = base(&dir)
        .env("PATH", &path)
        .args(["--json", "plan", "resume", &run_id])
        .output()
        .expect("plan resume");
    assert!(
        resumed.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&resumed),
        String::from_utf8_lossy(&resumed.stderr)
    );

    let prompt_seen = std::fs::read_to_string(&captured_prompt).expect("captured claude args");
    assert!(prompt_seen.contains("[AGENT MESSAGES]"), "{prompt_seen}");
    assert!(
        prompt_seen.contains("Focus on parser bounds"),
        "{prompt_seen}"
    );
    assert!(prompt_seen.contains("src/parser.rs"), "{prompt_seen}");
    assert!(prompt_seen.contains(&handle), "{prompt_seen}");
    assert!(
        !prompt_seen.contains(&large_body),
        "external prompt must carry receipt handle, not raw large body"
    );

    let unread = json_of(&run_json(
        &dir,
        &["agents", "messages", &rev_id, "--unread"],
    ));
    assert_eq!(unread["messages"].as_array().unwrap().len(), 0);

    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(bin);
}

#[test]
fn external_harness_retry_after_failure_delivers_unread_messages() {
    use morpheus_runtime::{
        DispatchConfig, DispatchTarget, PlanJournal, PlanRun, PlanRunStatus, StepOutcome, TeamPlan,
    };

    let dir = temp_dir("agents-comm-external-retry");
    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());

    let profile = profile_state_dir(&dir);
    let plan: TeamPlan = serde_json::from_value(json!({
        "goal": "retry external review with queued message",
        "steps": [
            {"role": "implementer", "id": "s1", "task": "implement"},
            {"role": "reviewer", "id": "s2", "task": "review code", "depends_on": ["s1"]}
        ]
    }))
    .unwrap();
    let config = DispatchConfig {
        tab: "main".into(),
        implementer: Some(DispatchTarget {
            harness: "codex".into(),
            model: "o4-mini".into(),
            provider: None,
            base_url: None,
            api_key_env: None,
        }),
        reviewer: Some(DispatchTarget {
            harness: "claude".into(),
            model: "claude-opus".into(),
            provider: None,
            base_url: None,
            api_key_env: None,
        }),
        ..DispatchConfig::default()
    };
    let mut plan_run = PlanRun::new(&dir, "main", &plan, "retry external review", &config);
    plan_run.record_completed(
        &plan.steps[0],
        &StepOutcome {
            id: "s1".into(),
            role: "implementer".into(),
            status: "ok".into(),
            output: "done".into(),
            is_error: false,
        },
    );
    plan_run.status = PlanRunStatus::Interrupted;
    let run_id = plan_run.id.clone();
    let journal = PlanJournal::create(&profile, plan_run).unwrap();
    let rev_id = journal
        .step_lineage("s2", "reviewer")
        .lineage
        .agent_id
        .expect("rev id");

    let bin = temp_dir("agents-comm-ext-retry-bin");
    let marker = bin.join("attempt1-done");
    let captured_prompt = bin.join("claude-retry-args.txt");
    let morpheus_bin = env!("CARGO_BIN_EXE_morpheus");
    // Call 1 queues a message while `s2` is running and exits 1 (leaving Kind::Failed
    // as the final event in events.jsonl and an unread message in messages.jsonl).
    // Call 2 captures its args and returns a valid PASS verdict.
    write_fake_harness(
        &bin,
        "claude",
        &format!(
            "#!/bin/sh\nif [ ! -f '{}' ]; then\n  touch '{}'\n  '{}' --dir '{}' --json agents send '{}' --from operator --kind correction --summary 'QUEUED_BEFORE_RETRY_FAILURE' --body 'deliver on retry after failure' >/dev/null\n  echo 'simulated external failure' >&2\n  exit 1\nfi\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"{{\\\"verdict\\\":\\\"PASS\\\",\\\"findings\\\":[]}}\"}}'\n",
            marker.display(),
            marker.display(),
            morpheus_bin,
            dir.display(),
            rev_id,
            captured_prompt.display()
        ),
    );

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // Attempt 1 fails, leaving Kind::Failed as the last event and 1 unread message.
    let first = base(&dir)
        .env("PATH", &path)
        .args(["--json", "plan", "resume", &run_id])
        .output()
        .expect("plan resume attempt 1");
    assert!(
        !first.status.success() || json_of(&first)["status"] != "passed",
        "attempt 1 should fail: {}",
        stdout(&first)
    );
    let unread_after_fail = json_of(&run_json(
        &dir,
        &["agents", "messages", &rev_id, "--unread"],
    ));
    assert_eq!(
        unread_after_fail["messages"].as_array().unwrap().len(),
        1,
        "message queued during failed attempt must remain unread before retry"
    );

    // Retry s2 via `tasks retry`: Started resets log.finished=false before consume_messages,
    // so the external claude invocation receives the unread message and marks it delivered.
    let retried = base(&dir)
        .env("PATH", &path)
        .args(["--json", "tasks", "retry", "s2", "--run", &run_id])
        .output()
        .expect("tasks retry");
    assert!(
        retried.status.success(),
        "tasks retry failed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&retried),
        String::from_utf8_lossy(&retried.stderr)
    );

    let prompt_seen =
        std::fs::read_to_string(&captured_prompt).expect("captured retry claude args");
    assert!(prompt_seen.contains("[AGENT MESSAGES]"), "{prompt_seen}");
    assert!(
        prompt_seen.contains("QUEUED_BEFORE_RETRY_FAILURE"),
        "{prompt_seen}"
    );
    assert!(
        prompt_seen.contains("deliver on retry after failure"),
        "{prompt_seen}"
    );

    let unread_after_retry = json_of(&run_json(
        &dir,
        &["agents", "messages", &rev_id, "--unread"],
    ));
    assert_eq!(
        unread_after_retry["messages"].as_array().unwrap().len(),
        0,
        "retried external step must mark unread message delivered"
    );
    let all_after_retry = json_of(&run_json(&dir, &["agents", "messages", &rev_id]));
    assert_eq!(all_after_retry["messages"].as_array().unwrap().len(), 1);
    assert!(all_after_retry["messages"][0]["delivered_at_unix_ms"].is_u64());

    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(bin);
}

fn init_git_repo_for_worktree_cli(dir: &Path) {
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .status()
        .expect("git init")
        .success());
    std::fs::write(
        dir.join(".gitignore"),
        ".home/\n.xdg-config/\n.xdg-data/\n.xdg-cache/\n.morpheus/\n",
    )
    .unwrap();
    std::fs::write(dir.join("shared.txt"), "original\n").unwrap();
    assert!(Command::new("git")
        .args(["add", "-A"])
        .current_dir(dir)
        .status()
        .expect("git add")
        .success());
    assert!(Command::new("git")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@local")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@local")
        .args(["commit", "-q", "-m", "initial"])
        .current_dir(dir)
        .status()
        .expect("git commit")
        .success());
}

#[test]
fn parallel_isolated_worktrees_integrate_disjoint_edits_and_pass_read_only_review() {
    let dir = temp_dir("worktree-cli-pass");
    let bin = temp_dir("worktree-cli-pass-bin");
    init_git_repo_for_worktree_cli(&dir);
    // Pre-wave dirty edit must survive through parallel integration.
    std::fs::write(dir.join("shared.txt"), "dirty-pre-wave\n").unwrap();

    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n\
         reviewer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n",
    )
    .unwrap();

    let w1_cwd = bin.join("w1.cwd");
    let w2_cwd = bin.join("w2.cwd");
    let r1_cwd = bin.join("r1.cwd");
    let w1_started = bin.join("w1.started");
    let w2_started = bin.join("w2.started");

    let plan_block = "```morpheus-plan\n\
{\"goal\":\"parallel worktree build\",\"isolated_worktrees\":true,\"max_parallel\":2,\"steps\":[\
{\"id\":\"w1\",\"role\":\"implementer\",\"task\":\"WRITE_ALPHA\"},\
{\"id\":\"w2\",\"role\":\"implementer\",\"task\":\"WRITE_BETA\"},\
{\"id\":\"r1\",\"role\":\"reviewer\",\"task\":\"VERIFY_INTEGRATED\",\"depends_on\":[\"w1\",\"w2\"],\"read_only\":true,\"repair\":false}\
],\"max_rounds\":1}\n\
```";
    let envelope = |result: &str| {
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "duration_ms": 1,
            "num_turns": 1,
            "result": result,
            "usage": { "input_tokens": 1, "output_tokens": 1, "cache_read_input_tokens": 0 }
        })
        .to_string()
    };
    let plan_json = envelope(plan_block);
    let impl_w1_json = envelope("wrote alpha.txt");
    let impl_w2_json = envelope("wrote beta.txt");
    let rev_pass_json = envelope("{\"verdict\":\"PASS\",\"findings\":[]}");
    let rev_fail_json = envelope(
        "{\"verdict\":\"NEEDS_FIX\",\"findings\":[{\"file\":\"alpha.txt\",\"severity\":\"high\",\"invariant\":\"integrated files missing\",\"repro\":\"check alpha.txt and beta.txt\"}]}",
    );
    let synth_json = envelope("Synthesis: PASS.");

    write_fake_harness(
        &bin,
        "reasonix",
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"[MORPHEUS IMPLEMENTER]\"*\"WRITE_ALPHA\"*)\n\
                 pwd > '{w1_cwd}'\n\
                 : > '{w1_started}'\n\
                 i=0; while [ ! -f '{w2_started}' ] && [ $i -lt 60 ]; do sleep 0.05; i=$((i+1)); done\n\
                 printf 'alpha from w1\\n' > alpha.txt\n\
                 cat <<'JSON'\n{impl_w1_json}\nJSON\n\
                 ;;\n\
               *\"[MORPHEUS IMPLEMENTER]\"*\"WRITE_BETA\"*)\n\
                 pwd > '{w2_cwd}'\n\
                 : > '{w2_started}'\n\
                 i=0; while [ ! -f '{w1_started}' ] && [ $i -lt 60 ]; do sleep 0.05; i=$((i+1)); done\n\
                 printf 'beta from w2\\n' > beta.txt\n\
                 cat <<'JSON'\n{impl_w2_json}\nJSON\n\
                 ;;\n\
               *\"[MORPHEUS REVIEWER]\"*)\n\
                 pwd > '{r1_cwd}'\n\
                 if [ -f alpha.txt ] && [ -f beta.txt ] && grep -qx 'alpha from w1' alpha.txt && grep -qx 'beta from w2' beta.txt; then\n\
                   cat <<'JSON'\n{rev_pass_json}\nJSON\n\
                 else\n\
                   cat <<'JSON'\n{rev_fail_json}\nJSON\n\
                 fi\n\
                 ;;\n\
               *\"MORPHEUS PLAN RESULT\"*)\n\
                 cat <<'JSON'\n{synth_json}\nJSON\n\
                 ;;\n\
               *)\n\
                 cat <<'JSON'\n{plan_json}\nJSON\n\
                 ;;\n\
             esac\n",
            w1_cwd = w1_cwd.display(),
            w2_cwd = w2_cwd.display(),
            r1_cwd = r1_cwd.display(),
            w1_started = w1_started.display(),
            w2_started = w2_started.display(),
        ),
    );

    let output = orchestrator_run_json(&dir, &bin);
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["status"], "pass", "{value}");
    assert_eq!(value["plan"]["verdict"], "PASS", "{value}");
    assert_eq!(value["exit_code"], 0, "{value}");

    let c1 = std::fs::read_to_string(&w1_cwd).unwrap().trim().to_string();
    let c2 = std::fs::read_to_string(&w2_cwd).unwrap().trim().to_string();
    let cr = std::fs::read_to_string(&r1_cwd).unwrap().trim().to_string();
    let canon_dir = std::fs::canonicalize(&dir).unwrap();
    assert_ne!(c1, c2, "implementers must run in separate worktrees");
    assert_ne!(PathBuf::from(&c1), canon_dir);
    assert_ne!(PathBuf::from(&c2), canon_dir);
    assert_eq!(
        std::fs::canonicalize(&cr).unwrap(),
        canon_dir,
        "independent reviewer must inspect the integrated base repo"
    );

    assert_eq!(
        std::fs::read_to_string(dir.join("alpha.txt")).unwrap(),
        "alpha from w1\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("beta.txt")).unwrap(),
        "beta from w2\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("shared.txt")).unwrap(),
        "dirty-pre-wave\n"
    );

    // Zero leaked temporary worktrees.
    let wt_list = Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(&dir)
        .output()
        .expect("git worktree list");
    assert!(wt_list.status.success());
    let wt_text = String::from_utf8_lossy(&wt_list.stdout);
    let wt_count = wt_text
        .lines()
        .filter(|line| line.starts_with("worktree "))
        .count();
    assert_eq!(wt_count, 1, "temporary worktrees leaked:\n{wt_text}");
    assert!(!Path::new(&c1).exists());
    assert!(!Path::new(&c2).exists());

    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(bin);
}

#[test]
fn parallel_isolated_worktrees_detect_conflict_rollback_and_preserve_worktree() {
    let dir = temp_dir("worktree-cli-conflict");
    let bin = temp_dir("worktree-cli-conflict-bin");
    init_git_repo_for_worktree_cli(&dir);
    std::fs::write(dir.join("pre_wave.txt"), "keep-me\n").unwrap();

    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n\
         reviewer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n",
    )
    .unwrap();

    let w1_cwd = bin.join("w1.cwd");
    let w2_cwd = bin.join("w2.cwd");
    let reviewer_ran = bin.join("reviewer.ran");

    let plan_block = "```morpheus-plan\n\
{\"goal\":\"conflicting parallel edits\",\"isolated_worktrees\":true,\"max_parallel\":2,\"steps\":[\
{\"id\":\"w1\",\"role\":\"implementer\",\"task\":\"CONFLICT_W1\"},\
{\"id\":\"w2\",\"role\":\"implementer\",\"task\":\"CONFLICT_W2\"},\
{\"id\":\"r1\",\"role\":\"reviewer\",\"task\":\"VERIFY\",\"depends_on\":[\"w1\",\"w2\"],\"read_only\":true,\"repair\":false}\
],\"max_rounds\":1}\n\
```";
    let envelope = |result: &str| {
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "duration_ms": 1,
            "num_turns": 1,
            "result": result,
            "usage": { "input_tokens": 1, "output_tokens": 1, "cache_read_input_tokens": 0 }
        })
        .to_string()
    };
    let plan_json = envelope(plan_block);
    let impl_w1_json = envelope("w1 edited shared.txt");
    let impl_w2_json = envelope("w2 edited shared.txt");
    let rev_pass_json = envelope("{\"verdict\":\"PASS\",\"findings\":[]}");
    let synth_json = envelope("Synthesis: BLOCKED due to worktree conflict.");

    write_fake_harness(
        &bin,
        "reasonix",
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"[MORPHEUS IMPLEMENTER]\"*\"CONFLICT_W1\"*)\n\
                 pwd > '{w1_cwd}'\n\
                 printf 'from w1\\n' > shared.txt\n\
                 printf 'w1 extra\\n' > w1_only.txt\n\
                 cat <<'JSON'\n{impl_w1_json}\nJSON\n\
                 ;;\n\
               *\"[MORPHEUS IMPLEMENTER]\"*\"CONFLICT_W2\"*)\n\
                 pwd > '{w2_cwd}'\n\
                 printf 'from w2\\n' > shared.txt\n\
                 cat <<'JSON'\n{impl_w2_json}\nJSON\n\
                 ;;\n\
               *\"[MORPHEUS REVIEWER]\"*)\n\
                 : > '{reviewer_ran}'\n\
                 cat <<'JSON'\n{rev_pass_json}\nJSON\n\
                 ;;\n\
               *\"MORPHEUS PLAN RESULT\"*)\n\
                 cat <<'JSON'\n{synth_json}\nJSON\n\
                 ;;\n\
               *)\n\
                 cat <<'JSON'\n{plan_json}\nJSON\n\
                 ;;\n\
             esac\n",
            w1_cwd = w1_cwd.display(),
            w2_cwd = w2_cwd.display(),
            reviewer_ran = reviewer_ran.display(),
        ),
    );

    let output = orchestrator_run_json(&dir, &bin);
    assert_eq!(
        output.status.code(),
        Some(1),
        "blocked conflict plan must exit 1\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["status"], "blocked", "{value}");
    assert_eq!(value["plan"]["status"], "blocked", "{value}");
    let stopped = value["plan"]["stopped"].as_str().unwrap_or("");
    assert!(
        stopped.contains("worktree integration conflict in step w2"),
        "{stopped}"
    );
    assert!(stopped.contains("shared.txt"), "{stopped}");
    assert!(stopped.contains("step w1"), "{stopped}");

    // First implementer's edits must be rolled back atomically while pre-wave state remains.
    assert_eq!(
        std::fs::read_to_string(dir.join("shared.txt")).unwrap(),
        "original\n"
    );
    assert!(!dir.join("w1_only.txt").exists());
    assert_eq!(
        std::fs::read_to_string(dir.join("pre_wave.txt")).unwrap(),
        "keep-me\n"
    );
    assert!(
        !reviewer_ran.exists(),
        "reviewer must not run after a rolled-back conflict wave"
    );

    // Conflicted worktree w2 must be preserved on disk for inspection.
    let c1 = std::fs::read_to_string(&w1_cwd).unwrap().trim().to_string();
    let c2 = std::fs::read_to_string(&w2_cwd).unwrap().trim().to_string();
    assert!(!Path::new(&c1).exists(), "w1 worktree should be removed");
    assert!(
        Path::new(&c2).is_dir(),
        "conflicted w2 worktree must be preserved at {c2}"
    );
    assert_eq!(
        std::fs::read_to_string(Path::new(&c2).join("shared.txt")).unwrap(),
        "from w2\n"
    );

    // Journal must not mark rolled-back steps completed.
    let journal_path = std::fs::read_dir(profile_state_dir(&dir).join("plans"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let plan_run: Value = serde_json::from_slice(&std::fs::read(journal_path).unwrap()).unwrap();
    assert_eq!(
        plan_run["completed_steps"].as_array().unwrap().len(),
        0,
        "rolled-back steps must not be persisted as completed: {plan_run}"
    );

    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(bin);
}

#[test]
fn parallel_isolated_worktrees_resume_after_conflict_allocates_fresh_worktree_paths() {
    let dir = temp_dir("worktree-cli-resume");
    let bin = temp_dir("worktree-cli-resume-bin");
    init_git_repo_for_worktree_cli(&dir);

    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n\
         reviewer = { harness = \"reasonix\", model = \"deepseek-v4.1-pro\" }\n",
    )
    .unwrap();

    let w1_cwds = bin.join("w1.cwds");
    let w2_cwds = bin.join("w2.cwds");
    let resolved_flag = bin.join("resolved.flag");
    let reviewer_ran = bin.join("reviewer.ran");

    let plan_block = "```morpheus-plan\n\
{\"goal\":\"resume after worktree conflict\",\"isolated_worktrees\":true,\"max_parallel\":2,\"steps\":[\
{\"id\":\"w1\",\"role\":\"implementer\",\"task\":\"RESUME_W1\"},\
{\"id\":\"w2\",\"role\":\"implementer\",\"task\":\"RESUME_W2\"},\
{\"id\":\"r1\",\"role\":\"reviewer\",\"task\":\"VERIFY\",\"depends_on\":[\"w1\",\"w2\"],\"read_only\":true,\"repair\":false}\
],\"max_rounds\":1}\n\
```";
    let envelope = |result: &str| {
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "duration_ms": 1,
            "num_turns": 1,
            "result": result,
            "usage": { "input_tokens": 1, "output_tokens": 1, "cache_read_input_tokens": 0 }
        })
        .to_string()
    };
    let plan_json = envelope(plan_block);
    let impl_w1_json = envelope("w1 done");
    let impl_w2_json = envelope("w2 done");
    let rev_pass_json = envelope("{\"verdict\":\"PASS\",\"findings\":[]}");
    let synth_json = envelope("Synthesis complete.");

    write_fake_harness(
        &bin,
        "reasonix",
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *\"[MORPHEUS IMPLEMENTER]\"*\"RESUME_W1\"*)\n\
                 pwd >> '{w1_cwds}'\n\
                 printf 'from w1\\n' > shared.txt\n\
                 printf 'w1 extra\\n' > w1_only.txt\n\
                 cat <<'JSON'\n{impl_w1_json}\nJSON\n\
                 ;;\n\
               *\"[MORPHEUS IMPLEMENTER]\"*\"RESUME_W2\"*)\n\
                 pwd >> '{w2_cwds}'\n\
                 if [ -f '{resolved_flag}' ]; then\n\
                   printf 'from w2 disjoint\\n' > w2_only.txt\n\
                 else\n\
                   printf 'from w2 conflict\\n' > shared.txt\n\
                 fi\n\
                 cat <<'JSON'\n{impl_w2_json}\nJSON\n\
                 ;;\n\
               *\"[MORPHEUS REVIEWER]\"*)\n\
                 : > '{reviewer_ran}'\n\
                 cat <<'JSON'\n{rev_pass_json}\nJSON\n\
                 ;;\n\
               *\"MORPHEUS PLAN RESULT\"*)\n\
                 cat <<'JSON'\n{synth_json}\nJSON\n\
                 ;;\n\
               *)\n\
                 cat <<'JSON'\n{plan_json}\nJSON\n\
                 ;;\n\
             esac\n",
            w1_cwds = w1_cwds.display(),
            w2_cwds = w2_cwds.display(),
            resolved_flag = resolved_flag.display(),
            reviewer_ran = reviewer_ran.display(),
        ),
    );

    // Attempt 1: hits a worktree conflict on shared.txt and preserves w2's worktree.
    let first = orchestrator_run_json(&dir, &bin);
    assert_eq!(
        first.status.code(),
        Some(1),
        "first attempt must block on conflict\nstdout:\n{}\nstderr:\n{}",
        stdout(&first),
        String::from_utf8_lossy(&first.stderr)
    );
    let first_json = json_of(&first);
    assert_eq!(first_json["status"], "blocked", "{first_json}");
    let stopped = first_json["plan"]["stopped"].as_str().unwrap_or("");
    assert!(
        stopped.contains("worktree integration conflict in step w2"),
        "{stopped}"
    );

    let journal_path = std::fs::read_dir(profile_state_dir(&dir).join("plans"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let plan_run: Value = serde_json::from_slice(&std::fs::read(&journal_path).unwrap()).unwrap();
    let run_id = plan_run["id"].as_str().expect("run id").to_string();

    let w2_paths_before: Vec<String> = std::fs::read_to_string(&w2_cwds)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(w2_paths_before.len(), 1);
    let preserved_w2 = w2_paths_before[0].clone();
    assert!(
        Path::new(&preserved_w2).is_dir(),
        "first attempt's conflicted w2 worktree must be preserved at {preserved_w2}"
    );

    // Attempt 2: switch w2 to disjoint edits and resume in a fresh process.
    std::fs::write(&resolved_flag, "1\n").unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let resumed = base(&dir)
        .env("PATH", &path)
        .args(["--json", "plan", "resume", &run_id])
        .output()
        .expect("morpheus --json plan resume");
    let resumed_stdout = stdout(&resumed);
    let resumed_stderr = String::from_utf8_lossy(&resumed.stderr);
    assert!(
        resumed.status.success(),
        "resumed attempt must succeed without worktree path collision\nstdout:\n{resumed_stdout}\nstderr:\n{resumed_stderr}"
    );
    assert!(
        !resumed_stdout.contains("worktree target path already exists")
            && !resumed_stderr.contains("worktree target path already exists"),
        "resumed attempt must not collide with preserved worktree"
    );
    let resumed_json = json_of(&resumed);
    assert_eq!(resumed_json["status"], "pass", "{resumed_json}");

    let w2_paths_after: Vec<String> = std::fs::read_to_string(&w2_cwds)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(w2_paths_after.len(), 2, "{w2_paths_after:?}");
    let resumed_w2 = &w2_paths_after[1];
    assert_ne!(
        resumed_w2, &preserved_w2,
        "resumed attempt must allocate a fresh worktree path"
    );
    assert!(
        Path::new(&preserved_w2).is_dir(),
        "prior preserved conflicted worktree must remain intact"
    );
    assert!(
        !Path::new(resumed_w2).exists(),
        "resumed temporary worktree should be cleaned up after integration"
    );

    assert_eq!(
        std::fs::read_to_string(dir.join("shared.txt")).unwrap(),
        "from w1\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("w1_only.txt")).unwrap(),
        "w1 extra\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("w2_only.txt")).unwrap(),
        "from w2 disjoint\n"
    );
    assert!(
        reviewer_ran.exists(),
        "reviewer should run after clean resume"
    );

    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(bin);
}

#[test]
fn handles_get_supports_selective_line_ranges_and_pattern_in_human_and_json() {
    use morpheus_runtime::MemoryStore;

    let dir = temp_dir("handles-get-selective");
    assert!(run(&dir, &["init"]).status.success());

    let state_dir = profile_state_dir(&dir);
    let memory = MemoryStore::open(&state_dir).unwrap();
    let body = (1..=10)
        .map(|n| {
            if n % 2 == 0 {
                format!("line-{n:02}: target-needle value={n}")
            } else {
                format!("line-{n:02}: regular entry value={n}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let text_receipt = memory.put_receipt(body.as_bytes()).unwrap();
    let png_receipt = memory
        .put_receipt(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRfake-png")
        .unwrap();

    // 1) Bare `handles get` preserves exact human and JSON output (no `slice` key).
    let bare_human = run(&dir, &["handles", "get", &text_receipt.handle]);
    assert!(bare_human.status.success(), "{}", stdout(&bare_human));
    assert_eq!(stdout(&bare_human), format!("{body}\n"));

    let bare_json = run_json(&dir, &["handles", "get", &text_receipt.handle]);
    assert!(bare_json.status.success(), "{}", stdout(&bare_json));
    let bare_val = json_of(&bare_json);
    assert_eq!(bare_val["text"], body);
    assert!(bare_val.get("slice").is_none());

    // 2) Selective line range in human and JSON modes.
    let range_human = run(
        &dir,
        &[
            "handles",
            "get",
            &text_receipt.handle,
            "--start-line",
            "3",
            "--end-line",
            "5",
        ],
    );
    assert!(range_human.status.success(), "{}", stdout(&range_human));
    let range_text = stdout(&range_human);
    assert!(range_text.contains("line-03: regular entry"));
    assert!(range_text.contains("line-04: target-needle"));
    assert!(range_text.contains("line-05: regular entry"));
    assert!(!range_text.contains("line-02:"));
    assert!(!range_text.contains("line-06:"));

    let range_json = run_json(
        &dir,
        &[
            "handles",
            "get",
            &text_receipt.handle,
            "--start-line",
            "3",
            "--end-line",
            "5",
        ],
    );
    assert!(range_json.status.success(), "{}", stdout(&range_json));
    let range_val = json_of(&range_json);
    assert_eq!(range_val["slice"]["total_lines"], 10);
    assert_eq!(range_val["slice"]["total_bytes"], body.len());
    assert_eq!(range_val["slice"]["returned_start_line"], 3);
    assert_eq!(range_val["slice"]["returned_end_line"], 5);
    assert_eq!(range_val["slice"]["returned_lines"], 3);
    assert_eq!(range_val["slice"]["truncated"], false);
    assert!(range_val["text"]
        .as_str()
        .unwrap()
        .contains("line-04: target-needle"));

    // 3) Selective substring pattern + --max-matches in human and JSON modes.
    let pat_human = run(
        &dir,
        &[
            "handles",
            "get",
            &text_receipt.handle,
            "--pattern",
            "target-needle",
            "--max-matches",
            "2",
        ],
    );
    assert!(pat_human.status.success(), "{}", stdout(&pat_human));
    let pat_text = stdout(&pat_human);
    assert!(pat_text.contains("2: line-02: target-needle"));
    assert!(pat_text.contains("4: line-04: target-needle"));
    assert!(!pat_text.contains("6: line-06: target-needle"));

    let pat_json = run_json(
        &dir,
        &[
            "handles",
            "get",
            &text_receipt.handle,
            "--pattern",
            "target-needle",
            "--max-matches",
            "2",
        ],
    );
    assert!(pat_json.status.success(), "{}", stdout(&pat_json));
    let pat_val = json_of(&pat_json);
    assert_eq!(pat_val["slice"]["pattern"], "target-needle");
    assert_eq!(pat_val["slice"]["matched_lines"], 5);
    assert_eq!(pat_val["slice"]["returned_lines"], 2);
    assert_eq!(pat_val["slice"]["max_matches"], 2);
    assert_eq!(pat_val["slice"]["truncated"], true);

    // 4) Invalid range, empty pattern, and image slicing all fail cleanly.
    let bad_start = run(
        &dir,
        &["handles", "get", &text_receipt.handle, "--start-line", "0"],
    );
    assert!(!bad_start.status.success());

    let bad_img = run(
        &dir,
        &[
            "handles",
            "get",
            &png_receipt.handle,
            "--start-line",
            "1",
            "--end-line",
            "2",
        ],
    );
    assert!(!bad_img.status.success());
    assert!(String::from_utf8_lossy(&bad_img.stderr).contains("binary image handle"));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn builtin_run_deduplicates_repeated_tool_outputs_recovers_slices_and_reports_context_efficiency() {
    use std::sync::Mutex;

    fn read_http_request(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(_) => break,
            }
            if let Some(end) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("content-length:")
                            .and_then(|value| value.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if buf.len() >= end + 4 + length {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn sse(events: &[Value]) -> String {
        let mut body = String::new();
        for event in events {
            body.push_str(&format!("data: {event}\n\n"));
        }
        body.push_str("data: [DONE]\n\n");
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    }

    let dir = temp_dir("builtin-ctx-efficiency");
    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());

    let file_body = (1..=20)
        .map(|n| format!("line-{n:02}: repeated-report-row-{n:02} data"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(file_body.len() >= morpheus_runtime::DEDUP_TOOL_OUTPUT_MIN_BYTES);
    assert!(file_body.len() < morpheus_runtime::RECEIPT_ELISION_THRESHOLD_BYTES);
    std::fs::write(dir.join("report.log"), &file_body).unwrap();
    let expected_handle = format!(
        "sha256:{}",
        morpheus_runtime::sha256_hex(file_body.as_bytes())
    );
    let server_handle = expected_handle.clone();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let server_stop = Arc::clone(&stop);
    let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let server_requests = Arc::clone(&requests);

    let server = std::thread::spawn(move || {
        let mut turn = 0usize;
        while !server_stop.load(Ordering::Relaxed) {
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(_) => break,
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let req = read_http_request(&mut stream);
            turn += 1;
            server_requests.lock().unwrap().push(req);
            let response = match turn {
                1 => sse(&[
                    json!({
                        "choices": [{
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_read_1",
                                    "function": {
                                        "name": "read",
                                        "arguments": "{\"path\":\"report.log\"}"
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }]
                    }),
                    json!({
                        "choices": [],
                        "usage": {
                            "prompt_tokens": 200,
                            "completion_tokens": 15,
                            "prompt_tokens_details": {"cached_tokens": 0}
                        }
                    }),
                ]),
                2 => sse(&[
                    json!({
                        "choices": [{
                            "delta": {
                                "tool_calls": [{
                                    "index": 0,
                                    "id": "call_read_2",
                                    "function": {
                                        "name": "read",
                                        "arguments": "{\"path\":\"report.log\"}"
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }]
                    }),
                    json!({
                        "choices": [],
                        "usage": {
                            "prompt_tokens": 600,
                            "completion_tokens": 15,
                            "prompt_tokens_details": {"cached_tokens": 180}
                        }
                    }),
                ]),
                3 => {
                    let args = json!({
                        "handle": server_handle,
                        "start_line": 14,
                        "end_line": 16
                    })
                    .to_string();
                    sse(&[
                        json!({
                            "choices": [{
                                "delta": {
                                    "tool_calls": [{
                                        "index": 0,
                                        "id": "call_slice_3",
                                        "function": {
                                            "name": "read_handle",
                                            "arguments": args
                                        }
                                    }]
                                },
                                "finish_reason": "tool_calls"
                            }]
                        }),
                        json!({
                            "choices": [],
                            "usage": {
                                "prompt_tokens": 700,
                                "completion_tokens": 20,
                                "prompt_tokens_details": {"cached_tokens": 520}
                            }
                        }),
                    ])
                }
                _ => sse(&[
                    json!({
                        "choices": [{
                            "delta": {"content": "dedup and selective read verified"},
                            "finish_reason": "stop"
                        }]
                    }),
                    json!({
                        "choices": [],
                        "usage": {
                            "prompt_tokens": 760,
                            "completion_tokens": 12,
                            "prompt_tokens_details": {"cached_tokens": 640}
                        }
                    }),
                ]),
            };
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });

    let base_url = format!("http://{addr}/v1");
    let output = base(&dir)
        .env("MORPHEUS_TRUST_WORKSPACE", "1")
        .env("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY", "1")
        .args([
            "--json",
            "run",
            "--role",
            "implementer",
            "--harness",
            "morpheus",
            "--provider",
            "custom",
            "--base-url",
            &base_url,
            "--model",
            "test-model",
            "--receipts",
            "handle",
            "read report.log twice then inspect lines 14-16",
        ])
        .output()
        .expect("morpheus --json run");

    stop.store(true, Ordering::Relaxed);
    let _ = server.join();

    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["status"], "ok", "{value}");
    assert_eq!(value["output"], "dedup and selective read verified");
    assert_eq!(value["turns"], 4);

    // Check context_efficiency JSON surface.
    let eff = &value["context_efficiency"];
    assert_eq!(eff["deduped_tool_outputs"], 1, "{eff}");
    assert!(
        eff["elided_bytes"].as_u64().unwrap() >= file_body.len() as u64,
        "{eff}"
    );
    assert_eq!(eff["cache_read_input_tokens"], 180 + 520 + 640, "{eff}");
    assert_eq!(eff["cache_creation_input_tokens"], 0, "{eff}");
    let decisions = eff["compaction_decisions"].as_array().unwrap();
    let dedup = decisions
        .iter()
        .find(|d| d["kind"] == "duplicate_tool_output")
        .expect("duplicate_tool_output decision must be recorded");
    assert_eq!(dedup["tool"], "read");
    assert_eq!(dedup["handle"], expected_handle);
    assert_eq!(dedup["original_bytes"], file_body.len() as u64);
    assert!(dedup["saved_tokens"].as_u64().unwrap() > 0);

    // Inspect captured HTTP wire bodies to verify on-the-wire dedup and selective recovery.
    let captured = requests.lock().unwrap();
    assert_eq!(captured.len(), 4, "expected 4 provider turns");
    let parse_body = |raw: &str| -> Value {
        let body = raw
            .split_once("\r\n\r\n")
            .map(|(_, b)| b)
            .expect("HTTP body");
        serde_json::from_str(body).expect("JSON request body")
    };
    let req3 = parse_body(&captured[2]);
    let req3_msgs = req3["messages"].as_array().unwrap();
    let c1_wire = req3_msgs
        .iter()
        .find(|m| m["tool_call_id"] == "call_read_1")
        .and_then(|m| m["content"].as_str())
        .expect("call_read_1 on turn 3");
    let c2_wire = req3_msgs
        .iter()
        .find(|m| m["tool_call_id"] == "call_read_2")
        .and_then(|m| m["content"].as_str())
        .expect("call_read_2 on turn 3");
    assert_eq!(
        c1_wire, file_body,
        "first tool output must remain intact on the wire"
    );
    assert!(
        c2_wire.contains("[duplicate tool output: identical to call_read_1")
            && c2_wire.contains(&expected_handle),
        "second tool output must be deduplicated on the wire: {c2_wire}"
    );

    let req4 = parse_body(&captured[3]);
    let req4_msgs = req4["messages"].as_array().unwrap();
    let c3_wire = req4_msgs
        .iter()
        .find(|m| m["tool_call_id"] == "call_slice_3")
        .and_then(|m| m["content"].as_str())
        .expect("call_slice_3 on turn 4");
    assert!(c3_wire.contains("line-14:"), "{c3_wire}");
    assert!(c3_wire.contains("line-15:"), "{c3_wire}");
    assert!(c3_wire.contains("line-16:"), "{c3_wire}");
    assert!(!c3_wire.contains("line-13:"), "{c3_wire}");
    assert!(!c3_wire.contains("line-17:"), "{c3_wire}");

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn claude_reviewer_receives_json_schema_and_extracts_structured_output() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("claude-reviewer-structured-output");
    let init = run(&dir, &["init"]);
    assert!(init.status.success(), "{}", stdout(&init));

    let bin = temp_dir("fake-claude-structured-reviewer");
    let captured_schema = bin.join("captured-schema.json");
    let script = bin.join("claude");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             schema=\"\"\n\
             while [ $# -gt 0 ]; do\n\
               if [ \"$1\" = \"--json-schema\" ]; then\n\
                 shift\n\
                 schema=\"$1\"\n\
               fi\n\
               shift\n\
             done\n\
             if [ -z \"$schema\" ]; then\n\
               echo 'missing --json-schema' >&2\n\
               exit 2\n\
             fi\n\
             printf '%s' \"$schema\" > '{schema_out}'\n\
             printf '%s\\n' '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\"}}'\n\
             printf '%s\\n' '{{\"type\":\"stream_event\",\"event\":{{\"type\":\"content_block_delta\",\"delta\":{{\"type\":\"text_delta\",\"text\":\"Inspecting the diff carefully.\"}}}}}}'\n\
             printf '%s\\n' '{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"Inspecting the diff carefully.\"}}]}}}}'\n\
             printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"\",\"structured_output\":{{\"verdict\":\"PASS\",\"findings\":[]}}}}'\n",
            schema_out = captured_schema.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = base(&dir)
        .env("PATH", &path)
        .arg("--json")
        .args([
            "run",
            "--role",
            "reviewer",
            "--harness",
            "claude",
            "review the change",
        ])
        .output()
        .expect("spawn morpheus");

    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["status"], "ok", "{value}");
    assert_eq!(value["barricade"]["enforced"], true, "{value}");
    assert_eq!(value["barricade"]["accepted"], true, "{value}");
    let verdict: Value =
        serde_json::from_str(value["output"].as_str().unwrap()).expect("canonical JSON output");
    assert_eq!(
        verdict,
        serde_json::json!({"verdict": "PASS", "findings": []})
    );

    let sent_schema: Value =
        serde_json::from_str(&std::fs::read_to_string(&captured_schema).unwrap())
            .expect("valid JSON schema passed to claude");
    assert_eq!(sent_schema, morpheus_runtime::reviewer_verdict_schema());

    let _ = std::fs::remove_dir_all(&bin);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn claude_orchestrator_plan_repair_uses_native_json_schema_and_structured_output() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("claude-plan-repair-structured-output");
    let init = run(&dir, &["init"]);
    assert!(init.status.success(), "{}", stdout(&init));
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"claude\", model = \"claude-opus\" }\n\
         reviewer = { harness = \"claude\", model = \"claude-opus\" }\n",
    )
    .unwrap();

    let bin = temp_dir("fake-claude-plan-repair");
    let calls_file = bin.join("orch-calls");
    let repair_schema_file = bin.join("repair-schema.json");
    let reviewer_schema_file = bin.join("reviewer-schema.json");
    let script = bin.join("claude");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             all_args=\"$*\"\n\
             schema=\"\"\n\
             while [ $# -gt 0 ]; do\n\
               if [ \"$1\" = \"--json-schema\" ]; then\n\
                 shift\n\
                 schema=\"$1\"\n\
               fi\n\
               shift\n\
             done\n\
             case \"$all_args\" in\n\
               *\"[MORPHEUS IMPLEMENTER]\"*)\n\
                 printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"IMPLEMENTED-OK\"}}'\n\
                 exit 0\n\
                 ;;\n\
               *\"[MORPHEUS REVIEWER]\"*)\n\
                 if [ -z \"$schema\" ]; then echo 'reviewer missing --json-schema' >&2; exit 2; fi\n\
                 printf '%s' \"$schema\" > '{reviewer_schema}'\n\
                 printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"\",\"structured_output\":{{\"verdict\":\"PASS\",\"findings\":[]}}}}'\n\
                 exit 0\n\
                 ;;\n\
             esac\n\
             n=$(cat '{calls}' 2>/dev/null || echo 0)\n\
             n=$((n+1))\n\
             echo \"$n\" > '{calls}'\n\
             if [ \"$n\" -eq 1 ]; then\n\
               if [ -n \"$schema\" ]; then echo 'initial orchestrator turn must stay unconstrained' >&2; exit 3; fi\n\
               printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"Here is the plan I propose:\\n{{\\\"goal\\\":\\\"ship native schema\\\",\\\"steps\\\":[{{\\\"id\\\":\\\"s1\\\",\\\"role\\\":\\\"implementer\\\",\\\"task\\\":\\\"do it\\\"}}]}}\"}}'\n\
             elif [ \"$n\" -eq 2 ]; then\n\
               if [ -z \"$schema\" ]; then echo 'plan repair turn missing --json-schema' >&2; exit 4; fi\n\
               printf '%s' \"$schema\" > '{repair_schema}'\n\
               printf '%s\\n' '{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"Formatting the repaired plan now.\"}}]}}}}'\n\
               printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"\",\"structured_output\":{{\"goal\":\"ship native schema\",\"steps\":[{{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"do it\"}},{{\"id\":\"s2\",\"role\":\"reviewer\",\"task\":\"check it\",\"depends_on\":[\"s1\"]}}],\"max_rounds\":1}}}}'\n\
             else\n\
               if [ -n \"$schema\" ]; then echo 'synthesis turn must stay unconstrained' >&2; exit 5; fi\n\
               printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"Synthesis: PASS.\"}}'\n\
             fi\n",
            calls = calls_file.display(),
            repair_schema = repair_schema_file.display(),
            reviewer_schema = reviewer_schema_file.display(),
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = base(&dir)
        .env("PATH", &path)
        .arg("--json")
        .args([
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "claude",
            "ship the feature",
        ])
        .output()
        .expect("spawn morpheus");

    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["ok"], true, "{value}");
    assert_eq!(value["status"], "pass", "{value}");
    assert_eq!(value["plan"]["status"], "pass", "{value}");
    assert_eq!(value["plan"]["repairs"], 1, "{value}");
    assert_eq!(value["plan"]["verdict"], "PASS", "{value}");
    assert_eq!(value["synthesis"], "Synthesis: PASS.", "{value}");

    let repair_schema: Value =
        serde_json::from_str(&std::fs::read_to_string(&repair_schema_file).unwrap())
            .expect("valid plan schema passed to repair turn");
    assert_eq!(repair_schema, morpheus_runtime::plan_tool_schema());

    let reviewer_schema: Value =
        serde_json::from_str(&std::fs::read_to_string(&reviewer_schema_file).unwrap())
            .expect("valid verdict schema passed to reviewer step");
    assert_eq!(reviewer_schema, morpheus_runtime::reviewer_verdict_schema());

    let _ = std::fs::remove_dir_all(&bin);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn codex_reviewer_receives_output_schema_file_and_cleans_it_up() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("codex-reviewer-output-schema");
    let init = run(&dir, &["init"]);
    assert!(init.status.success(), "{}", stdout(&init));

    let bin = temp_dir("fake-codex-structured-reviewer");
    let captured_path = bin.join("captured-path.txt");
    let captured_schema = bin.join("captured-schema.json");
    let script = bin.join("codex");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             schema_path=\"\"\n\
             while [ $# -gt 0 ]; do\n\
               if [ \"$1\" = \"--output-schema\" ]; then\n\
                 shift\n\
                 schema_path=\"$1\"\n\
               fi\n\
               shift\n\
             done\n\
             if [ -z \"$schema_path\" ]; then\n\
               echo 'missing --output-schema' >&2\n\
               exit 2\n\
             fi\n\
             if [ ! -f \"$schema_path\" ]; then\n\
               echo \"schema file does not exist: $schema_path\" >&2\n\
               exit 3\n\
             fi\n\
             printf '%s' \"$schema_path\" > '{path_out}'\n\
             cp \"$schema_path\" '{schema_out}'\n\
             printf '%s\\n' '{{\"type\":\"turn.started\"}}'\n\
             printf '%s\\n' '{{\"type\":\"item.completed\",\"item\":{{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"{{\\\"verdict\\\":\\\"PASS\\\",\\\"findings\\\":[]}}\"}}}}'\n\
             printf '%s\\n' '{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":10,\"output_tokens\":5}}}}'\n",
            path_out = captured_path.display(),
            schema_out = captured_schema.display(),
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = base(&dir)
        .env("PATH", &path)
        .arg("--json")
        .args([
            "run",
            "--role",
            "reviewer",
            "--harness",
            "codex",
            "--relax-unenforced-axes",
            "review the change",
        ])
        .output()
        .expect("spawn morpheus");

    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["status"], "ok", "{value}");
    assert_eq!(value["barricade"]["enforced"], true, "{value}");
    assert_eq!(value["barricade"]["accepted"], true, "{value}");
    let verdict: Value =
        serde_json::from_str(value["output"].as_str().unwrap()).expect("canonical JSON output");
    assert_eq!(
        verdict,
        serde_json::json!({"verdict": "PASS", "findings": []})
    );

    let sent_schema: Value =
        serde_json::from_str(&std::fs::read_to_string(&captured_schema).unwrap())
            .expect("valid JSON schema written for codex");
    assert_eq!(sent_schema, morpheus_runtime::reviewer_verdict_schema());

    let temp_schema_path = PathBuf::from(std::fs::read_to_string(&captured_path).unwrap());
    assert!(
        !temp_schema_path.exists(),
        "codex temp schema file was not cleaned up after exit: {}",
        temp_schema_path.display()
    );

    let _ = std::fs::remove_dir_all(&bin);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn claude_reviewer_refuses_error_max_structured_output_retries_with_pass_payload() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("claude-reviewer-error-max-retries");
    let init = run(&dir, &["init"]);
    assert!(init.status.success(), "{}", stdout(&init));

    let bin = temp_dir("fake-claude-reviewer-error-retries");
    let script = bin.join("claude");
    std::fs::write(
        &script,
        "#!/bin/sh\n\
         printf '%s\\n' '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s1\"}'\n\
         printf '%s\\n' '{\"type\":\"result\",\"subtype\":\"error_max_structured_output_retries\",\"result\":\"max retries exceeded\",\"structured_output\":{\"verdict\":\"PASS\",\"findings\":[]}}'\n",
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = base(&dir)
        .env("PATH", &path)
        .arg("--json")
        .args(["run", "--role", "reviewer", "--harness", "claude", "review"])
        .output()
        .expect("spawn morpheus");

    assert!(
        !output.status.success(),
        "reviewer must refuse failed envelope even with PASS-shaped structured_output.\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["status"], "refused", "{value}");
    assert_eq!(value["ok"], false, "{value}");
    assert_eq!(value["reason"], "malformed_barricade_artifact", "{value}");
    assert_ne!(value["barricade"]["accepted"], true, "{value}");

    let _ = std::fs::remove_dir_all(&bin);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn claude_orchestrator_does_not_execute_plan_from_error_result_envelope() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("claude-orchestrator-error-plan-envelope");
    let init = run(&dir, &["init"]);
    assert!(init.status.success(), "{}", stdout(&init));
    std::fs::create_dir_all(dir.join(".morpheus")).unwrap();
    std::fs::write(
        dir.join(".morpheus").join("team.toml"),
        "implementer = { harness = \"claude\", model = \"claude-opus\" }\n\
         reviewer = { harness = \"claude\", model = \"claude-opus\" }\n",
    )
    .unwrap();

    let bin = temp_dir("fake-claude-orchestrator-error-plan");
    let calls_file = bin.join("calls");
    let child_marker = bin.join("child-invoked");
    let script = bin.join("claude");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             all_args=\"$*\"\n\
             n=$(cat '{calls}' 2>/dev/null || echo 0)\n\
             n=$((n+1))\n\
             echo \"$n\" > '{calls}'\n\
             case \"$all_args\" in\n\
               *\"[MORPHEUS IMPLEMENTER]\"*|*\"[MORPHEUS REVIEWER]\"*)\n\
                 echo 'child-dispatched' > '{child_marker}'\n\
                 printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"SHOULD-NOT-RUN\"}}'\n\
                 exit 0\n\
                 ;;\n\
             esac\n\
             printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"error_during_execution\",\"is_error\":true,\"result\":\"API Error: structured output failed\",\"structured_output\":{{\"goal\":\"ship it\",\"steps\":[{{\"id\":\"s1\",\"role\":\"implementer\",\"task\":\"do unauthorized work\"}}],\"max_rounds\":1}}}}'\n",
            calls = calls_file.display(),
            child_marker = child_marker.display(),
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = base(&dir)
        .env("PATH", &path)
        .arg("--json")
        .args([
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "claude",
            "ship it",
        ])
        .output()
        .expect("spawn morpheus");

    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !child_marker.exists(),
        "orchestrator must not execute plan steps from an is_error: true envelope"
    );
    assert_eq!(
        std::fs::read_to_string(&calls_file).unwrap().trim(),
        "1",
        "orchestrator must not trigger plan execution or repair from an error envelope"
    );
    let value = json_of(&output);
    assert_eq!(value["mode"], "native_cli_output", "{value}");
    assert!(value["plan"].is_null(), "{value}");
    assert_eq!(
        value["output"], "API Error: structured output failed",
        "{value}"
    );

    let _ = std::fs::remove_dir_all(&bin);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn quiet_alive_delegated_child_emits_waiting_in_agents_watch_while_crashed_child_fails() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("quiet-watchdog-cli");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let mode_file = dir.join("child-mode");
    std::fs::write(&mode_file, "quiet-ok").unwrap();

    let script = bin.join("claude");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             mode=$(cat '{mode}')\n\
             case \"$*\" in\n\
               *\"[MORPHEUS IMPLEMENTER]\"*)\n\
                 if [ \"$mode\" = \"crash\" ]; then\n\
                   exit 42\n\
                 fi\n\
                 sleep 0.25\n\
                 printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"quiet worker completed cleanly\"}}'\n\
                 exit 0\n\
                 ;;\n\
               *\"[MORPHEUS REVIEWER]\"*)\n\
                 printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"\",\"structured_output\":{{\"verdict\":\"PASS\",\"findings\":[]}}}}'\n\
                 exit 0\n\
                 ;;\n\
               *\"Team step results:\"*)\n\
                 printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"All done.\"}}'\n\
                 exit 0\n\
                 ;;\n\
               *)\n\
                 cat <<'EOF'\n\
{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"```morpheus-plan\\n{{\\\"goal\\\":\\\"check quiet watchdog\\\",\\\"steps\\\":[{{\\\"id\\\":\\\"s1\\\",\\\"role\\\":\\\"implementer\\\",\\\"task\\\":\\\"work silently\\\"}},{{\\\"id\\\":\\\"r1\\\",\\\"role\\\":\\\"reviewer\\\",\\\"task\\\":\\\"verify\\\",\\\"depends_on\\\":[\\\"s1\\\"]}}],\\\"max_rounds\\\":1}}\\n```\"}}\n\
EOF\n\
                 exit 0\n\
                 ;;\n\
             esac\n",
            mode = mode_file.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    assert!(base(&dir)
        .env("PATH", &path)
        .args(["init"])
        .status()
        .expect("init")
        .success());
    assert!(run(&dir, &["trust"]).status.success());

    // 1) Quiet alive child exceeds MORPHEUS_QUIET_WATCHDOG_MS=60 -> emits Waiting, never killed, completes cleanly.
    let output = base(&dir)
        .env("PATH", &path)
        .env("MORPHEUS_QUIET_WATCHDOG_MS", "60")
        .env("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY", "1")
        .arg("--json")
        .args([
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "claude",
            "run quiet worker",
        ])
        .output()
        .expect("spawn orchestrator");
    assert!(
        output.status.success(),
        "quiet child plan must succeed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["plan"]["status"], "pass", "{value}");

    let list_out = base(&dir)
        .arg("--json")
        .args(["agents", "list"])
        .output()
        .expect("agents list");
    assert!(list_out.status.success());
    let agents_json = json_of(&list_out);
    let impl_agent = agents_json["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|a| a["task_id"] == "s1")
        .expect("implementer agent s1 recorded");
    assert_eq!(impl_agent["status"], "completed", "{impl_agent}");
    let agent_id = impl_agent["id"].as_str().expect("agent id");

    let watch_out = base(&dir)
        .args(["agents", "watch", agent_id, "--jsonl", "--no-follow"])
        .output()
        .expect("agents watch");
    assert!(watch_out.status.success());
    let events: Vec<Value> = stdout(&watch_out)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("event json"))
        .collect();
    let waiting_events: Vec<&Value> = events
        .iter()
        .filter(|ev| ev["kind"]["type"] == "waiting")
        .collect();
    assert!(
        !waiting_events.is_empty(),
        "expected AgentEventKind::Waiting in agents watch JSONL, got: {events:#?}"
    );
    assert!(
        waiting_events[0]["kind"]["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("still alive"),
        "{:?}",
        waiting_events[0]
    );
    assert!(
        events.iter().any(|ev| ev["kind"]["type"] == "completed"),
        "expected Completed event after Waiting, got: {events:#?}"
    );

    // 2) Crashed child reports `failed` (not stuck or falsely completed).
    std::fs::write(&mode_file, "crash").unwrap();
    let crash_out = base(&dir)
        .env("PATH", &path)
        .env("MORPHEUS_QUIET_WATCHDOG_MS", "60")
        .env("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY", "1")
        .arg("--json")
        .args([
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "claude",
            "run crashing worker",
        ])
        .output()
        .expect("spawn crashing orchestrator");
    let crash_json = json_of(&crash_out);
    assert_eq!(crash_json["plan"]["status"], "failed", "{crash_json}");
    let list_after = base(&dir)
        .arg("--json")
        .args(["agents", "list"])
        .output()
        .expect("agents list after crash");
    let agents_after = json_of(&list_after);
    let crashed = agents_after["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|a| a["task_id"] == "s1" && a["status"] == "failed")
        .expect("crashed child recorded as failed");
    assert_eq!(crashed["status"], "failed");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn slow_hanging_harnesses_and_dense_home_do_not_stall_cold_start_dry_run() {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    let dir = temp_dir("ki2-cold-start");
    assert!(run(&dir, &["init"]).status.success());

    // Place slow/hanging fake harnesses on PATH that record any invocation.
    let bin = dir.join("slow-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let invoked = dir.join("slow-binary-invoked");
    for name in ["opencode", "agy", "reasonix"] {
        let script = bin.join(name);
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho '{name}' >> '{}'\nsleep 30\n",
                invoked.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
    }

    // Build a dense ambient HOME with hundreds of skills, plugins, harnesses,
    // MCP plugin trees, and symlinks, plus a configured `~/.reasonix/config.toml`.
    let dense_home = dir.join("dense-home");
    let skills_root = dense_home.join(".claude/skills");
    let plugins_root = dense_home.join(".config/morpheus/plugins");
    let harnesses_root = dense_home.join(".config/morpheus/harnesses");
    let mcp_plugins_root = dense_home.join(".gemini/config/plugins");
    let reasonix_dir = dense_home.join(".reasonix");
    for p in [
        &skills_root,
        &plugins_root,
        &harnesses_root,
        &mcp_plugins_root,
        &reasonix_dir,
    ] {
        std::fs::create_dir_all(p).unwrap();
    }
    std::fs::write(
        reasonix_dir.join("config.toml"),
        "default_model = \"deepseek/deepseek-chat\"\n\n[[providers]]\nname = \"deepseek\"\nmodels = [\"deepseek-chat\"]\n",
    )
    .unwrap();
    for i in 0..320 {
        let sdir = skills_root.join(format!("skill-{i:04}"));
        std::fs::create_dir_all(&sdir).unwrap();
        std::fs::write(
            sdir.join("SKILL.md"),
            format!("---\nname: s-{i}\n---\nbody\n"),
        )
        .unwrap();
    }
    for i in 0..180 {
        std::fs::write(
            plugins_root.join(format!("p-{i:04}.toml")),
            format!("name = \"p_{i}\"\nkind = \"filter\"\ncommand = \"cat\"\n"),
        )
        .unwrap();
        std::fs::write(
            harnesses_root.join(format!("h-{i:04}.toml")),
            format!("name = \"custom-{i}\"\nprogram = \"echo\"\nmodels = [\"m\"]\n"),
        )
        .unwrap();
        let mdir = mcp_plugins_root.join(format!("ext-{i:04}"));
        std::fs::create_dir_all(&mdir).unwrap();
    }
    #[cfg(unix)]
    {
        let _ = std::os::unix::fs::symlink(&dense_home, skills_root.join("loop-link"));
        let _ = std::os::unix::fs::symlink(&dense_home, mcp_plugins_root.join("loop-link"));
    }

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let started = Instant::now();
    for args in [
        vec![
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "opencode",
            "--dry-run",
            "hi",
        ],
        vec![
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "agy",
            "--dry-run",
            "hi",
        ],
        vec![
            "run",
            "--role",
            "free",
            "--harness",
            "reasonix",
            "--dry-run",
            "hi",
        ],
        vec![
            "run",
            "--role",
            "implementer",
            "--harness",
            "morpheus",
            "--provider",
            "openai",
            "--base-url",
            "http://127.0.0.1:1/v1",
            "--model",
            "gpt-5.6-luna",
            "--dry-run",
            "hi",
        ],
    ] {
        let out = base(&dir)
            .env("HOME", &dense_home)
            .env("XDG_CONFIG_HOME", dense_home.join(".config"))
            .env("PATH", &path)
            .env_remove("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY")
            .arg("--json")
            .args(&args)
            .output()
            .expect("spawn morpheus dry-run");
        assert!(
            out.status.success(),
            "dry-run {args:?} failed:\nstdout:\n{}\nstderr:\n{}",
            stdout(&out),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let elapsed = started.elapsed();
    assert!(
        !invoked.exists(),
        "cold-start dry-run must never invoke slow live-discovery binaries: {:?}",
        std::fs::read_to_string(&invoked)
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "4 cold-start dry-runs under dense HOME took {elapsed:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn claude_native_subagent_events_appear_in_agents_list_inspect_and_watch() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("ki6-native-subagents");
    assert!(run(&dir, &["init"]).status.success());

    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let script = bin.join("claude");
    std::fs::write(
        &script,
        r#"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","session_id":"sid-sub-1"}'
printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_sub_01","name":"Task","input":{"subagent_type":"Explore","description":"Scan auth module","prompt":"Inspect auth.rs for edge cases"}}]}}'
printf '%s\n' '{"type":"assistant","parent_tool_use_id":"toolu_sub_01","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_inner_1","name":"Read","input":{"file_path":"src/auth.rs"}},{"type":"text","text":"Checking token validation"}]}}'
printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_sub_01","is_error":false,"content":[{"type":"text","text":"Auth module looks clean"}]}]}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"Parent completed after native sub-agent review."}'
exit 0
"#,
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = base(&dir)
        .env("PATH", &path)
        .env("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY", "1")
        .arg("--json")
        .args([
            "run",
            "--tab",
            "parent-tab",
            "--role",
            "implementer",
            "--harness",
            "claude",
            "--relax-unenforced-axes",
            "run task with native subagent",
        ])
        .output()
        .expect("spawn morpheus run");
    assert!(
        output.status.success(),
        "run failed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );

    // 1. `agents list --json` must surface the native sub-agent child.
    let list_out = base(&dir)
        .arg("--json")
        .args(["agents", "list"])
        .output()
        .expect("agents list");
    assert!(list_out.status.success());
    let list_json = json_of(&list_out);
    let child = list_json["agents"]
        .as_array()
        .expect("agents array")
        .iter()
        .find(|a| {
            a["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("parent-tab__sub_"))
        })
        .unwrap_or_else(|| panic!("expected native subagent in agents list, got: {list_json}"));
    let child_id = child["id"].as_str().expect("child id");
    assert_eq!(child["role"], "Explore");
    assert_eq!(child["harness"], "claude");
    assert_eq!(child["status"], "completed");

    // 2. `agents inspect --json` must expose task and output details.
    let inspect_out = base(&dir)
        .arg("--json")
        .args(["agents", "inspect", child_id])
        .output()
        .expect("agents inspect");
    assert!(inspect_out.status.success());
    let inspect_json = json_of(&inspect_out);
    assert_eq!(inspect_json["agent"]["id"], child_id);
    assert_eq!(inspect_json["agent"]["status"], "completed");
    assert!(inspect_json["agent"]["task"]
        .as_str()
        .unwrap_or_default()
        .contains("Scan auth module"));
    assert_eq!(inspect_json["agent"]["output"], "Auth module looks clean");

    // 3. `agents watch --jsonl --no-follow` must emit typed child lifecycle events.
    let watch_out = base(&dir)
        .args(["agents", "watch", child_id, "--jsonl", "--no-follow"])
        .output()
        .expect("agents watch");
    assert!(watch_out.status.success());
    let events: Vec<Value> = stdout(&watch_out)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("valid event json"))
        .collect();
    let types: Vec<&str> = events
        .iter()
        .filter_map(|ev| ev["kind"]["type"].as_str())
        .collect();
    assert_eq!(
        types,
        vec!["spawned", "tool_started", "assistant_delta", "completed"],
        "unexpected child event stream: {events:#?}"
    );
    for (idx, ev) in events.iter().enumerate() {
        assert_eq!(ev["sequence"].as_u64(), Some((idx + 1) as u64));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn native_cli_interrupt_resume_steering_records_receipts_and_rejects_without_session_id() {
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir("ki4-steer-cli");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let mode_file = dir.join("steer-mode");
    let ready_file = dir.join("worker-ready");
    let resume_log = dir.join("resume-argv.log");
    let release_file = dir.join("release-nosid");
    std::fs::write(&mode_file, "with-sid").unwrap();

    let script = bin.join("claude");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             mode=$(cat '{mode}')\n\
             case \"$*\" in\n\
               *\"--resume\"*)\n\
                 printf '%s\\n' \"$*\" >> '{rlog}'\n\
                 printf '%s\\n' '{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"resumed after redirect\"}}]}}}}'\n\
                 printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"redirected work done\"}}'\n\
                 exit 0\n\
                 ;;\n\
               *\"[MORPHEUS IMPLEMENTER]\"*)\n\
                 if [ \"$mode\" = \"with-sid\" ]; then\n\
                   printf '%s\\n' '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sid-steer-42\"}}'\n\
                   printf 'ready\\n' > '{ready}'\n\
                   sleep 30\n\
                   exit 0\n\
                 else\n\
                   printf 'ready-nosid\\n' > '{ready}'\n\
                   i=0\n\
                   while [ ! -f '{release}' ] && [ $i -lt 200 ]; do\n\
                     sleep 0.05\n\
                     i=$((i + 1))\n\
                   done\n\
                   printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"finished without sid\"}}'\n\
                   exit 0\n\
                 fi\n\
                 ;;\n\
               *\"[MORPHEUS REVIEWER]\"*)\n\
                 printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"\",\"structured_output\":{{\"verdict\":\"PASS\",\"findings\":[]}}}}'\n\
                 exit 0\n\
                 ;;\n\
               *\"Team step results:\"*)\n\
                 printf '%s\\n' '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"All done.\"}}'\n\
                 exit 0\n\
                 ;;\n\
               *)\n\
                 cat <<'EOF'\n\
{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"```morpheus-plan\\n{{\\\"goal\\\":\\\"test steering\\\",\\\"steps\\\":[{{\\\"id\\\":\\\"s1\\\",\\\"role\\\":\\\"implementer\\\",\\\"task\\\":\\\"work\\\"}},{{\\\"id\\\":\\\"r1\\\",\\\"role\\\":\\\"reviewer\\\",\\\"task\\\":\\\"check\\\",\\\"depends_on\\\":[\\\"s1\\\"]}}],\\\"max_rounds\\\":1}}\\n```\"}}\n\
EOF\n\
                 exit 0\n\
                 ;;\n\
             esac\n",
            mode = mode_file.display(),
            ready = ready_file.display(),
            rlog = resume_log.display(),
            release = release_file.display(),
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    assert!(base(&dir)
        .env("PATH", &path)
        .args(["init"])
        .status()
        .expect("init")
        .success());
    assert!(run(&dir, &["trust"]).status.success());

    // 1. Positive path: fake claude emits session_id, pauses, receives steer ->
    //    mode=interrupt_resume, state=queued, gets interrupted and resumed with
    //    `--resume sid-steer-42` + `redirect`, and records queued -> delivered -> applied.
    let child = base(&dir)
        .env("PATH", &path)
        .env("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY", "1")
        .arg("--json")
        .args([
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "claude",
            "run steerable worker",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn orchestrator");

    // Wait for fake claude to emit session_id and for Morpheus to record native_session.json.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let mut target_id = None;
    let mut steer_json = Value::Null;
    while std::time::Instant::now() < deadline {
        if ready_file.exists() {
            let list_out = base(&dir)
                .arg("--json")
                .args(["agents", "list"])
                .output()
                .expect("agents list");
            if list_out.status.success() {
                let list_json = json_of(&list_out);
                if let Some(agent_id) = list_json["agents"]
                    .as_array()
                    .and_then(|arr| {
                        arr.iter()
                            .find(|a| a["task_id"] == "s1" && a["status"] == "running")
                    })
                    .and_then(|a| a["id"].as_str())
                    .map(str::to_string)
                {
                    // Wait until native_session.json is persisted so steer sees interrupt_resume.
                    let native_sess_path = profile_state_dir(&dir)
                        .join("agents")
                        .join(&agent_id)
                        .join("native_session.json");
                    if native_sess_path.exists() {
                        let steer_out = base(&dir)
                            .arg("--json")
                            .args(["agents", "steer", &agent_id, "redirect"])
                            .output()
                            .expect("agents steer");
                        assert!(
                            steer_out.status.success(),
                            "interrupt_resume steer must succeed:\nstdout:\n{}\nstderr:\n{}",
                            stdout(&steer_out),
                            String::from_utf8_lossy(&steer_out.stderr)
                        );
                        steer_json = json_of(&steer_out);
                        target_id = Some(agent_id);
                        break;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(40));
    }

    let agent_id = target_id.expect("timed out waiting for running steerable claude worker");
    assert_eq!(steer_json["version"], "morpheus-agent-steer/v1");
    assert_eq!(steer_json["status"], "ok");
    assert_eq!(steer_json["mode"], "interrupt_resume");
    assert_eq!(steer_json["state"], "queued");

    let output = child.wait_with_output().expect("wait orchestrator");
    assert!(
        output.status.success(),
        "orchestrator plan after steer failed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let plan_json = json_of(&output);
    assert_eq!(plan_json["plan"]["status"], "pass", "{plan_json}");

    let resumed_argv = std::fs::read_to_string(&resume_log).expect("resume argv log");
    assert!(
        resumed_argv.contains("--resume sid-steer-42"),
        "expected --resume sid-steer-42 in resumed argv: {resumed_argv}"
    );
    assert!(
        resumed_argv.contains("redirect"),
        "expected redirect instruction in resumed argv: {resumed_argv}"
    );

    let watch_out = base(&dir)
        .args(["agents", "watch", &agent_id, "--jsonl", "--no-follow"])
        .output()
        .expect("agents watch");
    assert!(watch_out.status.success());
    let events: Vec<Value> = stdout(&watch_out)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("event json"))
        .collect();
    let steer_states: Vec<&str> = events
        .iter()
        .filter(|ev| ev["kind"]["type"] == "steering_updated")
        .filter_map(|ev| ev["kind"]["state"].as_str())
        .collect();
    assert_eq!(
        steer_states,
        vec!["queued", "delivered", "applied"],
        "expected queued -> delivered -> applied receipt sequence, got: {events:#?}"
    );
    assert!(
        events.iter().any(|ev| ev["kind"]["type"] == "completed"),
        "expected Completed after resumed turn: {events:#?}"
    );

    // 2. Negative path: external claude agent WITHOUT a recorded session_id must
    //    still report mode=unsupported, state=unsupported, and non-zero exit.
    let _ = std::fs::remove_file(&ready_file);
    let _ = std::fs::remove_file(&release_file);
    std::fs::write(&mode_file, "no-sid").unwrap();

    let child2 = base(&dir)
        .env("PATH", &path)
        .env("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY", "1")
        .arg("--json")
        .args([
            "run",
            "--role",
            "orchestrator",
            "--harness",
            "claude",
            "run non-session worker",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn second orchestrator");

    let deadline2 = std::time::Instant::now() + Duration::from_secs(15);
    let mut nosid_steer = None;
    while std::time::Instant::now() < deadline2 {
        if ready_file.exists() {
            let list_out = base(&dir)
                .arg("--json")
                .args(["agents", "list"])
                .output()
                .expect("agents list");
            if list_out.status.success() {
                let list_json = json_of(&list_out);
                if let Some(running_id) = list_json["agents"]
                    .as_array()
                    .and_then(|arr| {
                        arr.iter()
                            .find(|a| a["task_id"] == "s1" && a["status"] == "running")
                    })
                    .and_then(|a| a["id"].as_str())
                    .map(str::to_string)
                {
                    let steer_out = base(&dir)
                        .arg("--json")
                        .args(["agents", "steer", &running_id, "redirect"])
                        .output()
                        .expect("agents steer no-sid");
                    assert!(
                        !steer_out.status.success(),
                        "steering external agent without session_id must exit non-zero"
                    );
                    nosid_steer = Some(json_of(&steer_out));
                    std::fs::write(&release_file, "go").unwrap();
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    let nosid_json = nosid_steer.expect("timed out waiting for non-session worker");
    assert_eq!(nosid_json["status"], "unsupported");
    assert_eq!(nosid_json["mode"], "unsupported");
    assert_eq!(nosid_json["state"], "unsupported");

    let output2 = child2.wait_with_output().expect("wait second orchestrator");
    assert!(
        output2.status.success(),
        "second orchestrator failed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&output2),
        String::from_utf8_lossy(&output2.stderr)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
fn run_self_dispatch_mutation_test(label: &str, mutate_binary_script: &str) {
    use morpheus_runtime::{
        DispatchConfig, DispatchTarget, PlanJournal, PlanRun, PlanRunStatus, TeamPlan,
    };
    use std::os::unix::fs::PermissionsExt;

    let dir = temp_dir(label);
    let copied_bin_dir = temp_dir(&format!("{label}-bin"));
    let harness_dir = temp_dir(&format!("{label}-harness"));

    assert!(run(&dir, &["init"]).status.success());
    assert!(run(&dir, &["trust"]).status.success());

    let copied_morpheus = copied_bin_dir.join("morpheus");
    std::fs::copy(env!("CARGO_BIN_EXE_morpheus"), &copied_morpheus).unwrap();
    let mut perms = std::fs::metadata(&copied_morpheus).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&copied_morpheus, perms).unwrap();

    let profile = profile_state_dir(&dir);
    let plan: TeamPlan = serde_json::from_value(json!({
        "goal": "self-dispatch after binary mutation",
        "steps": [
            {"role": "implementer", "id": "s1", "task": "mutate parent binary"},
            {"role": "reviewer", "id": "s2", "task": "verify post-mutation dispatch", "depends_on": ["s1"]}
        ]
    }))
    .unwrap();
    let config = DispatchConfig {
        tab: "main".into(),
        implementer: Some(DispatchTarget {
            harness: "codex".into(),
            model: "o4-mini".into(),
            provider: None,
            base_url: None,
            api_key_env: None,
        }),
        reviewer: Some(DispatchTarget {
            harness: "claude".into(),
            model: "claude-opus".into(),
            provider: None,
            base_url: None,
            api_key_env: None,
        }),
        ..DispatchConfig::default()
    };
    let mut plan_run = PlanRun::new(&dir, "main", &plan, "self-dispatch survival", &config);
    plan_run.status = PlanRunStatus::Interrupted;
    let run_id = plan_run.id.clone();
    let _journal = PlanJournal::create(&profile, plan_run).unwrap();

    // Step 1 (codex) mutates the parent morpheus binary on disk before exiting 0,
    // so step 2 (claude) is dispatched by the already-running parent after its
    // executable inode has been replaced or unlinked.
    let codex_script = format!(
        "#!/bin/sh\nset -e\nBIN='{}'\n{mutate_binary_script}\nprintf '%s\\n' '{{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":\"mutated binary\"}}}}'\n",
        copied_morpheus.display()
    );
    write_fake_harness(&harness_dir, "codex", &codex_script);
    write_fake_harness(
        &harness_dir,
        "claude",
        "#!/bin/sh\nprintf '%s\\n' '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"{\\\"verdict\\\":\\\"PASS\\\",\\\"findings\\\":[]}\"}'\n",
    );

    // Strip every PATH entry that contains a `morpheus` binary so dispatch cannot
    // accidentally succeed by falling back to PATH.
    let existing_path = std::env::var_os("PATH").unwrap_or_default();
    let mut clean_entries = vec![harness_dir.clone()];
    for entry in std::env::split_paths(&existing_path) {
        if !entry.join("morpheus").exists() {
            clean_entries.push(entry);
        }
    }
    let clean_path = std::env::join_paths(clean_entries).unwrap();

    let output = Command::new(&copied_morpheus)
        .env("PATH", clean_path)
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .env("HOME", dir.join(".home"))
        .env("XDG_CONFIG_HOME", dir.join(".xdg-config"))
        .env("XDG_DATA_HOME", dir.join(".xdg-data"))
        .env("XDG_CACHE_HOME", dir.join(".xdg-cache"))
        .env_remove("MORPHEUS_PROFILE")
        .env_remove("CODEX_HOME")
        .env_remove("MORPHEUS_DISPATCH_DEPTH")
        .env_remove("MORPHEUS_LIVE_CHILD")
        .args(["--dir"])
        .arg(&dir)
        .args(["--json", "plan", "resume", &run_id])
        .output()
        .expect("spawn copied morpheus for plan resume");

    assert!(
        output.status.success(),
        "{label} failed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let body = json_of(&output);
    assert_eq!(
        body["status"], "pass",
        "{label} expected pass plan, got: {body}"
    );
    if label.contains("unlink") {
        assert!(
            !copied_morpheus.exists(),
            "unlink test expected copied binary to be removed on disk"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&copied_bin_dir);
    let _ = std::fs::remove_dir_all(&harness_dir);
}

#[cfg(unix)]
#[test]
fn self_dispatch_survives_atomic_binary_replace() {
    run_self_dispatch_mutation_test(
        "dsp-001-atomic-replace",
        "cp \"$BIN\" \"$BIN.next\" && mv -f \"$BIN.next\" \"$BIN\"",
    );
}

#[cfg(target_os = "linux")]
#[test]
fn self_dispatch_survives_unlinked_binary() {
    run_self_dispatch_mutation_test("dsp-001-unlink-binary", "rm -f \"$BIN\"");
}

#[test]
fn cli_dry_run_and_doctor_honor_base_url_and_api_key_env() {
    use std::net::TcpListener;

    let dir = temp_dir("cli-local-base-url-doctor");
    // Trust workspace so .morpheus/team.toml and .morpheus/models.toml are active.
    let trust = base(&dir).args(["trust"]).output().unwrap();
    assert!(trust.status.success(), "trust failed: {}", stdout(&trust));

    // Bind a local TCP listener so doctor --deep provider.reach sees it reachable.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}/v1");

    // 1) Profile with base_url -> `run --dry-run` honors it without --base-url flag.
    let profiles_dir = dir.join(".morpheus/profiles");
    std::fs::create_dir_all(&profiles_dir).unwrap();
    let mut profile = morpheus_runtime::profiles::default_profiles()
        .into_iter()
        .find(|p| p.role == "free")
        .unwrap();
    profile.harness = "morpheus".into();
    profile.provider = "sglang".into();
    profile.base_url = Some(base_url.clone());
    profile.model = "qwen2.5-coder:32b".into();
    std::fs::write(
        profiles_dir.join("free.toml"),
        toml::to_string_pretty(&profile).unwrap(),
    )
    .unwrap();

    let dry_out = base(&dir)
        .args([
            "--json",
            "run",
            "--role",
            "free",
            "--harness",
            "morpheus",
            "--dry-run",
            "hello local",
        ])
        .output()
        .unwrap();
    assert!(
        dry_out.status.success(),
        "dry-run failed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&dry_out),
        String::from_utf8_lossy(&dry_out.stderr)
    );
    let dry_json = json_of(&dry_out);
    assert_eq!(dry_json["provider"], "sglang");
    assert_eq!(dry_json["base_url"], base_url);

    // 2) team.toml with custom local base_url -> doctor --deep --json sees it
    // as ready in provider.keys and reachable in provider.reach.
    std::fs::write(
        dir.join(".morpheus/team.toml"),
        format!(
            "[implementer]\nharness = \"morpheus\"\nmodel = \"qwen3-32b\"\nprovider = \"custom\"\nbase_url = \"{base_url}\"\n"
        ),
    )
    .unwrap();

    let doc_out = base(&dir)
        .args(["--json", "doctor", "--deep"])
        .output()
        .unwrap();
    let doc_json = json_of(&doc_out);
    let checks = doc_json["checks"].as_array().unwrap();
    let keys_check = checks.iter().find(|c| c["id"] == "provider.keys").unwrap();
    let keys_detail = keys_check["detail"].as_str().unwrap();
    assert!(
        keys_detail.contains("sglang") && keys_detail.contains("custom"),
        "expected sglang and custom in provider.keys detail: {keys_detail}"
    );
    let reach_check = checks.iter().find(|c| c["id"] == "provider.reach").unwrap();
    let reach_detail = reach_check["detail"].as_str().unwrap();
    assert!(
        reach_detail.contains("sglang →") && reach_detail.contains("custom →"),
        "expected sglang and custom reachable in provider.reach: {reach_detail}"
    );

    drop(listener);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn run_defaults_to_free_role_when_role_flag_is_omitted() {
    let dir = temp_dir("run-default-role");
    let output = run_json(
        &dir,
        &["run", "--harness", "morpheus", "--dry-run", "hello"],
    );
    assert!(
        output.status.success(),
        "morpheus run without --role must default to free:\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    let value = json_of(&output);
    assert_eq!(value["role"], "free", "{value:#}");

    // Default `--role free` must also work cleanly against external harnesses
    // whose adapter lacks toolset/prompt-section restrictions (e.g., codex).
    let codex_out = run_json(&dir, &["run", "--harness", "codex", "--dry-run", "hello"]);
    assert!(
        codex_out.status.success(),
        "morpheus run --harness codex without --role must succeed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&codex_out),
        String::from_utf8_lossy(&codex_out.stderr)
    );
    let codex_val = json_of(&codex_out);
    assert_eq!(codex_val["role"], "free", "{codex_val:#}");
    assert_eq!(codex_val["harness"], "codex", "{codex_val:#}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn init_preserves_legacy_profiles_directory_for_backwards_compatibility() {
    let dir = temp_dir("init-legacy-profiles");
    let legacy = dir.join("profiles");
    std::fs::create_dir_all(&legacy).unwrap();
    morpheus_runtime::write_default_profiles(&legacy).unwrap();

    let output = run_json(&dir, &["init"]);
    assert!(
        output.status.success(),
        "init with legacy profiles/ failed: {}",
        stdout(&output)
    );
    let value = json_of(&output);
    assert_eq!(value["profiles"]["kept_existing"], true);
    assert_eq!(value["profiles"]["count"], 5);
    assert!(
        !dir.join(".morpheus").join("profiles").exists(),
        "must not duplicate profiles into .morpheus/profiles when legacy profiles/ already exists"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn help_uses_plain_english_and_hides_internal_subcommands_while_keeping_them_callable() {
    let dir = temp_dir("help-surface");
    let help = run(&dir, &["--help"]);
    assert!(
        help.status.success(),
        "morpheus --help failed:\n{}",
        String::from_utf8_lossy(&help.stderr)
    );
    let text = stdout(&help);
    assert!(
        text.contains("Claude Code")
            && text.contains("Codex")
            && text.contains("non-invasive git /undo")
            && text.contains("deterministic verification"),
        "top-level --help must explain Morpheus in plain developer English:\n{text}"
    );
    for jargon in ["barricade", "sighting", "gdr_ccs"] {
        assert!(
            !text.to_ascii_lowercase().contains(jargon),
            "top-level --help must not lead with undefined jargon ({jargon}):\n{text}"
        );
    }

    // Internal / power-user subcommands stay hidden from top-level `--help`.
    let commands_section = text.split("Commands:").nth(1).unwrap_or_default();
    let visible_cmds: Vec<&str> = commands_section
        .lines()
        .take_while(|line| !line.starts_with("Options:"))
        .filter_map(|line| {
            let trimmed = line.trim_start();
            if trimmed.is_empty() {
                None
            } else {
                trimmed.split_whitespace().next()
            }
        })
        .collect();
    for hidden in ["cards", "handles", "remote"] {
        assert!(
            !visible_cmds.contains(&hidden),
            "subcommand `{hidden}` should be hidden from top-level --help, got: {visible_cmds:?}"
        );
    }

    // Hidden subcommands remain 100% callable for scripts and power users.
    let cards_out = run_json(&dir, &["cards", "list"]);
    assert!(
        cards_out.status.success(),
        "hidden `cards list` must still execute:\nstdout:\n{}\nstderr:\n{}",
        stdout(&cards_out),
        String::from_utf8_lossy(&cards_out.stderr)
    );
    let handles_out = run_json(&dir, &["handles", "list"]);
    assert!(
        handles_out.status.success(),
        "hidden `handles list` must still execute:\nstdout:\n{}\nstderr:\n{}",
        stdout(&handles_out),
        String::from_utf8_lossy(&handles_out.stderr)
    );
    let remote_help = run(&dir, &["remote", "--help"]);
    assert!(
        remote_help.status.success(),
        "hidden `remote --help` must still execute:\nstdout:\n{}\nstderr:\n{}",
        stdout(&remote_help),
        String::from_utf8_lossy(&remote_help.stderr)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
fn write_executable_script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, body).unwrap();
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).unwrap();
}

#[test]
fn absorb_reports_read_only_inventory_in_json_and_receipt_card() {
    let dir = temp_dir("absorb-inventory");
    let home = dir.join(".home");
    let xdg_config = dir.join(".xdg-config");
    let xdg_cache = dir.join(".xdg-cache");
    let fake_bin = dir.join(".fake-bin");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&xdg_config).unwrap();
    std::fs::create_dir_all(&xdg_cache).unwrap();
    std::fs::create_dir_all(&fake_bin).unwrap();

    // Global user rule (active even in untrusted workspace) + workspace rule (gated).
    let home_morpheus_dir = home.join(".config").join("morpheus");
    std::fs::create_dir_all(&home_morpheus_dir).unwrap();
    std::fs::write(
        home_morpheus_dir.join("AGENTS.md"),
        "# Global rule\nKeep diffs crisp.\n",
    )
    .unwrap();
    std::fs::write(dir.join("AGENTS.md"), "# Repo rule\nRun cargo test.\n").unwrap();

    // One Agent Skill under ~/.agents/skills/.
    let skill_dir = home
        .join(".agents")
        .join("skills")
        .join("demo-absorb-skill");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: demo-absorb-skill\ndescription: Demo skill for absorb test\n---\n# Demo\n",
    )
    .unwrap();

    // One MCP server in $XDG_CONFIG_HOME/morpheus/mcp.toml with 15 cached tools (>12 -> lazy mode).
    let xdg_morpheus_dir = xdg_config.join("morpheus");
    std::fs::create_dir_all(&xdg_morpheus_dir).unwrap();
    std::fs::write(
        xdg_morpheus_dir.join("mcp.toml"),
        "[[servers]]\nname = \"demo_mcp\"\ncommand = \"/bin/echo\"\nargs = [\"ok\"]\nenabled = true\n",
    )
    .unwrap();

    let mcp_cfg =
        morpheus_runtime::McpConfigFile::load(&xdg_morpheus_dir.join("mcp.toml")).unwrap();
    let server = mcp_cfg
        .servers
        .iter()
        .find(|s| s.name == "demo_mcp")
        .expect("demo_mcp server");
    let tools: Vec<Value> = (0..15)
        .map(|idx| {
            json!({
                "name": format!("tool_{idx}"),
                "description": format!("Synthetic tool #{idx} for lazy-MCP detection"),
                "input_schema": {
                    "type": "object",
                    "properties": { "query": { "type": "string" } },
                    "required": ["query"]
                },
                "read_only": true
            })
        })
        .collect();
    let cache_dir = xdg_cache.join("morpheus").join("mcp-tools");
    std::fs::create_dir_all(&cache_dir).unwrap();
    std::fs::write(
        cache_dir.join(format!("{}.json", server.fingerprint())),
        serde_json::to_string(&json!({
            "fetched_at_unix_s": morpheus_runtime::now_unix_s(),
            "tools": tools,
        }))
        .unwrap(),
    )
    .unwrap();

    // One past searchable Claude session file.
    let claude_sess = home.join(".claude").join("projects").join("demo");
    std::fs::create_dir_all(&claude_sess).unwrap();
    std::fs::write(
        claude_sess.join("session-1.jsonl"),
        "{\"type\":\"user\",\"message\":\"hello\"}\n",
    )
    .unwrap();

    #[cfg(unix)]
    write_executable_script(
        &fake_bin.join("claude"),
        "#!/bin/sh\necho \"claude 1.2.3-test\"\n",
    );

    let output = base(&dir)
        .env("PATH", &fake_bin)
        .env("ANTHROPIC_API_KEY", "test-placeholder-not-real")
        .args(["absorb", "--json"])
        .output()
        .expect("spawn morpheus absorb --json");
    assert!(
        output.status.success(),
        "morpheus absorb --json failed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !dir.join(".morpheus").exists(),
        "morpheus absorb must be read-only and never create .morpheus/ in the workspace"
    );

    let value = json_of(&output);
    assert_eq!(value["status"], "ok", "{value:#}");
    assert_eq!(value["read_only"], true);
    assert_eq!(value["configs_modified"], 0);
    assert!(value["absorption_ms"].as_f64().unwrap() >= 0.0);
    assert_eq!(value["rules"]["global_count"], 1, "{value:#}");
    assert_eq!(value["rules"]["workspace_count"], 0, "{value:#}");
    assert_eq!(value["rules"]["workspace_gated_count"], 1, "{value:#}");
    assert_eq!(value["skills"]["total"], 1, "{value:#}");
    assert_eq!(value["skills"]["sources"]["agents"], 1, "{value:#}");
    assert_eq!(value["mcp"]["servers_total"], 1, "{value:#}");
    assert_eq!(value["mcp"]["servers_enabled"], 1, "{value:#}");
    assert_eq!(value["mcp"]["tools_cached"], 15, "{value:#}");
    assert_eq!(value["mcp"]["lazy_mode"], true, "{value:#}");
    assert_eq!(value["sessions"]["total"], 1, "{value:#}");
    assert_eq!(value["sessions"]["sources"]["claude"], 1, "{value:#}");

    #[cfg(unix)]
    {
        assert_eq!(value["harnesses"]["detected_count"], 2, "{value:#}");
    }

    let human_out = base(&dir)
        .env("PATH", &fake_bin)
        .env("ANTHROPIC_API_KEY", "test-placeholder-not-real")
        .args(["absorb"])
        .output()
        .expect("spawn morpheus absorb");
    assert!(
        human_out.status.success(),
        "morpheus absorb failed:\n{}",
        String::from_utf8_lossy(&human_out.stderr)
    );
    let card = stdout(&human_out);
    assert!(card.contains("MORPHEUS ABSORPTION RECEIPT"), "{card}");
    assert!(card.contains("read-only"), "{card}");
    assert!(card.contains("lazy-MCP active (>12 tools)"), "{card}");
    assert!(card.contains("1 skill"), "{card}");
    assert!(
        !card.contains('\x1b'),
        "piped NO_COLOR output must not contain ANSI escapes"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bench_json_markdown_and_terminal_measure_real_metrics_deterministically() {
    let dir = temp_dir("bench-scoreboard");
    let fake_bin = dir.join(".fake-bin");
    std::fs::create_dir_all(&fake_bin).unwrap();

    #[cfg(unix)]
    write_executable_script(
        &fake_bin.join("claude"),
        "#!/bin/sh\necho \"claude 2.0.0-fake\"\n",
    );

    let json_out = base(&dir)
        .env("PATH", &fake_bin)
        .args(["bench", "--json", "--runs", "2"])
        .output()
        .expect("spawn morpheus bench --json --runs 2");
    assert!(
        json_out.status.success(),
        "morpheus bench --json --runs 2 failed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&json_out),
        String::from_utf8_lossy(&json_out.stderr)
    );
    let value = json_of(&json_out);
    assert_eq!(value["runs"], 2, "{value:#}");
    assert!(value["morpheus"]["binary_bytes"].as_u64().unwrap() > 1024);
    assert_eq!(value["morpheus"]["timing"]["runs"], 2);
    let morpheus_med = value["morpheus"]["timing"]["median_ms"].as_f64().unwrap();
    let morpheus_p95 = value["morpheus"]["timing"]["p95_ms"].as_f64().unwrap();
    assert!(morpheus_med >= 0.0);
    assert!(morpheus_p95 >= morpheus_med);

    assert!(value["absorption"]["absorption_ms"].as_f64().unwrap() >= 0.0);

    let eager_bytes = value["mcp_schema"]["eager_bytes"].as_u64().unwrap();
    let lazy_bytes = value["mcp_schema"]["lazy_bytes"].as_u64().unwrap();
    let saved_pct = value["mcp_schema"]["saved_pct"].as_f64().unwrap();
    assert!(eager_bytes > lazy_bytes, "{value:#}");
    assert!(
        saved_pct > 50.0,
        "expected >50% lazy-MCP savings: {value:#}"
    );

    let handoff_med_us = value["handoff"]["median_us"].as_f64().unwrap();
    let handoff_p95_us = value["handoff"]["p95_us"].as_f64().unwrap();
    assert!(handoff_med_us >= 0.0);
    assert!(handoff_p95_us >= handoff_med_us);
    assert!(value["handoff"]["packet_bytes"].as_u64().unwrap() > 500);

    let comparisons = value["comparisons"].as_array().expect("comparisons array");
    assert_eq!(comparisons.len(), 5);
    #[cfg(unix)]
    {
        let claude = comparisons
            .iter()
            .find(|c| c["name"] == "claude")
            .expect("claude comparison row");
        assert_eq!(claude["installed"], true, "{claude:#}");
        assert_eq!(claude["timed_out"], false, "{claude:#}");
        assert_eq!(claude["timing"]["runs"], 2, "{claude:#}");
        assert_eq!(claude["version"], "claude 2.0.0-fake", "{claude:#}");

        let codex = comparisons
            .iter()
            .find(|c| c["name"] == "codex")
            .expect("codex comparison row");
        assert_eq!(codex["installed"], false, "{codex:#}");
    }

    let md_out = base(&dir)
        .env("PATH", &fake_bin)
        .args(["bench", "--markdown", "--runs", "2"])
        .output()
        .expect("spawn morpheus bench --markdown --runs 2");
    assert!(
        md_out.status.success(),
        "morpheus bench --markdown --runs 2 failed:\n{}",
        String::from_utf8_lossy(&md_out.stderr)
    );
    let md = stdout(&md_out);
    assert!(md.contains("### Morpheus Overhead Scoreboard"), "{md}");
    assert!(md.contains("| Metric | Measured |"), "{md}");
    assert!(
        md.contains("| CLI | Median (ms) | p95 (ms) | Relative | Runtime / Size |"),
        "{md}"
    );
    assert!(md.contains("**`morpheus`**"), "{md}");
    assert!(md.contains("saved**"), "{md}");
    #[cfg(unix)]
    {
        assert!(md.contains("| `claude` |"), "{md}");
        assert!(md.contains("Not installed on PATH (skipped):"), "{md}");
    }
    assert!(
        !md.contains('\x1b'),
        "markdown output must not contain ANSI escapes"
    );

    let term_out = base(&dir)
        .env("PATH", &fake_bin)
        .args(["bench", "--runs", "2"])
        .output()
        .expect("spawn morpheus bench --runs 2");
    assert!(
        term_out.status.success(),
        "morpheus bench --runs 2 failed:\n{}",
        String::from_utf8_lossy(&term_out.stderr)
    );
    let term = stdout(&term_out);
    assert!(term.contains("MORPHEUS BENCH"), "{term}");
    assert!(term.contains("Core Overhead"), "{term}");
    assert!(term.contains("Cold-Start Comparison"), "{term}");
    assert!(
        !term.contains('\x1b'),
        "NO_COLOR output must not contain ANSI escapes"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hooks_cli_lists_workspace_hooks_and_respects_trust_gate() {
    let dir = temp_dir("hooks-cli");
    let fake_home = dir.join("fake-home");
    std::fs::create_dir_all(&fake_home).unwrap();
    std::fs::create_dir_all(dir.join(".agents")).unwrap();
    std::fs::write(
        dir.join(".agents").join("hooks.json"),
        r#"{
            "PreToolUse": [
                {"name": "guard-bash", "matcher": "^bash$", "command": "echo", "args": ["ok"]}
            ]
        }"#,
    )
    .unwrap();

    // Before trusting the workspace, repo hooks are skipped and surfaced transparently.
    let untrusted = base(&dir)
        .env("HOME", &fake_home)
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .args(["hooks", "--json"])
        .output()
        .expect("spawn morpheus hooks --json (untrusted)");
    assert!(
        untrusted.status.success(),
        "hooks --json failed:\n{}",
        String::from_utf8_lossy(&untrusted.stderr)
    );
    let val_untrusted = json_of(&untrusted);
    assert_eq!(val_untrusted["version"], "morpheus-hooks/v1");
    assert_eq!(val_untrusted["status"], "ok");
    assert_eq!(val_untrusted["workspace_trusted"], false);
    assert_eq!(val_untrusted["count"], 0);
    let skipped = val_untrusted["skipped_workspace_sources"]
        .as_array()
        .expect("skipped_workspace_sources array");
    assert!(
        skipped.iter().any(|p| p
            .as_str()
            .is_some_and(|s| s.ends_with(".agents/hooks.json"))),
        "expected .agents/hooks.json in skipped_workspace_sources: {val_untrusted:#}"
    );

    // Trust workspace, then verify `morpheus hooks --json` and human output report the hook.
    let trust = base(&dir)
        .env("HOME", &fake_home)
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .arg("trust")
        .output()
        .expect("spawn morpheus trust");
    assert!(trust.status.success());

    let trusted = base(&dir)
        .env("HOME", &fake_home)
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .args(["hooks", "--json"])
        .output()
        .expect("spawn morpheus hooks --json (trusted)");
    assert!(trusted.status.success());
    let val_trusted = json_of(&trusted);
    assert_eq!(val_trusted["workspace_trusted"], true);
    assert_eq!(val_trusted["count"], 1, "{val_trusted:#}");
    let hooks = val_trusted["hooks"].as_array().expect("hooks array");
    assert_eq!(hooks[0]["event"], "PreToolUse");
    assert_eq!(hooks[0]["matcher"], "^bash$");
    assert_eq!(hooks[0]["command"], "echo");
    assert_eq!(hooks[0]["workspace_trusted"], true);

    let human = base(&dir)
        .env("HOME", &fake_home)
        .env("XDG_CONFIG_HOME", fake_home.join(".config"))
        .arg("hooks")
        .output()
        .expect("spawn morpheus hooks");
    assert!(human.status.success());
    let text = stdout(&human);
    assert!(text.contains("workspace trust: trusted"), "{text}");
    assert!(text.contains("PreToolUse"), "{text}");
    assert!(text.contains("guard-bash"), "{text}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sandbox_and_parallel_writers_cli_flags_parse_and_wire() {
    let dir = temp_dir("sandbox-and-parallel-flags");
    let init = base(&dir).arg("init").output().expect("init");
    assert!(init.status.success());

    // `--sandbox auto` after `run` subcommand.
    let auto_out = base(&dir)
        .args([
            "run",
            "--sandbox",
            "auto",
            "--dry-run",
            "--json",
            "--harness",
            "morpheus",
            "hello sandbox",
        ])
        .output()
        .expect("spawn morpheus run --sandbox auto --dry-run");
    assert!(
        auto_out.status.success(),
        "run --sandbox auto failed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&auto_out),
        String::from_utf8_lossy(&auto_out.stderr)
    );
    let auto_val = json_of(&auto_out);
    assert_eq!(auto_val["status"], "preview", "{auto_val:#}");
    assert_eq!(auto_val["sandbox"]["mode"], "auto", "{auto_val:#}");
    assert!(
        matches!(
            auto_val["sandbox"]["backend"].as_str(),
            Some("bwrap" | "sandbox-exec" | "unsupported")
        ),
        "unexpected sandbox backend: {auto_val:#}"
    );

    // Top-level `--sandbox strict` before `run` subcommand.
    let strict_out = base(&dir)
        .args([
            "--sandbox",
            "strict",
            "run",
            "--dry-run",
            "--json",
            "--harness",
            "morpheus",
            "hello strict sandbox",
        ])
        .output()
        .expect("spawn morpheus --sandbox strict run --dry-run");
    assert!(strict_out.status.success());
    let strict_val = json_of(&strict_out);
    assert_eq!(strict_val["sandbox"]["mode"], "strict", "{strict_val:#}");
    assert_eq!(
        strict_val["sandbox"]["applies_to_harness"], true,
        "{strict_val:#}"
    );

    // Default harness (non-builtin or builtin) also reports `sandbox` cleanly in dry-run JSON.
    let default_out = base(&dir)
        .args(["run", "--sandbox", "auto", "--dry-run", "--json", "hello"])
        .output()
        .expect("spawn morpheus run --sandbox auto --dry-run (default harness)");
    assert!(
        default_out.status.success(),
        "default harness run --sandbox auto failed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&default_out),
        String::from_utf8_lossy(&default_out.stderr)
    );
    let default_val = json_of(&default_out);
    assert_eq!(default_val["status"], "preview", "{default_val:#}");
    assert_eq!(default_val["sandbox"]["mode"], "auto", "{default_val:#}");
    assert!(
        default_val["sandbox"]["applies_to_harness"].is_boolean(),
        "sandbox.applies_to_harness must be boolean: {default_val:#}"
    );

    // `--parallel-writers` accepted both before and after `plan` / `runs` subcommands.
    for args in [
        &["plan", "--parallel-writers", "list", "--json"][..],
        &["plan", "list", "--parallel-writers", "--json"][..],
        &["runs", "--parallel-writers", "list", "--json"][..],
        &["runs", "list", "--parallel-writers", "--json"][..],
    ] {
        let out = base(&dir)
            .args(args)
            .output()
            .expect("spawn parallel-writers flag check");
        assert!(
            out.status.success(),
            "args {args:?} failed:\nstdout:\n{}\nstderr:\n{}",
            stdout(&out),
            String::from_utf8_lossy(&out.stderr)
        );
        let val = json_of(&out);
        assert_eq!(val["status"], "ok", "args {args:?} -> {val:#}");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

fn snapshot_tree(root: &Path) -> Vec<(PathBuf, bool, u64)> {
    fn walk(base: &Path, current: &Path, out: &mut Vec<(PathBuf, bool, u64)>) {
        let Ok(entries) = std::fs::read_dir(current) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let rel = path.strip_prefix(base).unwrap_or(&path).to_path_buf();
            let meta = std::fs::symlink_metadata(&path).expect("metadata");
            let is_dir = meta.is_dir();
            let len = if is_dir { 0 } else { meta.len() };
            out.push((rel, is_dir, len));
            if is_dir {
                walk(base, &path, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

#[test]
fn absorb_and_bench_are_strictly_readonly_and_respect_workspace_trust() {
    let root = temp_dir("absorb-bench-readonly");
    let ws = root.join("ws");
    let home = root.join("home");
    let xdg_cache = root.join("xdg-cache");
    let xdg_config = root.join("xdg-config");
    let xdg_data = root.join("xdg-data");
    let xdg_state = root.join("xdg-state");
    for d in [&ws, &home, &xdg_cache, &xdg_config, &xdg_data, &xdg_state] {
        std::fs::create_dir_all(d).unwrap();
    }

    // Plant workspace-scoped MCP config and instruction rule; since `ws` is
    // untrusted, neither may be loaded or modified.
    std::fs::write(
        ws.join(".mcp.json"),
        r#"{"mcpServers":{"untrusted-ws-srv":{"command":"echo","args":["hi"]}}}"#,
    )
    .unwrap();
    std::fs::write(ws.join("AGENTS.md"), "Workspace rule for untrusted test.\n").unwrap();

    let ws_before = snapshot_tree(&ws);
    assert_eq!(ws_before.len(), 2);

    let isolated_cmd = |include_xdg_cache: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_morpheus"));
        cmd.arg("--dir")
            .arg(&ws)
            .env("NO_COLOR", "1")
            .env("TERM", "dumb")
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg_config)
            .env("XDG_DATA_HOME", &xdg_data)
            .env("XDG_STATE_HOME", &xdg_state)
            .env_remove("MORPHEUS_PROFILE")
            .env_remove("MORPHEUS_MCP_REGISTRY_CACHE_DIR")
            .env_remove("MORPHEUS_MCP_CACHE_DIR")
            .env_remove("CODEX_HOME");
        if include_xdg_cache {
            cmd.env("XDG_CACHE_HOME", &xdg_cache);
        } else {
            cmd.env_remove("XDG_CACHE_HOME");
        }
        cmd
    };

    let assert_all_clean = |label: &str| {
        assert!(
            snapshot_tree(&home).is_empty(),
            "{label} wrote into HOME: {:?}",
            snapshot_tree(&home)
        );
        assert!(
            snapshot_tree(&xdg_cache).is_empty(),
            "{label} wrote into XDG_CACHE_HOME: {:?}",
            snapshot_tree(&xdg_cache)
        );
        assert!(
            snapshot_tree(&xdg_config).is_empty(),
            "{label} wrote into XDG_CONFIG_HOME: {:?}",
            snapshot_tree(&xdg_config)
        );
        assert!(
            snapshot_tree(&xdg_data).is_empty(),
            "{label} wrote into XDG_DATA_HOME: {:?}",
            snapshot_tree(&xdg_data)
        );
        assert!(
            snapshot_tree(&xdg_state).is_empty(),
            "{label} wrote into XDG_STATE_HOME: {:?}",
            snapshot_tree(&xdg_state)
        );
        assert_eq!(
            snapshot_tree(&ws),
            ws_before,
            "{label} modified workspace directory"
        );
    };

    // 1. Live `morpheus --dir <ws> --json absorb` with XDG_CACHE_HOME set.
    let absorb_out = isolated_cmd(true)
        .args(["--json", "absorb"])
        .output()
        .expect("spawn morpheus absorb");
    assert!(
        absorb_out.status.success(),
        "absorb failed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&absorb_out),
        String::from_utf8_lossy(&absorb_out.stderr)
    );
    let absorb_val = json_of(&absorb_out);
    assert_eq!(absorb_val["status"], "ok", "{absorb_val:#}");
    assert_eq!(absorb_val["read_only"], true, "{absorb_val:#}");
    assert_eq!(absorb_val["configs_modified"], 0, "{absorb_val:#}");
    assert_eq!(absorb_val["workspace_trusted"], false, "{absorb_val:#}");
    assert_eq!(absorb_val["mcp"]["servers_total"], 0, "{absorb_val:#}");
    assert_eq!(absorb_val["rules"]["workspace_count"], 0, "{absorb_val:#}");
    assert_eq!(
        absorb_val["rules"]["workspace_gated_count"], 1,
        "{absorb_val:#}"
    );
    assert_all_clean("absorb (with XDG_CACHE_HOME)");

    // 2. Live `morpheus --dir <ws> --json absorb` with XDG_CACHE_HOME unset
    //    (exercises the `$HOME/.cache/morpheus/mcp-registry` fallback).
    let absorb_home_fallback = isolated_cmd(false)
        .args(["--json", "absorb"])
        .output()
        .expect("spawn morpheus absorb (HOME fallback)");
    assert!(absorb_home_fallback.status.success());
    let fallback_val = json_of(&absorb_home_fallback);
    assert_eq!(fallback_val["status"], "ok", "{fallback_val:#}");
    assert_all_clean("absorb (HOME/.cache fallback)");

    // 3. Live `morpheus --dir <ws> --json bench --runs 1` (including any
    //    external CLIs installed on PATH).
    let bench_out = isolated_cmd(true)
        .args(["--json", "bench", "--runs", "1"])
        .output()
        .expect("spawn morpheus bench");
    assert!(
        bench_out.status.success(),
        "bench failed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&bench_out),
        String::from_utf8_lossy(&bench_out.stderr)
    );
    let bench_val = json_of(&bench_out);
    assert_eq!(bench_val["runs"], 1, "{bench_val:#}");
    assert_eq!(bench_val["morpheus"]["name"], "morpheus", "{bench_val:#}");
    assert!(
        bench_val["morpheus"]["timing"]["median_ms"].is_number(),
        "{bench_val:#}"
    );
    assert_eq!(bench_val["absorption"]["mcp_servers"], 0, "{bench_val:#}");
    assert_eq!(bench_val["absorption"]["rules_active"], 0, "{bench_val:#}");
    assert!(
        bench_val["mcp_schema"]["saved_pct"].is_number(),
        "{bench_val:#}"
    );
    assert!(
        bench_val["handoff"]["iterations"]
            .as_u64()
            .is_some_and(|n| n > 0),
        "{bench_val:#}"
    );
    assert_all_clean("bench --runs 1");

    // 4. Live `morpheus --dir <ws> --json bench --runs 1` with XDG_CACHE_HOME
    //    unset (exercises the `$HOME/.cache` fallback).
    let bench_home_fallback = isolated_cmd(false)
        .args(["--json", "bench", "--runs", "1"])
        .output()
        .expect("spawn morpheus bench (HOME fallback)");
    assert!(bench_home_fallback.status.success());
    let bench_fallback_val = json_of(&bench_home_fallback);
    assert_eq!(bench_fallback_val["runs"], 1, "{bench_fallback_val:#}");
    assert_all_clean("bench --runs 1 (HOME/.cache fallback)");

    // 5. After trusting `ws`, `absorb --json` sees the workspace MCP server and
    //    workspace rule, while STILL making zero filesystem writes.
    let trust_out = isolated_cmd(true)
        .arg("trust")
        .output()
        .expect("spawn morpheus trust");
    assert!(
        trust_out.status.success(),
        "trust failed:\nstdout:\n{}\nstderr:\n{}",
        stdout(&trust_out),
        String::from_utf8_lossy(&trust_out.stderr)
    );
    let home_after_trust = snapshot_tree(&home);
    let cache_after_trust = snapshot_tree(&xdg_cache);
    let config_after_trust = snapshot_tree(&xdg_config);
    let data_after_trust = snapshot_tree(&xdg_data);
    let state_after_trust = snapshot_tree(&xdg_state);

    let trusted_absorb = isolated_cmd(true)
        .args(["--json", "absorb"])
        .output()
        .expect("spawn morpheus absorb (trusted)");
    assert!(trusted_absorb.status.success());
    let trusted_val = json_of(&trusted_absorb);
    assert_eq!(trusted_val["status"], "ok", "{trusted_val:#}");
    assert_eq!(trusted_val["workspace_trusted"], true, "{trusted_val:#}");
    assert_eq!(trusted_val["mcp"]["servers_total"], 1, "{trusted_val:#}");
    assert_eq!(
        trusted_val["rules"]["workspace_count"], 1,
        "{trusted_val:#}"
    );
    assert_eq!(
        trusted_val["rules"]["workspace_gated_count"], 0,
        "{trusted_val:#}"
    );
    assert_eq!(snapshot_tree(&home), home_after_trust);
    assert_eq!(snapshot_tree(&xdg_cache), cache_after_trust);
    assert_eq!(snapshot_tree(&xdg_config), config_after_trust);
    assert_eq!(snapshot_tree(&xdg_data), data_after_trust);
    assert_eq!(snapshot_tree(&xdg_state), state_after_trust);
    assert_eq!(snapshot_tree(&ws), ws_before);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn morpheus_run_handles_malformed_colonless_headers_with_zero_panic_stderr() {
    let dir = temp_dir("malformed-http-headers");
    assert!(run(&dir, &["trust"]).status.success());

    for (label, raw_response) in [
        (
            "badheaderwithoutcolon",
            b"HTTP/1.1 200 OK\r\nbadheaderwithoutcolon\r\n\r\n".as_slice(),
        ),
        (
            "colonless_content_length",
            b"HTTP/1.1 200 OK\r\nContent-Length\r\n\r\n".as_slice(),
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let payload = raw_response.to_vec();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_server = Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            while !stop_server.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let mut buf = [0u8; 4096];
                        if let Ok(n) = stream.read(&mut buf) {
                            if n > 0 {
                                let _ = stream.write_all(&payload);
                                let _ = stream.flush();
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let output = base(&dir)
            .env("OPENAI_API_KEY", "sk-test-malformed-key")
            .args([
                "run",
                "--role",
                "free",
                "--harness",
                "morpheus",
                "--provider",
                "openai",
                "--model",
                "gpt-4o-mini",
                "--base-url",
                &format!("http://{addr}/v1"),
                "say hello",
            ])
            .output()
            .expect("spawn morpheus run");

        stop.store(true, Ordering::Relaxed);
        let _ = server.join();

        let stderr_text = String::from_utf8_lossy(&output.stderr);
        let stdout_text = String::from_utf8_lossy(&output.stdout);
        assert!(
            !output.status.success(),
            "{label}: expected non-zero exit on malformed response, stdout={stdout_text}, stderr={stderr_text}"
        );
        assert!(
            !stderr_text.contains("panicked at"),
            "{label}: stderr must not contain panic hook output:\n{stderr_text}"
        );
        assert!(
            !stderr_text.contains("range start index"),
            "{label}: stderr must not contain ureq slice panic:\n{stderr_text}"
        );
        assert!(
            stderr_text.contains("malformed HTTP response")
                || stdout_text.contains("malformed HTTP response"),
            "{label}: expected clean malformed HTTP response error:\nstdout={stdout_text}\nstderr={stderr_text}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn onboard_cli_check_trust_dotfiles_and_completions_work_end_to_end() {
    let dir = temp_dir("onboard-cli");
    assert!(run(&dir, &["init"]).status.success());
    // Untrust after `init` so we can verify gated repo discovery and `--trust` flow.
    assert!(run(&dir, &["trust", "--revoke"]).status.success());

    std::fs::write(dir.join("AGENTS.md"), "# repo rules\n").unwrap();
    std::fs::write(dir.join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();

    // 1. `morpheus --json onboard --check` reports privacy guarantees and gated repo files.
    let check_out = run_json(&dir, &["onboard", "--check"]);
    assert!(check_out.status.success(), "{}", stdout(&check_out));
    let val = json_of(&check_out);
    assert_eq!(val["status"], "ok");
    assert_eq!(val["privacy"]["telemetry"], false);
    assert_eq!(val["privacy"]["cloud_account_required"], false);
    assert_eq!(val["privacy"]["vendor_configs_modified"], 0);
    assert_eq!(val["trust"]["trusted"], false);
    assert!(
        val["trust"]["gated_count"].as_u64().unwrap_or(0) >= 2,
        "expected AGENTS.md and .mcp.json to be gated:\n{val:#}"
    );

    // 2. `morpheus --json onboard --trust --check` enables workspace trust and clears gated count.
    let trusted_out = run_json(&dir, &["onboard", "--trust", "--check"]);
    assert!(trusted_out.status.success(), "{}", stdout(&trusted_out));
    let tval = json_of(&trusted_out);
    assert_eq!(tval["trust"]["trusted"], true);
    assert_eq!(tval["trust"]["gated_count"], 0);

    // 3. `morpheus --json onboard --export-dotfiles` excludes 0600 secrets.toml from git tracking.
    let dot_out = run_json(&dir, &["onboard", "--export-dotfiles"]);
    assert!(dot_out.status.success(), "{}", stdout(&dot_out));
    let dval = json_of(&dot_out);
    let gitignore = dval["dotfiles"]["gitignore_snippet"]
        .as_str()
        .unwrap_or_default();
    assert!(gitignore.contains("secrets.toml"), "{gitignore}");
    assert!(
        dval["dotfiles"]["machine_private_entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["relative_path"] == "secrets.toml"),
        "{dval:#}"
    );

    // 4. `morpheus completions <shell>` works even when `--dir` does not exist.
    let missing = dir.join("does-not-exist-yet");
    for (sh, needle) in [
        ("bash", "complete -F _morpheus_completions morpheus"),
        ("zsh", "#compdef morpheus"),
        ("fish", "complete -c morpheus"),
    ] {
        let comp = run(&missing, &["completions", sh]);
        assert!(comp.status.success(), "{sh}: {}", stdout(&comp));
        assert!(
            stdout(&comp).contains(needle) && stdout(&comp).contains("onboard"),
            "{sh}:\n{}",
            stdout(&comp)
        );
    }

    // 5. `morpheus doctor` emits actionable remediation hints on warnings.
    assert!(run(&dir, &["trust", "--revoke"]).status.success());
    let doc_json = run_json(&dir, &["doctor"]);
    assert!(doc_json.status.success());
    let djson = json_of(&doc_json);
    assert!(
        djson["remediations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r.as_str().unwrap_or_default().contains("morpheus trust")),
        "doctor should include actionable `morpheus trust` remediation:\n{djson:#}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn zero_backend_first_run_pty_auto_opens_quickstart_saves_0600_key_and_supports_trust() {
    let ws = support::TestWorkspace::new("onboard-pty-zero-backend");
    ws.init();
    // Revoke workspace trust and drop an AGENTS.md file to test in-pane `/trust`.
    let revoke = ws.run(&["trust", "--revoke"]);
    assert!(revoke.status.success());
    std::fs::write(ws.dir.join("AGENTS.md"), "# project rules\n").unwrap();

    // Launch with an isolated empty PATH, zero API keys, and onboarding enabled so zero-backend first-run triggers.
    let mut tui = ws.spawn_pane_with_env(
        &[],
        42,
        140,
        &[
            ("PATH", ws.bin.display().to_string()),
            ("MORPHEUS_SKIP_ONBOARD", "0".to_string()),
        ],
    );
    tui.wait_for_text("MORPHEUS QUICKSTART", Duration::from_secs(20));
    tui.wait_for_text("0 telemetry", Duration::from_secs(5));

    // Press `a` to open inline API key prompt, type key, press Enter -> saves 0600 secrets.toml!
    tui.write_text("a").expect("open api key prompt");
    tui.wait_for_text("secrets.toml", Duration::from_secs(5));
    tui.write_text("sk-ant-test-onboard-key-9999\r")
        .expect("submit api key");
    tui.wait_for_text("Saved Anthropic", Duration::from_secs(10));

    let secrets_path = ws.home.join(".config/morpheus/secrets.toml");
    assert!(
        secrets_path.is_file(),
        "API key must persist to {}",
        secrets_path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&secrets_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "secrets.toml must be 0600, got {mode:o}");
    }

    // Press `/` inside OnboardModal to pass straight through to slash commands and run `/trust`!
    tui.write_text("/trust\r").expect("passthrough /trust");
    tui.wait_for_text("workspace trusted", Duration::from_secs(10));
    tui.wait_for_text("AGENTS.md", Duration::from_secs(5));

    tui.ctrl('c').expect("ctrl+c");
    tui.ctrl('c').expect("ctrl+c again");
    let code = tui
        .wait_for_exit(Duration::from_secs(15))
        .unwrap_or_else(|| panic!("TUI did not exit\n{}", tui.dump()));
    assert_eq!(code, 0);
}
