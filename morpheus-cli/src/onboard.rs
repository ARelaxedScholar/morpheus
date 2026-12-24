//! Day-0 onboarding engine (`morpheus onboard`, `morpheus completions`),
//! workspace trust surface inspector (`/trust`), local LLM loopback probe,
//! persistent `0600 secrets.toml` key helper, and portable dotfiles exporter.
//!
//! Designed around three rules:
//! 1. Zero cold-start overhead: nothing here runs on background daemons or
//!    spawns external processes during normal startup.
//! 2. Agent-shaped (`MASTER_PLAN.md` §1.3): both the TUI `/onboard` + `/trust`
//!    surface and the CLI `morpheus onboard [--json]` command share these
//!    exact data structures.
//! 3. Zero hidden magic: privacy guarantees (0 telemetry, 0 cloud accounts,
//!    0 modified vendor configs), gated workspace files, permission posture,
//!    and portable dotfiles are surfaced explicitly with 1-step actions.

use crate::bench::{collect_absorb_inventory, AbsorbReport};
use crate::cli::{Cli, CompletionsArgs, OnboardArgs, ShellArg};
use crate::commands::CliError;
use crate::App;
use clap::CommandFactory;
use morpheus_runtime::{is_workspace_trusted, trust_workspace, SecretStore};
use serde::Serialize;
use serde_json::{json, Value};
use std::io::{IsTerminal, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Max entries returned per repo config subdirectory during trust inspection.
const MAX_TRUST_SUBDIR_ENTRIES: usize = 32;

/// Upper bound on raw directory entries visited per config subdirectory.
const MAX_TRUST_READDIR_SCAN: usize = 1024;

/// Upper bound on `.claude/settings.json` bytes inspected for repo hooks.
const MAX_CLAUDE_SETTINGS_INSPECT_BYTES: u64 = 256 * 1024;

/// Per-endpoint TCP connect budget for on-demand local LLM loopback probes.
const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_millis(60);

/// Tmux 1-line popup binding recommended during onboarding.
pub const TMUX_POPUP_SNIPPET: &str = r#"bind-key m display-popup -E -w 90% -h 90% "morpheus""#;

/// Neovim lazy.nvim plugin spec recommended during onboarding.
pub const NVIM_LAZY_SNIPPET: &str =
    r#"{ "ARelaxedScholar/morpheus", rtp = "editors/morpheus.nvim" }"#;

/// Starter prompt seeded into the composer when requested at the end of `/onboard`.
pub const STARTER_EXPLORE_PROMPT: &str =
    "Give me a concise map of this repository's architecture, key entry points, and how to run tests.";

/// Repo-scoped configuration files discovered in a workspace that are gated
/// on `morpheus trust` (or `/trust` inside the TUI).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct WorkspaceTrustSurface {
    pub trusted: bool,
    pub rules: Vec<String>,
    pub mcp_configs: Vec<String>,
    pub hooks: Vec<String>,
    pub profiles: Vec<String>,
    pub harnesses: Vec<String>,
    pub plugins: Vec<String>,
    pub commands: Vec<String>,
}

impl WorkspaceTrustSurface {
    /// Total repo-scoped configuration items found in this workspace.
    pub fn total_items(&self) -> usize {
        self.rules.len()
            + self.mcp_configs.len()
            + self.hooks.len()
            + self.profiles.len()
            + self.harnesses.len()
            + self.plugins.len()
            + self.commands.len()
    }

    /// Number of discovered repo items currently ignored because the workspace
    /// has not been trusted yet.
    pub fn gated_count(&self) -> usize {
        if self.trusted {
            0
        } else {
            self.total_items()
        }
    }

    /// Short representative labels (up to `max`) for compact status banners.
    pub fn concise_labels(&self, max: usize) -> Vec<String> {
        let mut out = Vec::new();
        for item in self
            .rules
            .iter()
            .chain(self.mcp_configs.iter())
            .chain(self.hooks.iter())
            .chain(self.profiles.iter())
            .chain(self.harnesses.iter())
            .chain(self.plugins.iter())
            .chain(self.commands.iter())
        {
            if out.len() >= max {
                break;
            }
            out.push(item.clone());
        }
        out
    }

    /// Human-readable summary suitable for `/trust` in the TUI and CLI output.
    pub fn format_report(&self, workspace: &Path) -> String {
        let mut lines = Vec::new();
        let status = if self.trusted {
            "trusted (repo-scoped configs active)"
        } else {
            "untrusted (repo-scoped configs gated)"
        };
        lines.push(format!("workspace  {}", workspace.display()));
        lines.push(format!("status     {status}"));

        if self.total_items() == 0 {
            lines.push(
                "discovered none (no repo-scoped rules, MCP, hooks, profiles, or plugins found)"
                    .to_string(),
            );
        } else {
            let push_group = |lines: &mut Vec<String>, label: &str, items: &[String]| {
                if !items.is_empty() {
                    lines.push(format!("{label:<10} {}", items.join(", ")));
                }
            };
            push_group(&mut lines, "rules", &self.rules);
            push_group(&mut lines, "mcp", &self.mcp_configs);
            push_group(&mut lines, "hooks", &self.hooks);
            push_group(&mut lines, "profiles", &self.profiles);
            push_group(&mut lines, "harnesses", &self.harnesses);
            push_group(&mut lines, "plugins", &self.plugins);
            push_group(&mut lines, "commands", &self.commands);
        }

        lines.push(String::new());
        if self.trusted {
            lines.push("Run `/trust revoke` (or `morpheus trust --revoke`) to untrust.".into());
        } else if self.total_items() > 0 {
            lines.push(format!(
                "{} repo item(s) currently gated. Run `/trust` (or `morpheus trust`) to enable them.",
                self.total_items()
            ));
        } else {
            lines.push(
                "Run `/trust` (or `morpheus trust`) if you add repo rules, MCP configs, or hooks later."
                    .into(),
            );
        }
        lines.join("\n")
    }

    pub fn to_json(&self, workspace: &Path) -> Value {
        json!({
            "workspace": workspace.display().to_string(),
            "trusted": self.trusted,
            "total_items": self.total_items(),
            "gated_count": self.gated_count(),
            "rules": self.rules,
            "mcp_configs": self.mcp_configs,
            "hooks": self.hooks,
            "profiles": self.profiles,
            "harnesses": self.harnesses,
            "plugins": self.plugins,
            "commands": self.commands,
        })
    }
}

fn contained_regular_file(workspace_canon: &Path, candidate: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(candidate) else {
        return false;
    };
    if !meta.file_type().is_symlink() && !meta.is_file() {
        return false;
    }
    let Ok(resolved) = std::fs::canonicalize(candidate) else {
        return false;
    };
    resolved.is_file() && resolved.starts_with(workspace_canon)
}

fn scan_matching_files(
    workspace: &Path,
    workspace_canon: &Path,
    rel_dir: &str,
    ext: &str,
) -> Vec<String> {
    let dir = workspace.join(rel_dir);
    let Ok(meta) = std::fs::symlink_metadata(&dir) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Vec::new();
    }
    let Ok(dir_canon) = std::fs::canonicalize(&dir) else {
        return Vec::new();
    };
    if !dir_canon.starts_with(workspace_canon) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten().take(MAX_TRUST_READDIR_SCAN) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some(ext)
            && contained_regular_file(workspace_canon, &path)
        {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                found.push(format!("{rel_dir}/{name}"));
            }
        }
    }
    found.sort();
    found.truncate(MAX_TRUST_SUBDIR_ENTRIES);
    found
}

fn scan_plugin_manifests(workspace: &Path, workspace_canon: &Path) -> Vec<String> {
    let dir = workspace.join(".morpheus/plugins");
    let Ok(meta) = std::fs::symlink_metadata(&dir) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Vec::new();
    }
    let Ok(dir_canon) = std::fs::canonicalize(&dir) else {
        return Vec::new();
    };
    if !dir_canon.starts_with(workspace_canon) {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten().take(MAX_TRUST_READDIR_SCAN) {
        let path = entry.path();
        let Ok(emeta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if emeta.file_type().is_symlink() {
            continue;
        }
        if emeta.is_file()
            && path.extension().and_then(|e| e.to_str()) == Some("toml")
            && contained_regular_file(workspace_canon, &path)
        {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                found.push(format!(".morpheus/plugins/{name}"));
            }
        } else if emeta.is_dir() {
            let nested = path.join("plugin.toml");
            if contained_regular_file(workspace_canon, &nested) {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    found.push(format!(".morpheus/plugins/{name}/plugin.toml"));
                }
            }
        }
    }
    found.sort();
    found.truncate(MAX_TRUST_SUBDIR_ENTRIES);
    found
}

/// Fast, bounded, read-only scan of repo-scoped files affected by workspace trust.
pub fn inspect_workspace_trust_surface(workspace: &Path) -> WorkspaceTrustSurface {
    let trusted = is_workspace_trusted(workspace);
    let canon = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());

    const RULE_CANDIDATES: &[&str] = &[
        "AGENTS.md",
        "AGENTS.local.md",
        "CLAUDE.md",
        "CLAUDE.local.md",
        ".claude/CLAUDE.md",
        "GEMINI.md",
        ".cursorrules",
        ".github/copilot-instructions.md",
    ];
    let rules = RULE_CANDIDATES
        .iter()
        .filter(|rel| contained_regular_file(&canon, &workspace.join(rel)))
        .map(|s| (*s).to_string())
        .collect();

    const MCP_CANDIDATES: &[&str] = &[
        ".mcp.json",
        ".morpheus/mcp.toml",
        ".morpheus/mcp.json",
        ".cursor/mcp.json",
        ".vscode/mcp.json",
    ];
    let mcp_configs = MCP_CANDIDATES
        .iter()
        .filter(|rel| contained_regular_file(&canon, &workspace.join(rel)))
        .map(|s| (*s).to_string())
        .collect();

    let mut hooks = Vec::new();
    for rel in [".agents/hooks.json", ".morpheus/hooks.json"] {
        if contained_regular_file(&canon, &workspace.join(rel)) {
            hooks.push(rel.to_string());
        }
    }
    let claude_settings = workspace.join(".claude/settings.json");
    if contained_regular_file(&canon, &claude_settings)
        && claude_settings_declares_hooks(&claude_settings)
    {
        hooks.push(".claude/settings.json".to_string());
    }

    let mut profiles = scan_matching_files(workspace, &canon, ".morpheus/profiles", "toml");
    profiles.extend(scan_matching_files(workspace, &canon, "profiles", "toml"));

    let harnesses = scan_matching_files(workspace, &canon, ".morpheus/harnesses", "toml");
    let plugins = scan_plugin_manifests(workspace, &canon);

    let mut commands = scan_matching_files(workspace, &canon, ".morpheus/commands", "md");
    commands.extend(scan_matching_files(
        workspace,
        &canon,
        ".claude/commands",
        "md",
    ));

    WorkspaceTrustSurface {
        trusted,
        rules,
        mcp_configs,
        hooks,
        profiles,
        harnesses,
        plugins,
        commands,
    }
}

/// Result of an on-demand local LLM loopback reachability probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LocalEndpointProbe {
    pub label: &'static str,
    pub provider: &'static str,
    pub base_url: String,
    pub default_model: &'static str,
    pub reachable: bool,
}

fn claude_settings_declares_hooks(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if meta.len() > MAX_CLAUDE_SETTINGS_INSPECT_BYTES {
        return false;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = String::new();
    if file
        .take(MAX_CLAUDE_SETTINGS_INSPECT_BYTES + 1)
        .read_to_string(&mut buf)
        .is_err()
        || buf.len() as u64 > MAX_CLAUDE_SETTINGS_INSPECT_BYTES
    {
        return false;
    }
    serde_json::from_str::<Value>(&buf)
        .ok()
        .and_then(|v| v.get("hooks").cloned())
        .is_some_and(|h| !h.is_null())
}

/// Strictly local-loopback TCP probe (`127.0.0.0/8`, `::1`, or `localhost`).
///
/// Never invokes OS DNS resolution (`getaddrinfo`) and never opens sockets to
/// non-loopback remote addresses, guaranteeing zero external network egress and
/// deterministic <= `LOCAL_PROBE_TIMEOUT` latency even on offline machines.
fn tcp_origin_reachable(url: &str, timeout: Duration) -> bool {
    let (default_port, rest) = if let Some(r) = url.strip_prefix("https://") {
        (443u16, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (80u16, r)
    } else {
        (11434u16, url)
    };
    let authority = rest.split('/').next().unwrap_or(rest).trim();
    if authority.is_empty() {
        return false;
    }
    let (host, port) = if let Some(after) = authority.strip_prefix('[') {
        let Some((h, tail)) = after.split_once(']') else {
            return false;
        };
        let p = match tail.strip_prefix(':') {
            Some(port_str) => {
                let Ok(parsed) = port_str.parse::<u16>() else {
                    return false;
                };
                parsed
            }
            None if tail.is_empty() => default_port,
            None => return false,
        };
        (h, p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let Ok(p) = p_str.parse::<u16>() else {
            return false;
        };
        (h, p)
    } else {
        (authority, default_port)
    };
    if port == 0 {
        return false;
    }

    let mut candidates: Vec<SocketAddr> = Vec::with_capacity(2);
    if host.eq_ignore_ascii_case("localhost") {
        candidates.push(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port));
        candidates.push(SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port));
    } else if let Ok(ip) = host.parse::<IpAddr>() {
        let target_ip = match ip {
            IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
            other if other.is_loopback() => other,
            _ => return false,
        };
        candidates.push(SocketAddr::new(target_ip, port));
    } else {
        return false;
    }

    for addr in candidates {
        if TcpStream::connect_timeout(&addr, timeout).is_ok() {
            return true;
        }
    }
    false
}

/// Normalize `OLLAMA_HOST` (including `0.0.0.0`, `[::]`, `:11434`, or bare host/IP
/// without scheme or port) into a loopback `http(s)://...` URL, rejecting
/// non-loopback remote hosts so local probing never egresses off-machine.
fn resolve_local_ollama_probe_url(raw_env: Option<&str>) -> String {
    let default_url = "http://127.0.0.1:11434".to_string();
    let Some(trimmed) = raw_env.map(str::trim).filter(|s| !s.is_empty()) else {
        return default_url;
    };
    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        ("http", r)
    } else {
        ("http", trimmed)
    };
    let authority = rest.split('/').next().unwrap_or(rest).trim();
    if authority.is_empty() {
        return default_url;
    }
    if let Some(port_str) = authority.strip_prefix(':') {
        if let Ok(port) = port_str.parse::<u16>() {
            if port > 0 {
                return format!("{scheme}://127.0.0.1:{port}");
            }
        }
        return default_url;
    }
    let (host, port) = if let Some(after) = authority.strip_prefix('[') {
        let Some((h, tail)) = after.split_once(']') else {
            return default_url;
        };
        let p = tail
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(11434);
        (h, p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let Ok(p) = p_str.parse::<u16>() else {
            return default_url;
        };
        (h, p)
    } else {
        (authority, 11434)
    };
    if port == 0 {
        return default_url;
    }
    if host.eq_ignore_ascii_case("localhost") {
        return format!("{scheme}://localhost:{port}");
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) if v4.is_unspecified() => format!("{scheme}://127.0.0.1:{port}"),
        Ok(IpAddr::V6(v6)) if v6.is_unspecified() => format!("{scheme}://[::1]:{port}"),
        Ok(IpAddr::V4(v4)) if v4.is_loopback() => format!("{scheme}://{v4}:{port}"),
        Ok(IpAddr::V6(v6)) if v6.is_loopback() => format!("{scheme}://[{v6}]:{port}"),
        _ => default_url,
    }
}

/// Probe common local inference servers (`Ollama`, `LM Studio`, `vLLM`, `llama.cpp`).
/// Only invoked on explicit user action (`/onboard` `[o]` or `--probe-local`).
pub fn probe_local_llm_endpoints() -> Vec<LocalEndpointProbe> {
    let ollama_env = std::env::var("OLLAMA_HOST").ok();
    let ollama_url = resolve_local_ollama_probe_url(ollama_env.as_deref());

    let targets: [(&'static str, &'static str, String, &'static str); 4] = [
        ("Ollama", "ollama", ollama_url, "llama3.2"),
        (
            "LM Studio",
            "openai",
            "http://127.0.0.1:1234/v1".to_string(),
            "local-model",
        ),
        (
            "vLLM / SGLang",
            "openai",
            "http://127.0.0.1:8000/v1".to_string(),
            "local-model",
        ),
        (
            "llama.cpp",
            "openai",
            "http://127.0.0.1:8080/v1".to_string(),
            "local-model",
        ),
    ];

    targets
        .into_iter()
        .map(|(label, provider, base_url, default_model)| {
            let reachable = tcp_origin_reachable(&base_url, LOCAL_PROBE_TIMEOUT);
            LocalEndpointProbe {
                label,
                provider,
                base_url,
                default_model,
                reachable,
            }
        })
        .collect()
}

/// Normalize pasted API key input (`export KEY="val"`, `KEY='val'`, quotes) and
/// reject empty, control-character, or whitespace-containing values without ever
/// echoing the raw secret in error messages.
pub fn normalize_api_key_input<'a>(env_key: &str, raw_value: &'a str) -> Result<&'a str, String> {
    let mut s = raw_value.trim();
    if let Some(after_export) = s.strip_prefix("export ") {
        s = after_export.trim_start();
    }
    if let Some((lhs, rhs)) = s.split_once('=') {
        if lhs.trim() == env_key {
            s = rhs.trim();
        }
    }
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s = s[1..s.len() - 1].trim();
    }
    if s.is_empty() {
        return Err(format!("{env_key} unchanged (empty input)"));
    }
    if s.bytes()
        .any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
    {
        return Err(format!(
            "invalid {env_key}: key must be a single token with no whitespace or control characters"
        ));
    }
    Ok(s)
}

/// Save a provider API key atomically into `0600 ~/.config/morpheus/secrets.toml`
/// first, and only update the active process environment after validation and
/// persistence succeed so failed writes never poison `std::env`.
pub fn save_persistent_api_key(env_key: &str, raw_value: &str) -> Result<PathBuf, String> {
    morpheus_runtime::secrets::validate_env(env_key).map_err(|e| e.to_string())?;
    let cleaned = normalize_api_key_input(env_key, raw_value)?;
    let mut store = SecretStore::load().map_err(|e| e.to_string())?;
    store.set(env_key, cleaned).map_err(|e| e.to_string())?;
    let saved_path = store.save().map_err(|e| e.to_string())?;
    std::env::set_var(env_key, cleaned);
    Ok(saved_path)
}

/// User config directory (`$XDG_CONFIG_HOME/morpheus` or `~/.config/morpheus`).
pub fn morpheus_config_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(xdg).join("morpheus"));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join(".config").join("morpheus"))
}

#[derive(Debug, Clone, Serialize)]
pub struct DotfileEntry {
    pub relative_path: String,
    pub exists: bool,
    pub kind: &'static str,
    pub purpose: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct PortableDotfilesReport {
    pub config_dir: String,
    pub portable_entries: Vec<DotfileEntry>,
    pub machine_private_entries: Vec<DotfileEntry>,
    pub gitignore_snippet: String,
}

/// Build a multi-machine dotfiles portability inventory for `~/.config/morpheus/`.
/// Explicitly separates portable plain-text preferences from `0600` secrets and
/// machine-local state so users can sync across machines via Git/stow/chezmoi/Nix
/// with zero cloud sync servers.
pub fn collect_dotfiles_report() -> PortableDotfilesReport {
    let dir = morpheus_config_dir().unwrap_or_else(|| PathBuf::from("~/.config/morpheus"));
    let portable_specs: &[(&str, &'static str, &'static str)] = &[
        (
            "models.toml",
            "file",
            "Custom BYOK and local LLM model catalog",
        ),
        (
            "team.toml",
            "file",
            "Default orchestrator supervisor/implementer/reviewer roster",
        ),
        (
            "keybindings.toml",
            "file",
            "Custom global keyboard shortcuts",
        ),
        ("hooks.json", "file", "User-level lifecycle hooks"),
        ("mcp.toml", "file", "User-level MCP server definitions"),
        ("AGENTS.md", "file", "Global personal agent instructions"),
        (
            "rules",
            "dir",
            "Additional global personal rule markdown files",
        ),
        ("themes", "dir", "Custom TOML TUI color palettes"),
        (
            "harnesses",
            "dir",
            "Declarative custom ACP/CLI harness manifests",
        ),
    ];
    let private_specs: &[(&str, &'static str, &'static str)] = &[
        (
            "secrets.toml",
            "file",
            "0600 provider API keys (NEVER commit to Git)",
        ),
        (
            "trusted-workspaces.toml",
            "file",
            "Machine-local trusted workspace paths",
        ),
        (
            "auth_epochs.json",
            "file",
            "Local CLI sign-in epoch counters",
        ),
        (
            "prefs.json",
            "file",
            "Last active model, theme, and per-repo composer drafts",
        ),
        ("history.jsonl", "file", "Local prompt history ring"),
    ];

    let portable_entries = portable_specs
        .iter()
        .map(|(rel, kind, purpose)| DotfileEntry {
            relative_path: (*rel).to_string(),
            exists: dir.join(rel).exists(),
            kind,
            purpose,
        })
        .collect();

    let machine_private_entries = private_specs
        .iter()
        .map(|(rel, kind, purpose)| DotfileEntry {
            relative_path: (*rel).to_string(),
            exists: dir.join(rel).exists(),
            kind,
            purpose,
        })
        .collect();

    let gitignore_snippet = [
        "# ~/.config/morpheus/.gitignore (safe multi-machine dotfiles sync)",
        "secrets.toml",
        ".secrets.toml.tmp.*",
        "trusted-workspaces.toml",
        ".trusted-workspaces.toml.tmp.*",
        "auth_epochs.json",
        "history.jsonl",
        "prefs.json",
        "prefs.json.tmp.*",
    ]
    .join("\n");

    PortableDotfilesReport {
        config_dir: dir.display().to_string(),
        portable_entries,
        machine_private_entries,
        gitignore_snippet,
    }
}

/// Detect the user's primary login shell (`zsh`, `bash`, or `fish`).
pub fn detect_user_shell() -> &'static str {
    let raw = std::env::var("SHELL").unwrap_or_default();
    if raw.ends_with("fish") {
        "fish"
    } else if raw.ends_with("bash") {
        "bash"
    } else {
        "zsh"
    }
}

/// Exact 1-line shell completion install command for `shell`.
pub fn shell_completion_install_hint(shell: &str) -> &'static str {
    match shell {
        "fish" => "morpheus completions fish > ~/.config/fish/completions/morpheus.fish",
        "bash" => {
            "mkdir -p ~/.local/share/bash-completion/completions && morpheus completions bash > ~/.local/share/bash-completion/completions/morpheus"
        }
        _ => "mkdir -p ~/.zfunc && morpheus completions zsh > ~/.zfunc/_morpheus",
    }
}

/// Install hint for an external coding harness binary when not found on `PATH`.
pub fn harness_install_hint(harness: &str) -> &'static str {
    match harness {
        "claude" => "npm install -g @anthropic-ai/claude-code  (then `/login claude`)",
        "codex" => "npm install -g @openai/codex  (then `/login codex`)",
        "opencode" => "curl -fsSL https://opencode.ai/install | bash",
        "pi" => "npm install -g @mariozechner/pi-coding-agent",
        "agy" => "install Antigravity CLI (`agy`) on PATH, then `/login agy`",
        "ollama" => "https://ollama.com/download  (then `ollama serve`)",
        _ => "add binary to PATH or register via `/harness add`",
    }
}

fn format_dotfiles_human(app: &App, report: &PortableDotfilesReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{} {}\n",
        app.theme.section("morpheus portable dotfiles"),
        app.theme.dim(&report.config_dir)
    ));
    out.push_str(&format!(
        "{}\n\n",
        app.theme.dim("Sync plain-text preferences across machines via Git/stow/chezmoi/Nix (zero cloud servers).")
    ));
    out.push_str(&format!("{}\n", app.theme.teal("Track in dotfiles:")));
    for item in &report.portable_entries {
        let mark = if item.exists {
            app.theme.green("✓")
        } else {
            app.theme.dim("·")
        };
        let state = if item.exists { "present" } else { "optional" };
        out.push_str(&format!(
            "  {mark} {:<20} {:<9} {}\n",
            item.relative_path,
            state,
            app.theme.dim(item.purpose)
        ));
    }
    out.push_str(&format!(
        "\n{}\n",
        app.theme.amber("Keep machine-private (never commit):")
    ));
    for item in &report.machine_private_entries {
        let mark = if item.exists {
            app.theme.amber("!")
        } else {
            app.theme.dim("·")
        };
        out.push_str(&format!(
            "  {mark} {:<24} {}\n",
            item.relative_path,
            app.theme.dim(item.purpose)
        ));
    }
    out.push_str(&format!(
        "\n{}\n{}\n",
        app.theme.teal("Recommended ~/.config/morpheus/.gitignore:"),
        report.gitignore_snippet
    ));
    out
}

fn build_remediations(
    absorb: &AbsorbReport,
    trust: &WorkspaceTrustSurface,
    local_probes: &[LocalEndpointProbe],
) -> Vec<String> {
    let mut steps = Vec::new();
    let any_auth_ready =
        absorb.harnesses.iter().any(|h| h.auth_ready) || local_probes.iter().any(|p| p.reachable);

    if !any_auth_ready {
        let installed_unauthed: Vec<&str> = absorb
            .harnesses
            .iter()
            .filter(|h| !h.builtin && h.installed && !h.auth_ready)
            .map(|h| h.name.as_str())
            .collect();
        if !installed_unauthed.is_empty() {
            steps.push(format!(
                "Sign into installed CLI(s) ({}) inside Morpheus with `/auth` or `/login {}`.",
                installed_unauthed.join(", "),
                installed_unauthed[0]
            ));
        }
        steps.push(
            "Save a persistent BYOK key (`0600 secrets.toml`): `morpheus secrets set ANTHROPIC_API_KEY` (or OPENAI_API_KEY / GEMINI_API_KEY / DEEPSEEK_API_KEY), or press `Enter` inside `morpheus onboard`."
                .to_string(),
        );
        steps.push(
            "Or run a local LLM (`ollama serve`) and launch `morpheus --provider ollama`."
                .to_string(),
        );
    }

    if trust.gated_count() > 0 {
        steps.push(format!(
            "Enable {} gated repo config(s) ({}) with `morpheus trust` (or `/trust` in the TUI).",
            trust.gated_count(),
            trust.concise_labels(3).join(", ")
        ));
    }

    let shell = detect_user_shell();
    steps.push(format!(
        "Install {shell} tab-completions: `{}`",
        shell_completion_install_hint(shell)
    ));
    steps
}

fn format_onboard_human(
    app: &App,
    absorb: &AbsorbReport,
    trust: &WorkspaceTrustSurface,
    local_probes: &[LocalEndpointProbe],
    remediations: &[String],
    trusted_now: Option<&Path>,
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "{} {}\n",
        app.theme.section("morpheus onboard"),
        app.theme
            .dim(format!("absorbed in {:.1}ms", absorb.absorption_ms))
    ));
    out.push_str(&format!(
        "  {} 100% local single-binary Rust control plane · 0 telemetry · 0 cloud account · 0 vendor configs modified\n",
        app.theme.green("✓")
    ));
    if let Some(cfg) = trusted_now {
        out.push_str(&format!(
            "  {} Workspace trusted ({})\n",
            app.theme.green("✓"),
            cfg.display()
        ));
    }

    out.push_str(&format!(
        "\n{}\n",
        app.theme.teal("1. Agent Backends & Keys")
    ));
    for h in &absorb.harnesses {
        let (glyph, state_str) = if h.auth_ready {
            (app.theme.green("✓"), h.auth_detail.clone())
        } else if h.installed {
            (
                app.theme.amber("!"),
                format!(
                    "{} -> run `/login {}` inside `morpheus`",
                    h.auth_detail, h.name
                ),
            )
        } else {
            (
                app.theme.dim("·"),
                format!("not on PATH · {}", harness_install_hint(&h.name)),
            )
        };
        out.push_str(&format!("  {glyph} {:<12} {state_str}\n", h.name));
    }
    for probe in local_probes {
        let (glyph, detail) = if probe.reachable {
            (
                app.theme.green("✓"),
                format!(
                    "reachable at {} (`--provider {}`)",
                    probe.base_url, probe.provider
                ),
            )
        } else {
            (
                app.theme.dim("·"),
                format!("not listening at {}", probe.base_url),
            )
        };
        out.push_str(&format!("  {glyph} {:<12} {detail}\n", probe.label));
    }

    out.push_str(&format!(
        "\n{}\n",
        app.theme.teal("2. Workspace Trust & Absorbed Assets")
    ));
    let trust_badge = if trust.trusted {
        app.theme.green("trusted")
    } else if trust.gated_count() > 0 {
        app.theme.amber(format!(
            "untrusted ({} repo item(s) gated: {})",
            trust.gated_count(),
            trust.concise_labels(4).join(", ")
        ))
    } else {
        app.theme
            .dim("untrusted (0 gated repo configs in this directory)")
    };
    out.push_str(&format!("  trust        {trust_badge}\n"));
    out.push_str(&format!(
        "  absorbed     {} active rule(s) · {} skill(s) · {} MCP server(s) · {} session(s)\n",
        absorb.rules.total_active,
        absorb.skills.total,
        absorb.mcp.servers_total,
        absorb.sessions.total
    ));

    out.push_str(&format!(
        "\n{}\n",
        app.theme.teal("3. Key Workflows Inside `morpheus`")
    ));
    out.push_str("  Ctrl+P       Mid-thread model & harness hotswap (13 ms SHA-256 handoff)\n");
    out.push_str("  /resume      Search 10k+ sessions across Claude, Codex, AGY, Pi & Morpheus\n");
    out.push_str(
        "  /undo        Reversible per-turn Git snapshots (never touches HEAD or index)\n",
    );
    out.push_str(
        "  Ctrl+G       Calm one-pane team orchestration (`Alt+A` monitor, `/ask` side-thread)\n",
    );
    out.push_str(
        "  /trust       Inspect & enable repo-scoped rules, MCP, hooks, and profiles live\n",
    );

    out.push_str(&format!(
        "\n{}\n",
        app.theme.teal("4. Shell, Tmux, Neovim & Dotfiles")
    ));
    let shell = detect_user_shell();
    out.push_str(&format!(
        "  completions  {}\n",
        shell_completion_install_hint(shell)
    ));
    out.push_str(&format!("  tmux popup   {TMUX_POPUP_SNIPPET}\n"));
    out.push_str(&format!("  neovim       {NVIM_LAZY_SNIPPET}\n"));
    out.push_str("  dotfiles     morpheus onboard --export-dotfiles\n");

    if !remediations.is_empty() {
        out.push_str(&format!("\n{}\n", app.theme.teal("Recommended Next Steps")));
        for (idx, step) in remediations.iter().enumerate() {
            out.push_str(&format!("  {}. {step}\n", idx + 1));
        }
    }
    out.push_str(&format!(
        "\nLaunch interactive guided setup anytime with {} (or {} inside the TUI).\n",
        app.theme.teal("morpheus onboard"),
        app.theme.teal("/onboard")
    ));
    out
}

/// Entry point for `morpheus onboard`.
pub fn cmd_onboard(app: &App, args: OnboardArgs) -> Result<i32, CliError> {
    let trusted_now = if args.trust {
        Some(trust_workspace(&app.dir)?)
    } else {
        None
    };

    if args.export_dotfiles {
        let report = collect_dotfiles_report();
        if app.json {
            app.emit(
                "",
                json!({
                    "status": "ok",
                    "dotfiles": report,
                }),
            );
        } else {
            let human = format_dotfiles_human(app, &report);
            app.emit(human.trim_end(), Value::Null);
        }
        return Ok(0);
    }

    let interactive_tty = !app.json
        && !args.check
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal();
    if interactive_tty {
        return crate::tui::run_with_onboard(app, None, None, None, None, true);
    }

    let host = crate::sanitize_segment(&crate::host_name(), "local");
    let absorb = collect_absorb_inventory(&app.dir, &host);
    let trust = inspect_workspace_trust_surface(&app.dir);
    let local_probes = if args.probe_local {
        probe_local_llm_endpoints()
    } else {
        Vec::new()
    };
    let remediations = build_remediations(&absorb, &trust, &local_probes);
    let any_ready =
        absorb.harnesses.iter().any(|h| h.auth_ready) || local_probes.iter().any(|p| p.reachable);
    let shell = detect_user_shell();

    if app.json {
        app.emit(
            "",
            json!({
                "status": "ok",
                "ready": any_ready,
                "privacy": {
                    "local_first": true,
                    "telemetry": false,
                    "cloud_account_required": false,
                    "vendor_configs_modified": 0,
                },
                "workspace": app.dir.display().to_string(),
                "trust": trust.to_json(&app.dir),
                "absorption_ms": absorb.absorption_ms,
                "ready_provider_keys": absorb.ready_provider_keys,
                "harnesses": absorb.harnesses,
                "local_endpoints": local_probes,
                "absorbed": {
                    "rules_active": absorb.rules.total_active,
                    "skills_total": absorb.skills.total,
                    "mcp_servers": absorb.mcp.servers_total,
                    "sessions_total": absorb.sessions.total,
                },
                "integrations": {
                    "detected_shell": shell,
                    "completions_install": shell_completion_install_hint(shell),
                    "tmux_popup": TMUX_POPUP_SNIPPET,
                    "neovim_lazy": NVIM_LAZY_SNIPPET,
                    "dotfiles_cmd": "morpheus onboard --export-dotfiles",
                },
                "remediations": remediations,
            }),
        );
    } else {
        let human = format_onboard_human(
            app,
            &absorb,
            &trust,
            &local_probes,
            &remediations,
            trusted_now.as_deref(),
        );
        app.emit(human.trim_end(), Value::Null);
    }

    Ok(0)
}

// ---------------------------------------------------------------------------
// Zero-dependency shell completion generator (`morpheus completions <shell>`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct SubcmdSpec {
    name: String,
    about: String,
    flags: Vec<(String, String)>,
    subcommands: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
struct GlobalFlagSpec {
    flag: String,
    desc: String,
    takes_value: bool,
}

fn sanitize_desc(raw: &str) -> String {
    raw.lines()
        .next()
        .unwrap_or("")
        .replace(['\'', '"', '`', '[', ']', '\\', ':', '$'], "")
        .trim()
        .to_string()
}

fn collect_cli_completion_tree() -> (Vec<GlobalFlagSpec>, Vec<SubcmdSpec>) {
    let root = Cli::command();
    let mut global_flags = Vec::new();
    for arg in root.get_arguments() {
        if arg.is_hide_set() {
            continue;
        }
        let takes_value = arg.get_num_args().is_some_and(|n| n.takes_values());
        let desc = arg
            .get_help()
            .map(|h| sanitize_desc(&h.to_string()))
            .unwrap_or_default();
        if let Some(long) = arg.get_long() {
            global_flags.push(GlobalFlagSpec {
                flag: format!("--{long}"),
                desc: desc.clone(),
                takes_value,
            });
        }
        if let Some(short) = arg.get_short() {
            global_flags.push(GlobalFlagSpec {
                flag: format!("-{short}"),
                desc,
                takes_value,
            });
        }
    }

    let mut subcmds = Vec::new();
    for sub in root.get_subcommands() {
        if sub.is_hide_set() {
            continue;
        }
        let name = sub.get_name().to_string();
        let about = sub
            .get_about()
            .map(|h| sanitize_desc(&h.to_string()))
            .unwrap_or_default();
        let mut flags = Vec::new();
        for arg in sub.get_arguments() {
            if arg.is_hide_set() {
                continue;
            }
            let desc = arg
                .get_help()
                .map(|h| sanitize_desc(&h.to_string()))
                .unwrap_or_default();
            if let Some(long) = arg.get_long() {
                flags.push((format!("--{long}"), desc));
            }
        }
        let mut nested = Vec::new();
        for child in sub.get_subcommands() {
            if child.is_hide_set() {
                continue;
            }
            let child_about = child
                .get_about()
                .map(|h| sanitize_desc(&h.to_string()))
                .unwrap_or_default();
            nested.push((child.get_name().to_string(), child_about));
        }
        subcmds.push(SubcmdSpec {
            name,
            about,
            flags,
            subcommands: nested,
        });
    }
    (global_flags, subcmds)
}

/// Generate shell completion script text for `shell` directly from `Cli::command()`.
pub fn generate_completion_script(shell: ShellArg) -> String {
    let (global_flags, subcmds) = collect_cli_completion_tree();
    match shell {
        ShellArg::Bash => render_bash_completions(&global_flags, &subcmds),
        ShellArg::Zsh => render_zsh_completions(&global_flags, &subcmds),
        ShellArg::Fish => render_fish_completions(&global_flags, &subcmds),
    }
}

fn render_bash_completions(global_flags: &[GlobalFlagSpec], subcmds: &[SubcmdSpec]) -> String {
    let top_words: Vec<&str> = subcmds
        .iter()
        .map(|s| s.name.as_str())
        .chain(global_flags.iter().map(|g| g.flag.as_str()))
        .collect();
    let value_taking_globals: Vec<&str> = global_flags
        .iter()
        .filter(|g| g.takes_value)
        .map(|g| g.flag.as_str())
        .collect();
    let value_pattern = if value_taking_globals.is_empty() {
        "--dir|--tab|--theme|--permission|--sandbox".to_string()
    } else {
        value_taking_globals.join("|")
    };
    let mut out = String::new();
    out.push_str("# bash completion for morpheus\n");
    out.push_str("_morpheus_completions() {\n");
    out.push_str("  local cur prev cmd\n");
    out.push_str("  COMPREPLY=()\n");
    out.push_str("  cur=\"${COMP_WORDS[COMP_CWORD]}\"\n");
    out.push_str("  prev=\"${COMP_WORDS[COMP_CWORD-1]}\"\n");
    out.push_str("  cmd=\"\"\n");
    out.push_str("  for ((i=1; i < COMP_CWORD; i++)); do\n");
    out.push_str("    case \"${COMP_WORDS[i]}\" in\n");
    out.push_str(&format!("      {value_pattern}) ((i++)) ;;\n"));
    out.push_str("      -*) ;;\n");
    out.push_str("      *) cmd=\"${COMP_WORDS[i]}\"; break ;;\n");
    out.push_str("    esac\n");
    out.push_str("  done\n\n");
    out.push_str("  case \"$prev\" in\n");
    out.push_str("    --permission) COMPREPLY=( $(compgen -W \"reject ask allow\" -- \"$cur\") ); return 0 ;;\n");
    out.push_str(
        "    --sandbox) COMPREPLY=( $(compgen -W \"off auto strict\" -- \"$cur\") ); return 0 ;;\n",
    );
    out.push_str("    --theme) COMPREPLY=( $(compgen -W \"morpheus tokyo-night catppuccin-mocha gruvbox nord transparent\" -- \"$cur\") ); return 0 ;;\n");
    out.push_str(
        "    completions) COMPREPLY=( $(compgen -W \"bash zsh fish\" -- \"$cur\") ); return 0 ;;\n",
    );
    out.push_str("  esac\n\n");
    out.push_str("  if [[ -z \"$cmd\" ]]; then\n");
    out.push_str(&format!(
        "    COMPREPLY=( $(compgen -W \"{}\" -- \"$cur\") )\n",
        top_words.join(" ")
    ));
    out.push_str("    return 0\n");
    out.push_str("  fi\n\n");
    out.push_str("  case \"$cmd\" in\n");
    for sub in subcmds {
        let mut words: Vec<&str> = sub
            .subcommands
            .iter()
            .map(|(n, _)| n.as_str())
            .chain(sub.flags.iter().map(|(f, _)| f.as_str()))
            .chain(global_flags.iter().map(|g| g.flag.as_str()))
            .collect();
        if sub.name == "completions" {
            words.extend(["bash", "zsh", "fish"]);
        }
        out.push_str(&format!(
            "    {}) COMPREPLY=( $(compgen -W \"{}\" -- \"$cur\") ) ;;\n",
            sub.name,
            words.join(" ")
        ));
    }
    out.push_str("  esac\n");
    out.push_str("}\n");
    out.push_str("complete -F _morpheus_completions morpheus\n");
    out
}

fn render_zsh_completions(global_flags: &[GlobalFlagSpec], subcmds: &[SubcmdSpec]) -> String {
    let value_taking_globals: Vec<&str> = global_flags
        .iter()
        .filter(|g| g.takes_value)
        .map(|g| g.flag.as_str())
        .collect();
    let value_pattern = if value_taking_globals.is_empty() {
        "--dir|--tab|--theme|--permission|--sandbox".to_string()
    } else {
        value_taking_globals.join("|")
    };
    let mut out = String::new();
    out.push_str("#compdef morpheus\n\n");
    out.push_str("_morpheus() {\n");
    out.push_str("  local -a commands global_opts\n");
    out.push_str("  local cmd=\"\" i=2\n");
    out.push_str("  global_opts=(\n");
    for g in global_flags {
        if g.flag.starts_with("--") {
            out.push_str(&format!("    '{}[{}]'\n", g.flag, g.desc));
        }
    }
    out.push_str("  )\n");
    out.push_str("  commands=(\n");
    for sub in subcmds {
        out.push_str(&format!("    '{}:{}'\n", sub.name, sub.about));
    }
    out.push_str("  )\n\n");
    out.push_str("  while (( i < CURRENT )); do\n");
    out.push_str("    case \"${words[i]}\" in\n");
    out.push_str(&format!("      {value_pattern}) (( i += 2 )) ;;\n"));
    out.push_str("      -*) (( i += 1 )) ;;\n");
    out.push_str("      *) cmd=\"${words[i]}\"; break ;;\n");
    out.push_str("    esac\n");
    out.push_str("  done\n\n");
    out.push_str("  if [[ -z \"$cmd\" ]]; then\n");
    out.push_str("    _describe -t commands 'morpheus command' commands\n");
    out.push_str("    _arguments $global_opts\n");
    out.push_str("    return\n");
    out.push_str("  fi\n\n");
    out.push_str("  case \"$cmd\" in\n");
    for sub in subcmds {
        if sub.subcommands.is_empty() && sub.flags.is_empty() && sub.name != "completions" {
            continue;
        }
        out.push_str(&format!("    {})\n", sub.name));
        if sub.name == "completions" {
            out.push_str("      _values 'shell' bash zsh fish\n");
        } else if !sub.subcommands.is_empty() {
            out.push_str("      local -a subcmds\n      subcmds=(\n");
            for (child, desc) in &sub.subcommands {
                out.push_str(&format!("        '{child}:{desc}'\n"));
            }
            out.push_str("      )\n      _describe -t subcmds 'subcommand' subcmds\n");
        }
        if !sub.flags.is_empty() {
            out.push_str("      _arguments \\\n");
            for (idx, (flag, desc)) in sub.flags.iter().enumerate() {
                let suffix = if idx + 1 == sub.flags.len() {
                    ""
                } else {
                    " \\"
                };
                out.push_str(&format!("        '{flag}[{desc}]'{suffix}\n"));
            }
        }
        out.push_str("      ;;\n");
    }
    out.push_str("  esac\n");
    out.push_str("}\n\n");
    out.push_str("_morpheus \"$@\"\n");
    out
}

fn render_fish_completions(global_flags: &[GlobalFlagSpec], subcmds: &[SubcmdSpec]) -> String {
    let mut out = String::new();
    out.push_str("# fish completion for morpheus\n");
    for g in global_flags {
        if let Some(long) = g.flag.strip_prefix("--") {
            out.push_str(&format!("complete -c morpheus -l {long} -d '{}'\n", g.desc));
        }
    }
    for sub in subcmds {
        out.push_str(&format!(
            "complete -c morpheus -n '__fish_use_subcommand' -a '{}' -d '{}'\n",
            sub.name, sub.about
        ));
        if sub.name == "completions" {
            for sh in ["bash", "zsh", "fish"] {
                out.push_str(&format!(
                    "complete -c morpheus -n '__fish_seen_subcommand_from completions' -a '{sh}'\n"
                ));
            }
        }
        for (child, desc) in &sub.subcommands {
            out.push_str(&format!(
                "complete -c morpheus -n '__fish_seen_subcommand_from {}' -a '{child}' -d '{desc}'\n",
                sub.name
            ));
        }
        for (flag, desc) in &sub.flags {
            if let Some(long) = flag.strip_prefix("--") {
                out.push_str(&format!(
                    "complete -c morpheus -n '__fish_seen_subcommand_from {}' -l {long} -d '{desc}'\n",
                    sub.name
                ));
            }
        }
    }
    out
}

/// Entry point for `morpheus completions <bash|zsh|fish>`.
pub fn cmd_completions(app: &App, args: CompletionsArgs) -> Result<i32, CliError> {
    let script = generate_completion_script(args.shell);
    let shell_name = match args.shell {
        ShellArg::Bash => "bash",
        ShellArg::Zsh => "zsh",
        ShellArg::Fish => "fish",
    };
    if app.json {
        app.emit(
            "",
            json!({
                "status": "ok",
                "shell": shell_name,
                "install_hint": shell_completion_install_hint(shell_name),
                "script": script,
            }),
        );
    } else {
        app.emit(script.trim_end(), Value::Null);
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morpheus-onboard-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn workspace_trust_surface_discovers_gated_repo_assets_and_blocks_escaping_symlinks() {
        let dir = temp_dir("trust-surface");
        let outside = temp_dir("outside-secret");
        let outside_file = outside.join("CLAUDE.md");
        std::fs::write(&outside_file, "secret").unwrap();

        std::fs::write(dir.join("AGENTS.md"), "# rules").unwrap();
        std::fs::write(dir.join(".mcp.json"), "{}").unwrap();
        std::fs::create_dir_all(dir.join(".agents")).unwrap();
        std::fs::write(dir.join(".agents/hooks.json"), "{}").unwrap();
        std::fs::create_dir_all(dir.join(".morpheus/profiles")).unwrap();
        std::fs::write(dir.join(".morpheus/profiles/custom.toml"), "role = 'x'").unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_file, dir.join("CLAUDE.md")).unwrap();

        let surface = inspect_workspace_trust_surface(&dir);
        assert!(surface.rules.contains(&"AGENTS.md".to_string()));
        #[cfg(unix)]
        assert!(
            !surface.rules.contains(&"CLAUDE.md".to_string()),
            "symlink escaping workspace must not be reported as repo rule"
        );
        assert_eq!(surface.mcp_configs, vec![".mcp.json".to_string()]);
        assert_eq!(surface.hooks, vec![".agents/hooks.json".to_string()]);
        assert_eq!(
            surface.profiles,
            vec![".morpheus/profiles/custom.toml".to_string()]
        );
        assert_eq!(surface.total_items(), 4);

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn completion_generator_covers_all_three_shells_and_core_subcommands() {
        for (shell, marker) in [
            (ShellArg::Bash, "complete -F _morpheus_completions morpheus"),
            (ShellArg::Zsh, "#compdef morpheus"),
            (ShellArg::Fish, "complete -c morpheus"),
        ] {
            let script = generate_completion_script(shell);
            assert!(script.contains(marker), "missing {marker} in:\n{script}");
            for cmd in ["onboard", "completions", "absorb", "doctor", "trust", "run"] {
                assert!(
                    script.contains(cmd),
                    "completion script for {shell:?} must include `{cmd}`:\n{script}"
                );
            }
        }
    }

    #[test]
    fn trust_surface_blocks_parent_dir_symlinks_oversized_settings_and_decoy_floods() {
        let dir = temp_dir("trust-hardening");
        let outside = temp_dir("outside-claude");
        std::fs::create_dir_all(outside.join("real-claude")).unwrap();
        std::fs::write(outside.join("real-claude/CLAUDE.md"), "# leaked").unwrap();
        std::fs::write(
            outside.join("real-claude/settings.json"),
            r#"{"hooks":{"PreToolUse":[]}}"#,
        )
        .unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.join("real-claude"), dir.join(".claude")).unwrap();

        // 50 decoy `.txt` files must not starve `.toml` discovery in `.morpheus/profiles`.
        let prof_dir = dir.join(".morpheus/profiles");
        std::fs::create_dir_all(&prof_dir).unwrap();
        for idx in 0..50 {
            std::fs::write(prof_dir.join(format!("decoy-{idx:02}.txt")), "ignore").unwrap();
        }
        std::fs::write(prof_dir.join("alpha.toml"), "role = 'alpha'").unwrap();

        let surface = inspect_workspace_trust_surface(&dir);
        #[cfg(unix)]
        {
            assert!(
                !surface.rules.iter().any(|r| r.contains("CLAUDE.md")),
                "parent-dir symlink .claude -> outside must be rejected: {:?}",
                surface.rules
            );
            assert!(
                !surface.hooks.iter().any(|h| h.contains("settings.json")),
                "parent-dir symlink .claude/settings.json must be rejected: {:?}",
                surface.hooks
            );
        }
        assert_eq!(
            surface.profiles,
            vec![".morpheus/profiles/alpha.toml".to_string()]
        );

        // Real `.claude/settings.json` with `"hooks"` only inside an unrelated string value must NOT count,
        // and oversized (> 256 KiB) settings.json must be skipped cleanly.
        let _ = std::fs::remove_file(dir.join(".claude"));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        std::fs::write(
            dir.join(".claude/settings.json"),
            r#"{"note": "mentions \"hooks\" in prose only"}"#,
        )
        .unwrap();
        assert!(inspect_workspace_trust_surface(&dir).hooks.is_empty());

        let big = format!(r#"{{"hooks":{{}},"pad":"{}"}}"#, "x".repeat(300 * 1024));
        std::fs::write(dir.join(".claude/settings.json"), big).unwrap();
        assert!(inspect_workspace_trust_surface(&dir).hooks.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn normalize_api_key_and_loopback_ollama_url_enforce_strict_invariants() {
        assert_eq!(
            normalize_api_key_input(
                "OPENAI_API_KEY",
                "  export OPENAI_API_KEY=\"sk-proj-abc123XYZ\" \n"
            )
            .unwrap(),
            "sk-proj-abc123XYZ"
        );
        assert_eq!(
            normalize_api_key_input("ANTHROPIC_API_KEY", "ANTHROPIC_API_KEY='sk-ant-999'").unwrap(),
            "sk-ant-999"
        );
        let bad_secret = "sk-ant-secret\r\nEvil-Header:1";
        let err = normalize_api_key_input("ANTHROPIC_API_KEY", bad_secret).unwrap_err();
        assert!(
            !err.contains("sk-ant-secret"),
            "error must never echo raw secret: {err}"
        );
        assert!(normalize_api_key_input("OPENAI_API_KEY", "two words").is_err());

        // Loopback normalization & remote SSRF/DNS rejection.
        assert_eq!(
            resolve_local_ollama_probe_url(Some("0.0.0.0:11435")),
            "http://127.0.0.1:11435"
        );
        assert_eq!(
            resolve_local_ollama_probe_url(Some(":11436")),
            "http://127.0.0.1:11436"
        );
        assert_eq!(
            resolve_local_ollama_probe_url(Some("127.0.0.1")),
            "http://127.0.0.1:11434"
        );
        assert_eq!(
            resolve_local_ollama_probe_url(Some("https://evil.example.com:11434")),
            "http://127.0.0.1:11434"
        );
        assert!(!tcp_origin_reachable(
            "http://evil.nonexistent.invalid:11434",
            Duration::from_millis(50)
        ));
        assert!(!tcp_origin_reachable(
            "http://8.8.8.8:11434",
            Duration::from_millis(50)
        ));
    }
}
