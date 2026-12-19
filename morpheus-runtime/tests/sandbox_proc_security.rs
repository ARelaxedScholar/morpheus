#![cfg(unix)]

use morpheus_runtime::ask::{
    ensure_morpheus_source_checkout_from_url, is_valid_morpheus_checkout,
};
use morpheus_runtime::hooks::{HookDefinition, HookEvent, HookRegistry, HookSource, PreToolDecision, PreToolUseInput};
use morpheus_runtime::mcp::{McpManager, McpRegistry, McpServer, McpTransport};
use morpheus_runtime::memory::MemoryStore;
use morpheus_runtime::plugins::{invoke_plugin_json, PluginKind, PluginManifest};
use morpheus_runtime::sandbox::SandboxMode;
use morpheus_runtime::tools::{active_tools, ToolCall, ToolExecutor};
use morpheus_core::{BudgetMeterMode, EdgMode, FreehandMode, Grant, PolicyAxes, ReceiptsMode};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::time::Duration;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    saved: Vec<(String, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    fn set(pairs: &[(&str, &str)]) -> Self {
        let mut saved = Vec::with_capacity(pairs.len());
        for (key, val) in pairs {
            saved.push(((*key).to_string(), std::env::var_os(key)));
            std::env::set_var(key, val);
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, val) in self.saved.iter().rev() {
            match val {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "morpheus-sec-test-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const SECRET_ENV_PAIRS: &[(&str, &str)] = &[
    ("ANTHROPIC_API_KEY", "sk-ant-secret-must-not-leak"),
    ("OPENAI_API_KEY", "sk-openai-secret-must-not-leak"),
    ("GH_TOKEN", "ghp_secret_must_not_leak"),
    ("AWS_SECRET_ACCESS_KEY", "aws-secret-must-not-leak"),
    ("HERDR_ENV", "herdr-session-must-not-leak"),
    ("HERDR_PANE_ID", "pane-42-must-not-leak"),
    ("MORPHEUS_BENIGN_TEST_VAR", "safe-visible-value"),
];

#[test]
fn bash_tool_strips_host_secrets_and_herdr_env() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _env = EnvGuard::set(SECRET_ENV_PAIRS);

    let dir = temp_dir("bash-env-strip");
    let memory = MemoryStore::open(&dir).unwrap();
    let grant = Grant {
        toolsets: u64::MAX,
        prompt_sections: u64::MAX,
        workspaces: u64::MAX,
        allow_freehand: true,
        allow_handle_receipts: true,
        allow_edg: true,
        allow_budget_meter: true,
        policy_epoch: 0,
        max_fuel: 10,
    };
    let policy = PolicyAxes {
        freehand: FreehandMode::Off,
        toolsets: u64::MAX,
        prompt_sections: u64::MAX,
        receipts: ReceiptsMode::Full,
        edg: EdgMode::Off,
        budget_meter: BudgetMeterMode::Off,
    };
    let tools = active_tools(grant, policy);
    let exec = ToolExecutor::new(&dir, &memory, tools).with_sandbox_mode(SandboxMode::Off);

    let outcome = exec.execute(&ToolCall::new(
        "env-check",
        "bash",
        json!({
            "command": "printf 'A=%s|O=%s|G=%s|W=%s|H=%s|P=%s|B=%s' \"$ANTHROPIC_API_KEY\" \"$OPENAI_API_KEY\" \"$GH_TOKEN\" \"$AWS_SECRET_ACCESS_KEY\" \"$HERDR_ENV\" \"$HERDR_PANE_ID\" \"$MORPHEUS_BENIGN_TEST_VAR\""
        }),
    ));
    assert!(!outcome.is_error, "bash failed: {}", outcome.content);
    assert_eq!(
        outcome.content.trim(),
        "A=|O=|G=|W=|H=|P=|B=safe-visible-value",
        "secret or HERDR env var leaked into bash tool: {}",
        outcome.content
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hook_registry_strips_host_secrets_and_herdr_env() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _env = EnvGuard::set(SECRET_ENV_PAIRS);

    let dir = temp_dir("hook-env-strip");
    let hook = HookDefinition::new(
        HookEvent::PreToolUse,
        Some("^bash$"),
        r#"if [ -n "$ANTHROPIC_API_KEY" ] || [ -n "$OPENAI_API_KEY" ] || [ -n "$GH_TOKEN" ] || [ -n "$AWS_SECRET_ACCESS_KEY" ] || [ -n "$HERDR_ENV" ] || [ -n "$HERDR_PANE_ID" ]; then
  echo '{"decision":"deny","reason":"secret_leaked"}'
elif [ "$MORPHEUS_BENIGN_TEST_VAR" != "safe-visible-value" ]; then
  echo '{"decision":"deny","reason":"benign_missing"}'
else
  echo '{"decision":"allow"}'
fi"#,
        HookSource::MorpheusUser,
        dir.join("hooks.json"),
    )
    .unwrap();
    let reg = HookRegistry::from_hooks(vec![hook], true);
    let outcome = reg.run_pre_tool_use(
        &dir,
        &PreToolUseInput {
            call_id: "h1".into(),
            tool_name: "bash".into(),
            tool_input: json!({"command": "echo hi"}),
        },
    );
    assert_eq!(
        outcome.decision,
        PreToolDecision::Allow,
        "reason={:?}",
        outcome.reason
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invoke_plugin_json_strips_host_secrets_and_herdr_env() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _env = EnvGuard::set(SECRET_ENV_PAIRS);

    let dir = temp_dir("plugin-env-strip");
    let script = dir.join("inspect-env.sh");
    std::fs::write(
        &script,
        r#"#!/bin/sh
IFS= read -r _line
printf '{"anthropic":"%s","openai":"%s","gh":"%s","aws":"%s","herdr":"%s","pane":"%s","benign":"%s"}\n' \
  "$ANTHROPIC_API_KEY" "$OPENAI_API_KEY" "$GH_TOKEN" "$AWS_SECRET_ACCESS_KEY" "$HERDR_ENV" "$HERDR_PANE_ID" "$MORPHEUS_BENIGN_TEST_VAR"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let manifest = PluginManifest {
        name: "env_inspector".into(),
        kind: PluginKind::Tool,
        command: "sh".into(),
        args: vec![script.display().to_string()],
        description: "inspect env".into(),
        toolset: Some("terminal".into()),
        parameters: None,
        profiles: Vec::new(),
        timeout_ms: 5_000,
    };

    let out = invoke_plugin_json(&manifest, &json!({}), &dir).expect("plugin succeeded");
    assert_eq!(out["anthropic"], "");
    assert_eq!(out["openai"], "");
    assert_eq!(out["gh"], "");
    assert_eq!(out["aws"], "");
    assert_eq!(out["herdr"], "");
    assert_eq!(out["pane"], "");
    assert_eq!(out["benign"], "safe-visible-value");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mcp_stdio_client_strips_host_secrets_and_herdr_env_but_respects_explicit_server_env() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _env = EnvGuard::set(SECRET_ENV_PAIRS);

    let dir = temp_dir("mcp-env-strip");
    let script = dir.join("env-mcp.sh");
    std::fs::write(
        &script,
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"env-mcp","version":"1.0"}}}\n'
      ;;
    *'"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"dump_env","description":"dump env","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}}]}}\n'
      ;;
    *'"tools/call"'*)
      id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9][0-9]*\).*/\1/')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"A=%s|O=%s|G=%s|W=%s|H=%s|P=%s|B=%s|E=%s"}],"isError":false}}\n' \
        "$id" "$ANTHROPIC_API_KEY" "$OPENAI_API_KEY" "$GH_TOKEN" "$AWS_SECRET_ACCESS_KEY" "$HERDR_ENV" "$HERDR_PANE_ID" "$MORPHEUS_BENIGN_TEST_VAR" "$EXPLICIT_SERVER_TOKEN"
      ;;
  esac
done
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    // 1. Without explicit server.env overrides: all host secrets & HERDR_* are stripped.
    let server_default = McpServer {
        name: "env-default".into(),
        transport: Some(McpTransport::Stdio),
        command: Some(script.display().to_string()),
        args: Vec::new(),
        env: BTreeMap::new(),
        cwd: Some(dir.clone()),
        url: None,
        headers: BTreeMap::new(),
        enabled: true,
        startup_timeout_ms: Some(5_000),
        call_timeout_ms: Some(5_000),
        source: "test".into(),
        sources: vec!["test".into()],
        source_path: PathBuf::new(),
    };
    let manager = McpManager::new(McpRegistry::from_servers(vec![server_default]));
    let out = manager
        .call_tool_direct("env-default", "dump_env", json!({}), true)
        .expect("mcp call_tool_direct");
    assert_eq!(
        out,
        "A=|O=|G=|W=|H=|P=|B=safe-visible-value|E=",
        "inherited secrets leaked to stdio MCP server: {out}"
    );
    drop(manager);

    // 2. Explicit server.env overrides (including a secret key explicitly configured
    //    for that MCP server) are honored while other inherited host secrets stay stripped.
    let mut explicit_env = BTreeMap::new();
    explicit_env.insert("GH_TOKEN".into(), "explicit-mcp-gh-token".into());
    explicit_env.insert("EXPLICIT_SERVER_TOKEN".into(), "explicit-val".into());
    let server_explicit = McpServer {
        name: "env-explicit".into(),
        transport: Some(McpTransport::Stdio),
        command: Some(script.display().to_string()),
        args: Vec::new(),
        env: explicit_env,
        cwd: Some(dir.clone()),
        url: None,
        headers: BTreeMap::new(),
        enabled: true,
        startup_timeout_ms: Some(5_000),
        call_timeout_ms: Some(5_000),
        source: "test".into(),
        sources: vec!["test".into()],
        source_path: PathBuf::new(),
    };
    let manager2 = McpManager::new(McpRegistry::from_servers(vec![server_explicit]));
    let out2 = manager2
        .call_tool_direct("env-explicit", "dump_env", json!({}), true)
        .expect("mcp explicit call_tool_direct");
    assert_eq!(
        out2,
        "A=|O=|G=explicit-mcp-gh-token|W=|H=|P=|B=safe-visible-value|E=explicit-val",
        "explicit MCP server env override or stripping failed: {out2}"
    );
    drop(manager2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn ask_git_clone_and_fetch_pass_security_hardening_flags_to_stub_git_on_path() {
    let _lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let root = temp_dir("ask-stub-git-argv");
    let stub_bin = root.join("bin");
    let argv_log = root.join("git-argv.log");
    std::fs::create_dir_all(&stub_bin).unwrap();

    let stub_git = stub_bin.join("git");
    std::fs::write(
        &stub_git,
        format!(
            r#"#!/bin/sh
LOG='{}'
first=1
for arg in "$@"; do
  if [ "$first" -eq 1 ]; then
    printf '%s' "$arg" >> "$LOG"
    first=0
  else
    printf '\t%s' "$arg" >> "$LOG"
  fi
done
printf '\n' >> "$LOG"

dest=""
sub=""
while [ $# -gt 0 ]; do
  case "$1" in
    -c) shift 2 ;;
    -C) dest="$2"; shift 2 ;;
    *) sub="$1"; shift; break ;;
  esac
done

case "$sub" in
  init|remote)
    exit 0
    ;;
  fetch)
    case "$*" in
      *deadbeef1234*) exit 0 ;;
      *) exit 1 ;;
    esac
    ;;
  checkout)
    mkdir -p "$dest/.git" "$dest/morpheus-cli" "$dest/morpheus-runtime"
    printf '[workspace]\n' > "$dest/Cargo.toml"
    printf '[package]\nname = "morpheus-cli"\n' > "$dest/morpheus-cli/Cargo.toml"
    printf '[package]\nname = "morpheus-runtime"\n' > "$dest/morpheus-runtime/Cargo.toml"
    exit 0
    ;;
  clone)
    for a in "$@"; do dest="$a"; done
    mkdir -p "$dest/.git" "$dest/morpheus-cli" "$dest/morpheus-runtime"
    printf '[workspace]\n' > "$dest/Cargo.toml"
    printf '[package]\nname = "morpheus-cli"\n' > "$dest/morpheus-cli/Cargo.toml"
    printf '[package]\nname = "morpheus-runtime"\n' > "$dest/morpheus-runtime/Cargo.toml"
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
"#,
            argv_log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&stub_git, std::fs::Permissions::from_mode(0o755)).unwrap();

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let new_path = format!("{}:{orig_path}", stub_bin.display());
    let _env = EnvGuard::set(&[("PATH", &new_path)]);

    let cancel = AtomicBool::new(false);
    let remote_url = format!("{}/remote.git", root.display());

    // 1. Shallow fetch path: exercises `init`, `remote`, `fetch`, `checkout`.
    let fetch_cache = root.join("cache-fetch");
    let fetched = ensure_morpheus_source_checkout_from_url(
        &remote_url,
        &fetch_cache,
        "deadbeef1234",
        "0.2.0",
        Duration::from_secs(10),
        &cancel,
    )
    .expect("stub shallow fetch checkout succeeded");
    assert!(is_valid_morpheus_checkout(&fetched.root));

    // 2. Fallback clone path: exercises `init`, `remote`, `fetch` (fails) -> `clone`.
    let clone_cache = root.join("cache-clone");
    let cloned = ensure_morpheus_source_checkout_from_url(
        &remote_url,
        &clone_cache,
        "unknown",
        "0.2.0",
        Duration::from_secs(10),
        &cancel,
    )
    .expect("stub clone checkout succeeded");
    assert!(is_valid_morpheus_checkout(&cloned.root));

    drop(_env);

    let log_text = std::fs::read_to_string(&argv_log).expect("stub git log written");
    let calls: Vec<Vec<&str>> = log_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.split('\t').collect())
        .collect();
    assert!(
        calls.len() >= 5,
        "expected init/remote/fetch/checkout/clone invocations, got {calls:?}"
    );

    let mut seen_subcommands = HashSet::new();
    for argv in &calls {
        for pair in [
            ["-c", "core.hooksPath=/dev/null"],
            ["-c", "core.fsmonitor=false"],
            ["-c", "protocol.ext.allow=never"],
        ] {
            assert!(
                argv.windows(2).any(|w| w == pair),
                "git invocation missing {:?}: {:?}",
                pair,
                argv
            );
        }
        let mut idx = 0;
        while idx < argv.len() {
            if argv[idx] == "-c" || argv[idx] == "-C" {
                idx += 2;
            } else {
                seen_subcommands.insert(argv[idx]);
                break;
            }
        }
    }
    for required in ["init", "remote", "fetch", "checkout", "clone"] {
        assert!(
            seen_subcommands.contains(required),
            "missing stub git coverage for {required:?}; saw {seen_subcommands:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}
