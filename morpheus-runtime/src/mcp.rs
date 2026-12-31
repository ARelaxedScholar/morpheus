//! Cross-harness MCP support.
//!
//! Morpheus's own extension surface (plugins, hooks, skills) is intentionally
//! not built on MCP. That does not mean MCP is optional: people already have
//! MCP servers configured in Claude Code, Codex, OpenCode, Pi, Antigravity,
//! Reasonix, Copilot, Cursor, VS Code, Windsurf, and the Claude desktop app.
//! This module reads every one of those configs, normalizes the server
//! declarations, and exposes
//! the union through `/mcp` and the built-in loop's `mcp` toolset.
//!
//! Inbound only: Morpheus never rewrites another harness's config. Workspace
//! configs that can spawn processes are honored only after the workspace is
//! trusted, matching the plugin and profile trust rules.

use crate::error::{Result, RuntimeError};
use crate::hash::sha256_hex;
use crate::providers::{ImagePart, MAX_IMAGE_ATTACHMENT_BYTES};
use crate::tools::{truncate_output, ToolDefinition};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// MCP protocol revision Morpheus advertises first.
pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
/// Fallback revisions tried when a server rejects the newest one.
pub const MCP_PROTOCOL_FALLBACKS: &[&str] = &["2025-03-26", "2024-11-05"];
/// Startup (`initialize`) timeout used when a config does not specify one.
pub const DEFAULT_MCP_STARTUP_TIMEOUT_MS: u64 = 10_000;
/// Per-call timeout used when a config does not specify one.
pub const DEFAULT_MCP_CALL_TIMEOUT_MS: u64 = 120_000;
/// Hard cap on any configured MCP timeout.
pub const MAX_MCP_TIMEOUT_MS: u64 = 600_000;
/// Cap on tools fetched from one server.
pub const MAX_MCP_TOOLS: usize = 512;
/// Tool count above which the built-in loop switches from eager MCP schema
/// injection to lazy `<mcp_servers>` inventory + `mcp_search_tools` / `mcp_call`.
pub const LAZY_MCP_TOOL_THRESHOLD: usize = 12;
/// Maximum number of plugin subdirectories inspected per ambient MCP plugin tree.
const MAX_MCP_PLUGIN_DIRS: usize = 128;
/// Maximum size in bytes accepted for a single ambient MCP config file.
const MAX_MCP_CONFIG_BYTES: u64 = 2 * 1024 * 1024;
/// Cap on the total JSON schema bytes exposed to one built-in turn.
const MAX_MCP_SCHEMA_BYTES: usize = 512 * 1024;
/// Maximum bytes accepted for a single JSON-RPC or SSE line.
const MAX_MCP_LINE_BYTES: usize = 16 * 1024 * 1024;
/// Tool schemas are cached this long so a turn does not re-list every server.
const TOOL_CACHE_TTL: Duration = Duration::from_secs(60);
/// A failed server is not retried on every turn; this is the cool-down.
const TOOL_FAILURE_TTL: Duration = Duration::from_secs(30);

/// The operator's Morpheus config root, honoring `XDG_CONFIG_HOME`.
pub fn config_home(home: Option<&Path>) -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        let xdg = PathBuf::from(xdg);
        if !xdg.as_os_str().is_empty() {
            return Some(xdg);
        }
    }
    home.map(|home| home.join(".config"))
}

/// `~/.config/morpheus/mcp.toml` (or `$XDG_CONFIG_HOME/morpheus/mcp.toml`).
pub fn user_mcp_config_path(home: Option<&Path>) -> Option<PathBuf> {
    config_home(home).map(|config| config.join("morpheus").join("mcp.toml"))
}

/// Codex's config root: `$CODEX_HOME` when set — even to an empty string, which
/// makes Codex read `./config.toml` — else `$HOME/.codex`. Discovery and the
/// registry fingerprint share this so they always name the same file.
fn codex_home(home: &Path) -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".codex"))
}

/// `<workspace>/.morpheus/mcp.toml`.
pub fn workspace_mcp_config_path(workspace: &Path) -> PathBuf {
    workspace.join(".morpheus").join("mcp.toml")
}

/// How Morpheus reaches an MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    /// A subprocess speaking JSON-RPC on stdin/stdout.
    #[default]
    Stdio,
    /// Streamable HTTP (POST JSON-RPC to one endpoint).
    Http,
    /// Legacy HTTP+SSE (GET event stream, POST to the advertised endpoint).
    Sse,
}

impl McpTransport {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
            Self::Sse => "sse",
        }
    }
}

/// One normalized MCP server declaration.
///
/// `source` and `source_path` are discovery metadata and are omitted when the
/// declaration is persisted to Morpheus's own `mcp.toml`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServer {
    #[serde(default)]
    pub name: String,
    /// Explicit transport. When absent, a `command` means stdio and a `url`
    /// means streamable HTTP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<McpTransport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_timeout_ms: Option<u64>,
    /// The harness or config family that declared this server.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    /// Every source that declared the same server config, primary first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    /// File the declaration was read from.
    #[serde(default, skip_serializing)]
    pub source_path: PathBuf,
}

impl std::fmt::Debug for McpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServer")
            .field("name", &self.name)
            .field("transport", &self.effective_transport())
            .field("command", &self.command)
            .field("args", &self.display_args())
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("url", &self.display_url())
            .field("header_keys", &self.headers.keys().collect::<Vec<_>>())
            .field("enabled", &self.enabled)
            .field("sources", &self.sources)
            .finish()
    }
}

fn default_enabled() -> bool {
    true
}

impl McpServer {
    pub fn effective_transport(&self) -> McpTransport {
        self.transport.unwrap_or_else(|| {
            if self.command.is_none() && self.url.is_some() {
                McpTransport::Http
            } else {
                McpTransport::Stdio
            }
        })
    }

    pub fn startup_timeout(&self) -> Duration {
        Duration::from_millis(
            self.startup_timeout_ms
                .unwrap_or(DEFAULT_MCP_STARTUP_TIMEOUT_MS)
                .clamp(1, MAX_MCP_TIMEOUT_MS),
        )
    }

    pub fn call_timeout(&self) -> Duration {
        Duration::from_millis(
            self.call_timeout_ms
                .unwrap_or(DEFAULT_MCP_CALL_TIMEOUT_MS)
                .clamp(1, MAX_MCP_TIMEOUT_MS),
        )
    }

    /// A stable identity for the transport + executable/endpoint + environment.
    /// Used to share one live session across turns without confusing two
    /// servers that happen to have the same display name.
    pub fn fingerprint(&self) -> String {
        let material = json!({
            "transport": self.effective_transport(),
            "command": self.command,
            "args": self.args,
            "env": self.env,
            "cwd": self.cwd,
            "url": self.url,
            "headers": self.headers,
        });
        sha256_hex(material.to_string().as_bytes())
    }

    pub fn display_endpoint(&self) -> String {
        match self.effective_transport() {
            McpTransport::Stdio => {
                let mut parts = Vec::new();
                if let Some(command) = &self.command {
                    parts.push(command.clone());
                }
                parts.extend(self.display_args());
                parts.join(" ")
            }
            McpTransport::Http | McpTransport::Sse => self.display_url(),
        }
    }

    /// Arguments with obvious secrets redacted for `/mcp` and `mcp list`.
    pub fn display_args(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.args.len());
        let mut redact_next = false;
        for arg in &self.args {
            if redact_next {
                out.push("***".into());
                redact_next = false;
                continue;
            }
            if is_sensitive_flag(arg) {
                out.push(arg.clone());
                redact_next = true;
                continue;
            }
            if let Some((key, _value)) = arg.split_once('=') {
                if is_sensitive_key(key) {
                    out.push(format!("{key}=***"));
                    continue;
                }
            }
            out.push(arg.clone());
        }
        out
    }

    /// URL with sensitive query parameter values redacted.
    pub fn display_url(&self) -> String {
        let Some(url) = &self.url else {
            return "(missing url)".into();
        };
        let Some((base, query)) = url.split_once('?') else {
            return url.clone();
        };
        let redacted = query
            .split('&')
            .map(|pair| match pair.split_once('=') {
                Some((key, _)) if is_sensitive_key(key) => format!("{key}=***"),
                _ => pair.to_string(),
            })
            .collect::<Vec<_>>()
            .join("&");
        format!("{base}?{redacted}")
    }

    pub fn source_label(&self) -> String {
        if self.sources.is_empty() {
            self.source.clone()
        } else {
            self.sources.join(", ")
        }
    }

    /// True when every field needed to reach the server is present.
    pub fn is_reachable_definition(&self) -> bool {
        match self.effective_transport() {
            McpTransport::Stdio => self
                .command
                .as_deref()
                .is_some_and(|command| !command.trim().is_empty()),
            McpTransport::Http | McpTransport::Sse => self
                .url
                .as_deref()
                .is_some_and(|url| !url.trim().is_empty()),
        }
    }
}

/// Morpheus's own MCP config file (`~/.config/morpheus/mcp.toml` or
/// `<workspace>/.morpheus/mcp.toml`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpConfigFile {
    #[serde(default)]
    pub servers: Vec<McpServer>,
    /// Names disabled by the operator. A server is disabled if its name is
    /// listed here or its own `enabled` flag is false.
    #[serde(default)]
    pub disabled: Vec<String>,
}

impl McpConfigFile {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => Ok(toml::from_str::<Self>(&text)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(RuntimeError::Io(error)),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self)
            .map_err(|error| RuntimeError::Mcp(format!("serialize MCP config: {error}")))?;
        let tmp = path.with_extension(format!("toml.tmp.{}", std::process::id()));
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn upsert(&mut self, mut server: McpServer) {
        server.name = server.name.trim().to_string();
        if server.name.is_empty() {
            return;
        }
        server.source.clear();
        server.sources.clear();
        server.source_path = PathBuf::new();
        if server.enabled {
            self.disabled
                .retain(|name| !name.eq_ignore_ascii_case(&server.name));
        }
        if let Some(existing) = self
            .servers
            .iter_mut()
            .find(|candidate| candidate.name.eq_ignore_ascii_case(&server.name))
        {
            *existing = server;
        } else {
            self.servers.push(server);
            self.servers.sort_by_key(|a| a.name.to_ascii_lowercase());
        }
    }

    pub fn remove(&mut self, name: &str) -> bool {
        let name = name.trim();
        let before = self.servers.len();
        self.servers
            .retain(|server| !server.name.eq_ignore_ascii_case(name));
        before != self.servers.len()
    }

    pub fn set_enabled(&mut self, name: &str, enabled: bool) {
        let name = name.trim();
        self.disabled
            .retain(|candidate| !candidate.eq_ignore_ascii_case(name));
        if !enabled {
            self.disabled.push(name.to_string());
            self.disabled.sort();
            self.disabled.dedup();
        }
        if let Some(server) = self
            .servers
            .iter_mut()
            .find(|server| server.name.eq_ignore_ascii_case(name))
        {
            server.enabled = enabled;
        }
    }
}

/// The union of every MCP declaration Morpheus could find.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpRegistry {
    servers: Vec<McpServer>,
    disabled: BTreeSet<String>,
}

impl McpRegistry {
    /// Discover servers from Morpheus, Claude Code, Codex, OpenCode, Pi,
    /// Antigravity/Gemini, Reasonix, Copilot, Cursor, VS Code, Windsurf and
    /// the Claude desktop app. Workspace-scoped configs are read only when
    /// `workspace_trusted` is true.
    ///
    /// The parsed registry is cached on disk under a fingerprint of every
    /// config path and plugin tree this reads, so a warm process does not
    /// re-parse ~350 KB of JSON/TOML per MCP-granted turn. A hit is valid only
    /// when the fingerprint matches; any edit, addition, or removal flips it.
    pub fn discover(
        workspace: Option<&Path>,
        home: Option<&Path>,
        workspace_trusted: bool,
    ) -> Self {
        let fingerprint = registry_fingerprint(workspace, home, workspace_trusted);
        if let Some(dir) = registry_cache_dir() {
            if let Some(registry) = read_cached_registry(&dir, &fingerprint) {
                return registry;
            }
        }
        let registry = Self::discover_uncached(workspace, home, workspace_trusted);
        if let Some(dir) = registry_cache_dir() {
            write_cached_registry(&dir, &fingerprint, &registry);
        }
        registry
    }

    /// Discover servers without writing any cache files or directories to disk.
    ///
    /// Reads an existing valid disk snapshot when present (so warm callers stay
    /// fast) and otherwise falls back to [`Self::discover_uncached`] without
    /// persisting anything. Intended for strictly read-only inspection paths
    /// such as `morpheus absorb`, `morpheus bench`, `morpheus doctor`, and
    /// welcome-screen startup receipts.
    pub fn discover_readonly(
        workspace: Option<&Path>,
        home: Option<&Path>,
        workspace_trusted: bool,
    ) -> Self {
        Self::discover_readonly_with_cache_dir(
            workspace,
            home,
            workspace_trusted,
            registry_cache_dir().as_deref(),
        )
    }

    fn discover_readonly_with_cache_dir(
        workspace: Option<&Path>,
        home: Option<&Path>,
        workspace_trusted: bool,
        cache_dir: Option<&Path>,
    ) -> Self {
        if let Some(dir) = cache_dir {
            let fingerprint = registry_fingerprint(workspace, home, workspace_trusted);
            if let Some(registry) = read_cached_registry(dir, &fingerprint) {
                return registry;
            }
        }
        Self::discover_uncached(workspace, home, workspace_trusted)
    }

    fn discover_uncached(
        workspace: Option<&Path>,
        home: Option<&Path>,
        workspace_trusted: bool,
    ) -> Self {
        let mut registry = Self::default();
        if let Some(home) = home {
            if let Some(config) = config_home(Some(home)) {
                registry.read_morpheus(&config.join("morpheus/mcp.toml"), "morpheus");
            }
            registry.read_claude_json(&home.join(".claude.json"), "claude");
            registry.read_json_servers(&home.join(".claude/settings.json"), "claude");
            registry.read_json_servers(&home.join(".claude/settings.local.json"), "claude");
            registry.read_codex(&codex_home(home).join("config.toml"), "codex");
            if let Some(config) = config_home(Some(home)) {
                registry.read_opencode(&config.join("opencode/opencode.json"), "opencode");
                registry.read_opencode(&config.join("opencode/opencode.jsonc"), "opencode");
                registry.read_json_servers(&config.join("Code/User/mcp.json"), "vscode");
                registry.read_json_servers(&config.join("Code - OSS/User/mcp.json"), "vscode");
            }
            registry.read_pi(&home.join(".pi/agent/mcp.json"), "pi");
            registry.read_pi(&home.join(".pi/agent/mcp_config.json"), "pi");
            registry.read_pi(&home.join(".pi/agent/settings.json"), "pi");
            registry.read_pi(&home.join(".pi/mcp.json"), "pi");
            registry.read_pi(&home.join(".pi/settings.json"), "pi");
            registry.read_json_servers(&home.join(".gemini/settings.json"), "agy");
            registry.read_json_servers(&home.join(".gemini/config/mcp_config.json"), "agy");
            for flavor in [
                "antigravity",
                "antigravity-cli",
                "antigravity-ide",
                "antigravity-backup",
            ] {
                registry.read_json_servers(
                    &home.join(format!(".gemini/{flavor}/mcp_config.json")),
                    "agy",
                );
                registry.read_nested_plugin_configs(
                    &home.join(format!(".gemini/{flavor}/plugins")),
                    "agy",
                );
            }
            registry.read_nested_plugin_configs(&home.join(".gemini/extensions"), "agy");
            registry.read_nested_plugin_configs(&home.join(".gemini/config/plugins"), "agy");
            let reasonix_home = home.join(".reasonix/config.toml");
            if std::fs::symlink_metadata(&reasonix_home)
                .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file())
            {
                registry.read_reasonix(&reasonix_home, "reasonix");
            } else {
                registry.read_reasonix(&home.join(".config/reasonix/config.toml"), "reasonix");
            }
            registry.read_json_servers(&home.join(".copilot/mcp-config.json"), "copilot");
            registry.read_json_servers(&home.join(".cursor/mcp.json"), "cursor");
            registry.read_json_servers(&home.join(".codeium/windsurf/mcp_config.json"), "windsurf");
            if let Some(config) = config_home(Some(home)) {
                registry.read_json_servers(
                    &config.join("Claude/claude_desktop_config.json"),
                    "claude-desktop",
                );
                registry.read_json_servers(
                    &config.join("claude/claude_desktop_config.json"),
                    "claude-desktop",
                );
            }
        }

        if let Some(workspace) = workspace {
            let canonical =
                std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
            let workspace_start = registry.servers.len();
            registry.read_project_claude_settings(&canonical, home);
            if workspace_trusted {
                registry.read_morpheus(&workspace.join(".morpheus/mcp.toml"), "morpheus-workspace");
                registry.read_json_servers(&workspace.join(".mcp.json"), "workspace");
                registry.read_json_servers(
                    &workspace.join(".claude/settings.json"),
                    "claude-workspace",
                );
                registry.read_json_servers(
                    &workspace.join(".claude/settings.local.json"),
                    "claude-workspace",
                );
                registry.read_codex(&workspace.join(".codex/config.toml"), "codex-workspace");
                for path in [
                    workspace.join("opencode.json"),
                    workspace.join("opencode.jsonc"),
                    workspace.join(".opencode/opencode.json"),
                    workspace.join(".opencode/opencode.jsonc"),
                ] {
                    registry.read_opencode(&path, "opencode-workspace");
                }
                registry.read_pi(&workspace.join(".pi/mcp.json"), "pi-workspace");
                registry
                    .read_json_servers(&workspace.join(".gemini/settings.json"), "agy-workspace");
                registry
                    .read_json_servers(&workspace.join(".agents/mcp_config.json"), "agy-workspace");
                registry.read_reasonix(&workspace.join("reasonix.toml"), "reasonix-workspace");
                registry.read_json_servers(&workspace.join(".cursor/mcp.json"), "cursor-workspace");
                registry.read_json_servers(&workspace.join(".vscode/mcp.json"), "vscode-workspace");
            }
            // Workspace-scoped servers default to the workspace as their cwd,
            // matching the native harnesses that read the same config.
            for server in registry.servers.iter_mut().skip(workspace_start) {
                if server.cwd.is_none() {
                    server.cwd = Some(workspace.to_path_buf());
                }
            }
        }

        registry.resolve_name_conflicts();
        registry.apply_disabled();
        registry
            .servers
            .sort_by_key(|a| a.name.to_ascii_lowercase());
        registry
    }

    pub fn discover_for(workspace: Option<&Path>) -> Self {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let trusted = workspace
            .map(crate::trust::is_workspace_trusted)
            .unwrap_or(false);
        Self::discover(workspace, home.as_deref(), trusted)
    }

    /// Build a registry directly, used by tests and embedders that already
    /// resolved their server declarations.
    pub fn from_servers(servers: Vec<McpServer>) -> Self {
        let mut registry = Self {
            servers,
            disabled: BTreeSet::new(),
        };
        registry
            .servers
            .sort_by_key(|a| a.name.to_ascii_lowercase());
        registry
    }

    pub fn servers(&self) -> &[McpServer] {
        &self.servers
    }

    pub fn enabled(&self) -> impl Iterator<Item = &McpServer> {
        self.servers.iter().filter(|server| server.enabled)
    }

    pub fn len(&self) -> usize {
        self.servers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    pub fn get(&self, name: &str) -> Option<&McpServer> {
        let name = name.trim();
        self.servers
            .iter()
            .find(|server| server.name.eq_ignore_ascii_case(name))
    }

    pub fn disabled_names(&self) -> Vec<String> {
        self.disabled.iter().cloned().collect()
    }

    /// One compact row per server, optionally filtered by a case-insensitive
    /// substring over name, source or endpoint.
    pub fn catalog(&self, query: &str) -> Vec<String> {
        let query = query.trim().to_ascii_lowercase();
        self.servers
            .iter()
            .filter(|server| {
                query.is_empty()
                    || server.name.to_ascii_lowercase().contains(&query)
                    || server.source_label().to_ascii_lowercase().contains(&query)
                    || server
                        .display_endpoint()
                        .to_ascii_lowercase()
                        .contains(&query)
            })
            .take(200)
            .map(|server| {
                let state = if server.enabled { "" } else { " (disabled)" };
                format!(
                    "{}{}  {}  {}  [{}]",
                    server.name,
                    state,
                    server.effective_transport().label(),
                    server.display_endpoint(),
                    server.source_label()
                )
            })
            .collect()
    }

    /// Return `true` when enabled MCP tools exceed [`LAZY_MCP_TOOL_THRESHOLD`]
    /// so the built-in loop should advertise a compact `<mcp_servers>`
    /// inventory plus `mcp_search_tools`/`mcp_call` instead of dumping every
    /// raw tool schema on every turn.
    ///
    /// Inspects in-memory and disk tool caches first without spawning servers.
    /// If cached counts (or the enabled server count itself) already exceed the
    /// threshold, returns `true` immediately with zero blocking connects.
    pub fn should_use_lazy_mode(&self, read_only: bool) -> bool {
        let enabled: Vec<&McpServer> = self.enabled().collect();
        if enabled.is_empty() {
            return false;
        }
        let mut total = 0usize;
        let mut uncached: Vec<McpServer> = Vec::new();
        for server in &enabled {
            if let Some(tools) = cached_tools_without_connect(server) {
                total = total.saturating_add(
                    tools
                        .iter()
                        .filter(|tool| !read_only || tool.read_only)
                        .count(),
                );
                if total > LAZY_MCP_TOOL_THRESHOLD {
                    return true;
                }
            } else if !is_in_failure_cache(server) {
                uncached.push((*server).clone());
            }
        }
        if uncached.is_empty() {
            return total > LAZY_MCP_TOOL_THRESHOLD;
        }
        // More enabled servers than the tool threshold guarantees slow cold
        // connects and (typically) more than LAZY_MCP_TOOL_THRESHOLD tools.
        if enabled.len() > LAZY_MCP_TOOL_THRESHOLD {
            return true;
        }
        let probed: Vec<Result<Vec<McpToolInfo>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = uncached
                .iter()
                .cloned()
                .map(|server| scope.spawn(move || list_tools_cached(&server)))
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| {
                        Err(RuntimeError::Mcp("MCP tool discovery panicked".into()))
                    })
                })
                .collect()
        });
        for tools in probed.into_iter().flatten() {
            total = total.saturating_add(
                tools
                    .iter()
                    .filter(|tool| !read_only || tool.read_only)
                    .count(),
            );
            if total > LAZY_MCP_TOOL_THRESHOLD {
                return true;
            }
        }
        total > LAZY_MCP_TOOL_THRESHOLD
    }

    /// Compact `<mcp_servers>` inventory block listing each enabled server and
    /// its cached tool count (or `lazy` when not yet probed). Never blocks to
    /// connect to uncached servers.
    pub fn lazy_server_inventory(&self, read_only: bool) -> Option<String> {
        let mut lines = Vec::new();
        for server in self.enabled() {
            match cached_tools_without_connect(server) {
                Some(tools) => {
                    let count = tools
                        .iter()
                        .filter(|tool| !read_only || tool.read_only)
                        .count();
                    if read_only && count == 0 {
                        continue;
                    }
                    let noun = if count == 1 { "tool" } else { "tools" };
                    lines.push(format!("- {} ({count} {noun})", server.name));
                }
                None => {
                    if !is_in_failure_cache(server) {
                        lines.push(format!("- {} (lazy)", server.name));
                    }
                }
            }
        }
        if lines.is_empty() {
            return None;
        }
        let mode_hint = if read_only {
            " (read-only tools only)"
        } else {
            ""
        };
        let mut out = format!(
            "<mcp_servers>\nMCP tools are loaded lazily{mode_hint}. Use `mcp_search_tools` to find tools and inspect schemas, then `mcp_call` to invoke them.\n"
        );
        for line in lines {
            out.push_str(&line);
            out.push('\n');
        }
        out.push_str("</mcp_servers>");
        Some(out)
    }

    /// Fast case-insensitive token/substring ranked search across enabled MCP
    /// servers' cached/discovered tools, respecting `read_only` (`readOnlyHint`).
    pub fn search_tools(&self, query: &str, read_only: bool, limit: usize) -> Vec<McpToolMatch> {
        if limit == 0 {
            return Vec::new();
        }
        let servers: Vec<McpServer> = self.enabled().cloned().collect();
        if servers.is_empty() {
            return Vec::new();
        }
        let results: Vec<Result<Vec<McpToolInfo>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = servers
                .iter()
                .cloned()
                .map(|server| scope.spawn(move || list_tools_cached(&server)))
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| {
                        Err(RuntimeError::Mcp("MCP tool discovery panicked".into()))
                    })
                })
                .collect()
        });

        let query_lc = query.trim().to_ascii_lowercase();
        let tokens: Vec<&str> = query_lc.split_whitespace().collect();
        let mut scored: Vec<(u32, String, String, McpToolMatch)> = Vec::new();

        for (server, tools) in servers.iter().zip(results) {
            let Ok(tools) = tools else {
                continue;
            };
            let server_lc = server.name.to_ascii_lowercase();
            for tool in tools {
                if read_only && !tool.read_only {
                    continue;
                }
                let qualified_name = exposed_tool_name(&server.name, &tool.name);
                let score = if query_lc.is_empty() {
                    1
                } else {
                    score_tool_match(&query_lc, &tokens, &server_lc, &tool, &qualified_name)
                };
                if score == 0 {
                    continue;
                }
                let name_lc = tool.name.to_ascii_lowercase();
                scored.push((
                    score,
                    server_lc.clone(),
                    name_lc,
                    McpToolMatch {
                        server: server.name.clone(),
                        name: tool.name,
                        qualified_name,
                        description: tool.description,
                        input_schema: sanitize_mcp_input_schema(&tool.input_schema),
                        read_only: tool.read_only,
                    },
                ));
            }
        }

        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        scored
            .into_iter()
            .take(limit)
            .map(|(_, _, _, item)| item)
            .collect()
    }

    /// Invoke a tool directly by `(server, tool_name)`, enforcing server enable
    /// state and `readOnlyHint` when `read_only` is true.
    pub fn call_tool_direct(
        &self,
        server: &str,
        tool_name: &str,
        args: Value,
        read_only: bool,
    ) -> std::result::Result<String, String> {
        let result = self
            .call_tool_direct_rich(server, tool_name, args, read_only)
            .map_err(|error| error.to_string())?;
        if result.is_error {
            Err(result.content)
        } else {
            Ok(result.content)
        }
    }

    /// Rich variant of [`Self::call_tool_direct`] returning [`McpCallResult`]
    /// (preserving any returned images and error flag).
    pub fn call_tool_direct_rich(
        &self,
        server: &str,
        tool_name: &str,
        args: Value,
        read_only: bool,
    ) -> Result<McpCallResult> {
        let server_cfg = self
            .get(server)
            .ok_or_else(|| RuntimeError::Mcp(format!("unknown MCP server {server:?}")))?;
        if !server_cfg.enabled {
            return Err(RuntimeError::Mcp(format!(
                "MCP server {:?} is disabled",
                server_cfg.name
            )));
        }
        let tool_name = tool_name.trim();
        if tool_name.is_empty() {
            return Err(RuntimeError::Tool("MCP tool name must not be empty".into()));
        }
        if read_only {
            let tools = list_tools_cached(server_cfg)?;
            let Some(tool) = tools.iter().find(|candidate| candidate.name == tool_name) else {
                return Err(RuntimeError::Tool(format!(
                    "unknown MCP tool {tool_name:?} on server {:?}",
                    server_cfg.name
                )));
            };
            if !tool.read_only {
                return Err(RuntimeError::Tool(format!(
                    "MCP tool {tool_name:?} on server {:?} is not marked read-only (readOnlyHint=true required)",
                    server_cfg.name
                )));
            }
        }
        let normalized_args = if args.is_null() { json!({}) } else { args };
        call_tool_raw(server_cfg, tool_name, normalized_args)
    }

    fn read_morpheus(&mut self, path: &Path, source: &str) {
        let Some(text) = read_mcp_config(path) else {
            return;
        };
        let Ok(mut config) = toml::from_str::<McpConfigFile>(&text) else {
            return;
        };
        for name in config.disabled.drain(..) {
            self.disabled.insert(name);
        }
        for mut server in config.servers.drain(..) {
            server.source = source.to_string();
            server.source_path = path.to_path_buf();
            self.add_server(server);
        }
    }

    fn read_project_claude_settings(&mut self, workspace: &Path, home: Option<&Path>) {
        let Some(home) = home else {
            return;
        };
        let path = home.join(".claude.json");
        let Some(text) = read_mcp_config(&path) else {
            return;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        let Some(projects) = value.get("projects").and_then(Value::as_object) else {
            return;
        };
        for (key, project) in projects {
            let project_path = std::fs::canonicalize(key).unwrap_or_else(|_| PathBuf::from(key));
            if project_path != workspace {
                continue;
            }
            if let Some(servers) = project.get("mcpServers").and_then(Value::as_object) {
                for (name, value) in servers {
                    if let Some(mut server) = parse_json_server(name, value) {
                        server.source = "claude-project".into();
                        server.source_path = path.clone();
                        self.add_server(server);
                    }
                }
            }
            if let Some(servers) = project
                .get("disabledMcpjsonServers")
                .and_then(Value::as_array)
            {
                for name in servers.iter().filter_map(Value::as_str) {
                    self.disabled.insert(name.to_string());
                }
            }
        }
    }

    /// Read `<root>/*/mcp_config.json` files used by Gemini/Antigravity
    /// plugin and extension directories. Bounded and symlink-safe so huge
    /// ambient trees cannot stall startup.
    fn read_nested_plugin_configs(&mut self, root: &Path, source: &str) {
        if root.is_symlink() {
            return;
        }
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        let mut paths: Vec<PathBuf> = Vec::new();
        for entry in entries.flatten().take(MAX_MCP_PLUGIN_DIRS) {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let path = entry.path().join("mcp_config.json");
            if let Ok(meta) = std::fs::symlink_metadata(&path) {
                if !meta.file_type().is_symlink()
                    && meta.is_file()
                    && meta.len() <= MAX_MCP_CONFIG_BYTES
                {
                    paths.push(path);
                }
            }
        }
        paths.sort();
        for path in paths {
            self.read_json_servers(&path, source);
        }
    }

    fn read_claude_json(&mut self, path: &Path, source: &str) {
        let Some(text) = read_mcp_config(path) else {
            return;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            return;
        };
        if let Some(servers) = value.get("mcpServers").and_then(Value::as_object) {
            for (name, value) in servers {
                if let Some(mut server) = parse_json_server(name, value) {
                    server.source = source.to_string();
                    server.source_path = path.to_path_buf();
                    self.add_server(server);
                }
            }
        }
    }

    /// Read the common `{"mcpServers": {...}}` shape used by Gemini,
    /// Copilot, Cursor, Windsurf, the Claude desktop app, and workspace
    /// `.mcp.json`. Also accepts a top-level `servers` table.
    fn read_json_servers(&mut self, path: &Path, source: &str) {
        let Some(text) = read_mcp_config(path) else {
            return;
        };
        let Ok(value) = serde_json::from_str::<Value>(&strip_jsonc(&text)) else {
            return;
        };
        for key in ["mcpServers", "servers"] {
            if let Some(servers) = value.get(key).and_then(Value::as_object) {
                for (name, value) in servers {
                    if let Some(mut server) = parse_json_server(name, value) {
                        server.source = source.to_string();
                        server.source_path = path.to_path_buf();
                        self.add_server(server);
                    }
                }
            }
        }
    }

    fn read_codex(&mut self, path: &Path, source: &str) {
        let Some(text) = read_mcp_config(path) else {
            return;
        };
        let Ok(table) = toml::from_str::<toml::Table>(&text) else {
            return;
        };
        let Some(toml::Value::Table(servers)) = table.get("mcp_servers") else {
            return;
        };
        for (name, value) in servers {
            let Some(table) = value.as_table() else {
                continue;
            };
            let mut server = McpServer {
                name: name.clone(),
                transport: None,
                command: table
                    .get("command")
                    .and_then(toml::Value::as_str)
                    .map(str::to_string),
                args: toml_string_array(table.get("args")),
                env: toml_string_map(table.get("env")),
                cwd: table
                    .get("cwd")
                    .and_then(toml::Value::as_str)
                    .map(PathBuf::from),
                url: table
                    .get("url")
                    .and_then(toml::Value::as_str)
                    .map(str::to_string),
                headers: toml_string_map(table.get("http_headers")),
                enabled: table
                    .get("enabled")
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(true),
                startup_timeout_ms: table
                    .get("startup_timeout_sec")
                    .and_then(toml::Value::as_integer)
                    .map(|seconds| (seconds.max(1) as u64) * 1_000),
                call_timeout_ms: table
                    .get("tool_timeout_sec")
                    .and_then(toml::Value::as_integer)
                    .map(|seconds| (seconds.max(1) as u64) * 1_000),
                source: source.to_string(),
                sources: Vec::new(),
                source_path: path.to_path_buf(),
            };
            if table.contains_key("url") {
                server.transport = Some(McpTransport::Http);
            }
            if server.command.is_some() || server.url.is_some() {
                self.add_server(server);
            }
        }
    }

    fn read_opencode(&mut self, path: &Path, source: &str) {
        let Some(text) = read_mcp_config(path) else {
            return;
        };
        let Ok(value) = serde_json::from_str::<Value>(&strip_jsonc(&text)) else {
            return;
        };
        let Some(servers) = value.get("mcp").and_then(Value::as_object) else {
            return;
        };
        for (name, value) in servers {
            let Some(object) = value.as_object() else {
                continue;
            };
            let kind = object
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let mut server = McpServer {
                name: name.clone(),
                transport: None,
                command: None,
                args: Vec::new(),
                env: json_string_map(object.get("environment").or_else(|| object.get("env"))),
                cwd: object.get("cwd").and_then(Value::as_str).map(PathBuf::from),
                url: object
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                headers: json_string_map(object.get("headers")),
                enabled: object
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                startup_timeout_ms: object
                    .get("startup_timeout_sec")
                    .and_then(Value::as_u64)
                    .map(|seconds| seconds.max(1) * 1_000),
                call_timeout_ms: object
                    .get("timeout_sec")
                    .and_then(Value::as_u64)
                    .map(|seconds| seconds.max(1) * 1_000),
                source: source.to_string(),
                sources: Vec::new(),
                source_path: path.to_path_buf(),
            };
            match object.get("command") {
                Some(Value::String(command)) => server.command = Some(command.clone()),
                Some(Value::Array(parts)) => {
                    let mut parts = parts.iter().filter_map(Value::as_str);
                    server.command = parts.next().map(str::to_string);
                    server.args = parts.map(str::to_string).collect();
                }
                _ => {}
            }
            server.transport = match kind.as_str() {
                "remote" | "http" | "streamable-http" => Some(McpTransport::Http),
                "sse" => Some(McpTransport::Sse),
                "local" | "stdio" => Some(McpTransport::Stdio),
                _ => None,
            };
            if server.command.is_some() || server.url.is_some() {
                self.add_server(server);
            }
        }
    }

    /// Pi stores MCP servers as `mcpServers` in JSON; some builds use a
    /// dedicated `mcp.json`, others a `settings.json` with a `mcp` object.
    fn read_pi(&mut self, path: &Path, source: &str) {
        let Some(text) = read_mcp_config(path) else {
            return;
        };
        let Ok(value) = serde_json::from_str::<Value>(&strip_jsonc(&text)) else {
            return;
        };
        for key in ["mcpServers", "servers", "mcp"] {
            if let Some(servers) = value.get(key).and_then(Value::as_object) {
                for (name, value) in servers {
                    if let Some(mut server) = parse_json_server(name, value) {
                        server.source = source.to_string();
                        server.source_path = path.to_path_buf();
                        self.add_server(server);
                    }
                }
            }
        }
    }

    /// Reasonix declares external MCP servers as `[[plugins]]` entries.
    fn read_reasonix(&mut self, path: &Path, source: &str) {
        let Some(text) = read_mcp_config(path) else {
            return;
        };
        let Ok(table) = toml::from_str::<toml::Table>(&text) else {
            return;
        };
        let Some(plugins) = table.get("plugins").and_then(toml::Value::as_array) else {
            return;
        };
        let tools = table.get("tools").and_then(toml::Value::as_table);
        let global_startup_ms = tools
            .and_then(|tools| tools.get("mcp_startup_timeout_seconds"))
            .and_then(toml::Value::as_integer)
            .map(|seconds| (seconds.max(1) as u64) * 1_000);
        let global_call_ms = tools
            .and_then(|tools| tools.get("mcp_call_timeout_seconds"))
            .and_then(toml::Value::as_integer)
            .map(|seconds| (seconds.max(1) as u64) * 1_000);
        for plugin in plugins {
            let Some(table) = plugin.as_table() else {
                continue;
            };
            let Some(name) = table.get("name").and_then(toml::Value::as_str) else {
                continue;
            };
            let transport = table
                .get("type")
                .or_else(|| table.get("transport"))
                .and_then(toml::Value::as_str)
                .map(|kind| match kind.to_ascii_lowercase().as_str() {
                    "http" | "streamable-http" => McpTransport::Http,
                    "sse" => McpTransport::Sse,
                    _ => McpTransport::Stdio,
                });
            let mut server = McpServer {
                name: name.to_string(),
                transport,
                command: table
                    .get("command")
                    .and_then(toml::Value::as_str)
                    .map(str::to_string),
                args: toml_string_array(table.get("args")),
                env: toml_string_map(table.get("env")),
                cwd: table
                    .get("cwd")
                    .and_then(toml::Value::as_str)
                    .map(PathBuf::from),
                url: table
                    .get("url")
                    .and_then(toml::Value::as_str)
                    .map(str::to_string),
                headers: toml_string_map(table.get("headers")),
                enabled: table
                    .get("enabled")
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(true),
                startup_timeout_ms: table
                    .get("startup_timeout_sec")
                    .or_else(|| table.get("startup_timeout_seconds"))
                    .and_then(toml::Value::as_integer)
                    .map(|seconds| (seconds.max(1) as u64) * 1_000)
                    .or(global_startup_ms),
                call_timeout_ms: table
                    .get("call_timeout_sec")
                    .or_else(|| table.get("call_timeout_seconds"))
                    .and_then(toml::Value::as_integer)
                    .map(|seconds| (seconds.max(1) as u64) * 1_000)
                    .or(global_call_ms),
                source: source.to_string(),
                sources: Vec::new(),
                source_path: path.to_path_buf(),
            };
            if server.command.is_none() && server.url.is_none() {
                continue;
            }
            if server.transport.is_none() && server.url.is_some() {
                server.transport = Some(McpTransport::Http);
            }
            self.add_server(server);
        }
    }

    fn add_server(&mut self, mut server: McpServer) {
        server.name = server.name.trim().to_string();
        if server.name.is_empty() || !server.is_reachable_definition() {
            return;
        }
        let fingerprint = server.fingerprint();
        let renamed_prefix = format!("{}@", server.name.to_ascii_lowercase());
        if let Some(existing) = self.servers.iter_mut().find(|existing| {
            existing.fingerprint() == fingerprint
                && (existing.name.eq_ignore_ascii_case(&server.name)
                    || existing
                        .name
                        .to_ascii_lowercase()
                        .starts_with(&renamed_prefix))
        }) {
            existing.enabled |= server.enabled;
            if !existing.source.is_empty() && !existing.sources.contains(&existing.source) {
                existing.sources.insert(0, existing.source.clone());
            }
            if !server.source.is_empty() && !existing.sources.contains(&server.source) {
                existing.sources.push(server.source.clone());
            }
            return;
        }
        if self
            .servers
            .iter()
            .any(|existing| existing.name.eq_ignore_ascii_case(&server.name))
        {
            let base = if server.source.is_empty() {
                server.name.clone()
            } else {
                format!("{}@{}", server.name, server.source)
            };
            let mut candidate = base.clone();
            let mut suffix = 2u32;
            while self
                .servers
                .iter()
                .any(|existing| existing.name.eq_ignore_ascii_case(&candidate))
            {
                candidate = format!("{base}-{suffix}");
                suffix += 1;
            }
            server.name = candidate;
        }
        if !server.source.is_empty() {
            server.sources = vec![server.source.clone()];
        }
        self.servers.push(server);
    }

    /// When two harnesses declare different servers with the same display
    /// name, keep the name for the declaration with the most corroborating
    /// sources and give the others a `name@source` alias.
    fn resolve_name_conflicts(&mut self) {
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (index, server) in self.servers.iter().enumerate() {
            groups
                .entry(base_server_name(server).to_ascii_lowercase())
                .or_default()
                .push(index);
        }
        for (base, indexes) in groups {
            if base.is_empty() || indexes.len() < 2 {
                continue;
            }
            let mut ranked = indexes;
            ranked.sort_by(|a, b| {
                self.servers[*b]
                    .sources
                    .len()
                    .cmp(&self.servers[*a].sources.len())
                    .then_with(|| self.servers[*a].name.cmp(&self.servers[*b].name))
            });
            let winner = ranked[0];
            let display_base = base_server_name(&self.servers[winner]);
            self.servers[winner].name = display_base.clone();
            for index in ranked.into_iter().skip(1) {
                let source = self.servers[index].source.clone();
                let mut candidate = if source.is_empty() {
                    display_base.clone()
                } else {
                    format!("{display_base}@{source}")
                };
                let mut suffix = 2u32;
                while self.servers.iter().enumerate().any(|(other, server)| {
                    other != index && server.name.eq_ignore_ascii_case(&candidate)
                }) {
                    candidate = format!("{display_base}@{source}-{suffix}");
                    suffix += 1;
                }
                self.servers[index].name = candidate;
            }
        }
    }

    fn apply_disabled(&mut self) {
        if self.disabled.is_empty() {
            return;
        }
        for server in &mut self.servers {
            let base = base_server_name(server);
            if self.disabled.iter().any(|name| {
                name.eq_ignore_ascii_case(&server.name) || name.eq_ignore_ascii_case(&base)
            }) {
                server.enabled = false;
            }
        }
    }
}

/// Read an ambient MCP config file only when it is a regular, non-symlink
/// file within [`MAX_MCP_CONFIG_BYTES`].
fn read_mcp_config(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_MCP_CONFIG_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn is_sensitive_key(key: &str) -> bool {
    let key = key.trim_start_matches('-').to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "api-key",
        "apikey",
        "api_key",
        "access-key",
        "access_key",
        "authorization",
        "bearer",
    ]
    .iter()
    .any(|needle| {
        key == *needle
            || key.ends_with(needle)
            || key.starts_with(&format!("{needle}-"))
            || key.starts_with(&format!("{needle}_"))
    })
}

fn is_sensitive_flag(arg: &str) -> bool {
    arg.starts_with('-') && !arg.contains('=') && is_sensitive_key(arg)
}

fn base_server_name(server: &McpServer) -> String {
    if server.source.is_empty() {
        return server.name.clone();
    }
    server
        .name
        .strip_suffix(&format!("@{}", server.source))
        .unwrap_or(&server.name)
        .to_string()
}

fn parse_json_server(name: &str, value: &Value) -> Option<McpServer> {
    match value {
        Value::String(url) => Some(McpServer {
            name: name.to_string(),
            transport: Some(McpTransport::Http),
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: Some(url.clone()),
            headers: BTreeMap::new(),
            enabled: true,
            startup_timeout_ms: None,
            call_timeout_ms: None,
            source: String::new(),
            sources: Vec::new(),
            source_path: PathBuf::new(),
        }),
        Value::Object(object) => {
            let kind = object
                .get("type")
                .or_else(|| object.get("transport"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let mut command = object
                .get("command")
                .and_then(Value::as_str)
                .map(str::to_string);
            let mut args = object
                .get("args")
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if let Some(Value::Array(parts)) = object.get("command") {
                let mut parts = parts.iter().filter_map(Value::as_str);
                command = parts.next().map(str::to_string);
                if args.is_empty() {
                    args = parts.map(str::to_string).collect();
                }
            }
            let url = object
                .get("url")
                .or_else(|| object.get("serverUrl"))
                .or_else(|| object.get("httpUrl"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let transport = match kind.as_str() {
                "remote" | "http" | "streamable-http" | "streamable_http" | "streamablehttp" => {
                    Some(McpTransport::Http)
                }
                "sse" => Some(McpTransport::Sse),
                "local" | "stdio" | "command" => Some(McpTransport::Stdio),
                _ => {
                    if command.is_some() {
                        Some(McpTransport::Stdio)
                    } else if url.is_some() {
                        Some(McpTransport::Http)
                    } else {
                        None
                    }
                }
            };
            let enabled = object
                .get("enabled")
                .and_then(Value::as_bool)
                .or_else(|| {
                    object
                        .get("disabled")
                        .and_then(Value::as_bool)
                        .map(|disabled| !disabled)
                })
                .unwrap_or(true);
            let server = McpServer {
                name: object
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(name)
                    .to_string(),
                transport,
                command,
                args,
                env: json_string_map(object.get("env").or_else(|| object.get("environment"))),
                cwd: object.get("cwd").and_then(Value::as_str).map(PathBuf::from),
                url,
                headers: json_string_map(object.get("headers")),
                enabled,
                startup_timeout_ms: object
                    .get("startup_timeout_sec")
                    .and_then(Value::as_u64)
                    .map(|seconds| seconds.max(1) * 1_000)
                    .or_else(|| object.get("startup_timeout_ms").and_then(Value::as_u64)),
                call_timeout_ms: object
                    .get("call_timeout_sec")
                    .and_then(Value::as_u64)
                    .map(|seconds| seconds.max(1) * 1_000)
                    .or_else(|| object.get("call_timeout_ms").and_then(Value::as_u64)),
                source: String::new(),
                sources: Vec::new(),
                source_path: PathBuf::new(),
            };
            server.is_reachable_definition().then_some(server)
        }
        _ => None,
    }
}

fn json_string_map(value: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(object) = value.and_then(Value::as_object) else {
        return out;
    };
    for (key, value) in object {
        if let Some(value) = scalar_string(value) {
            out.insert(key.clone(), value);
        }
    }
    out
}

fn toml_string_map(value: Option<&toml::Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(table) = value.and_then(toml::Value::as_table) else {
        return out;
    };
    for (key, value) in table {
        if let Some(value) = value
            .as_str()
            .map(str::to_string)
            .or_else(|| value.as_integer().map(|number| number.to_string()))
            .or_else(|| value.as_bool().map(|flag| flag.to_string()))
        {
            out.insert(key.clone(), value);
        }
    }
    out
}

fn toml_string_array(value: Option<&toml::Value>) -> Vec<String> {
    value
        .and_then(toml::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    item.as_str()
                        .map(str::to_string)
                        .or_else(|| item.as_integer().map(|number| number.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn scalar_string(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::to_string)
        .or_else(|| value.as_bool().map(|flag| flag.to_string()))
        .or_else(|| value.as_i64().map(|number| number.to_string()))
        .or_else(|| value.as_u64().map(|number| number.to_string()))
}

/// Minimal JSONC support for OpenCode/VS Code configs: line comments, block
/// comments, and trailing commas. String contents are preserved verbatim.
pub fn strip_jsonc(text: &str) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while index < chars.len() {
        let ch = chars[index];
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                out.push('"');
                index += 1;
            }
            '/' if chars.get(index + 1) == Some(&'/') => {
                while index < chars.len() && chars[index] != '\n' {
                    index += 1;
                }
            }
            '/' if chars.get(index + 1) == Some(&'*') => {
                index += 2;
                while index + 1 < chars.len() && !(chars[index] == '*' && chars[index + 1] == '/') {
                    index += 1;
                }
                index = (index + 2).min(chars.len());
            }
            ',' => {
                let mut lookahead = index + 1;
                while lookahead < chars.len() && chars[lookahead].is_whitespace() {
                    lookahead += 1;
                }
                if !matches!(chars.get(lookahead), Some('}') | Some(']')) {
                    out.push(',');
                }
                index += 1;
            }
            _ => {
                out.push(ch);
                index += 1;
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// MCP client transports
// ---------------------------------------------------------------------------

/// One tool as advertised by an MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_input_schema")]
    pub input_schema: Value,
    /// MCP tool annotation. Read-only roles only see tools that declare it.
    #[serde(default)]
    pub read_only: bool,
    /// True when the raw schema advertised by the MCP server required RE2
    /// regex sanitization (e.g. Perl lookaround `(?!`). Used to exclude known
    /// non-RE2 servers from raw ACP `params.mcpServers` forwarding with zero
    /// extra cold spawns on the hot path.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub had_non_re2_schema: bool,
}

/// One ranked search hit returned by [`McpRegistry::search_tools`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpToolMatch {
    pub server: String,
    pub name: String,
    pub qualified_name: String,
    pub description: String,
    pub input_schema: Value,
    pub read_only: bool,
}

fn default_input_schema() -> Value {
    json!({"type": "object", "additionalProperties": true})
}

impl McpToolInfo {
    fn from_value(value: &Value) -> Option<Self> {
        let name = value
            .get("name")
            .and_then(Value::as_str)?
            .trim()
            .to_string();
        if name.is_empty() {
            return None;
        }
        let description = truncate_text(
            value
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or(""),
            4_000,
        );
        let raw_schema = value
            .get("inputSchema")
            .or_else(|| value.get("input_schema"))
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(default_input_schema);
        let (input_schema, had_non_re2_schema) = sanitize_mcp_input_schema_tracked(&raw_schema);
        let read_only = value
            .pointer("/annotations/readOnlyHint")
            .and_then(Value::as_bool)
            .or_else(|| value.get("readOnlyHint").and_then(Value::as_bool))
            .unwrap_or(false);
        Some(Self {
            name,
            description,
            input_schema,
            read_only,
            had_non_re2_schema,
        })
    }
}

/// The rendered form of one `tools/call` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCallResult {
    pub content: String,
    pub is_error: bool,
    pub images: Vec<ImagePart>,
}

impl McpCallResult {
    fn from_value(value: &Value) -> Self {
        let is_error = value
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut text = String::new();
        let mut images = Vec::new();
        if let Some(content) = value.get("content") {
            collect_content(content, &mut text, &mut images);
        }
        if text.trim().is_empty() {
            if let Some(structured) = value.get("structuredContent") {
                if !structured.is_null() {
                    text = serde_json::to_string_pretty(structured)
                        .unwrap_or_else(|_| structured.to_string());
                }
            }
        }
        if text.trim().is_empty() && images.is_empty() {
            text = "(MCP tool returned no content)".to_string();
        }
        Self {
            content: truncate_output(text),
            is_error,
            images,
        }
    }
}

fn collect_content(content: &Value, text: &mut String, images: &mut Vec<ImagePart>) {
    if let Value::String(value) = content {
        push_text(text, value);
        return;
    }
    let Some(items) = content.as_array() else {
        push_text(text, content.to_string());
        return;
    };
    for item in items {
        match item.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                if let Some(value) = item.get("text").and_then(Value::as_str) {
                    push_text(text, value);
                }
            }
            "image" => {
                if let (Some(mime), Some(data)) = (
                    item.get("mimeType")
                        .or_else(|| item.get("mime_type"))
                        .and_then(Value::as_str),
                    item.get("data").and_then(Value::as_str),
                ) {
                    let data = data
                        .strip_prefix("data:")
                        .and_then(|rest| rest.split_once(",").map(|(_, data)| data))
                        .unwrap_or(data);
                    if data.len() > MAX_IMAGE_ATTACHMENT_BYTES.saturating_mul(4) / 3 {
                        push_text(
                            text,
                            format!("[image {mime} omitted: exceeds attachment limit]"),
                        );
                    } else if images.len() >= 8 {
                        push_text(
                            text,
                            format!("[image {mime} omitted: per-call image limit]"),
                        );
                    } else {
                        images.push(ImagePart::new(mime, data));
                    }
                }
            }
            "resource" => {
                let resource = item.get("resource").unwrap_or(item);
                if let Some(value) = resource.get("text").and_then(Value::as_str) {
                    push_text(text, value);
                } else if let Some(uri) = resource.get("uri").and_then(Value::as_str) {
                    push_text(text, format!("[resource {uri}]"));
                }
            }
            "resource_link" => {
                let uri = item
                    .get("uri")
                    .and_then(Value::as_str)
                    .unwrap_or("(no uri)");
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                push_text(text, format!("[resource {name} {uri}]").trim());
            }
            "audio" => {
                let mime = item
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("audio");
                push_text(text, format!("[audio {mime}]"));
            }
            other => {
                if !other.is_empty() {
                    if let Some(value) = item.get("text").and_then(Value::as_str) {
                        push_text(text, value);
                    }
                }
            }
        }
    }
}

fn push_text(text: &mut String, value: impl AsRef<str>) {
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(value.as_ref());
}

fn id_matches(value: &Value, id: u64) -> bool {
    value.get("id").and_then(Value::as_u64) == Some(id)
        || value
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|candidate| candidate == id.to_string())
}

fn rpc_result(value: Value, method: &str) -> Result<Value> {
    if let Some(error) = value.get("error") {
        let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(RuntimeError::Mcp(format!(
            "{method} failed ({code}): {message}"
        )));
    }
    Ok(value.get("result").cloned().unwrap_or(Value::Null))
}

fn initialize_params(version: &str) -> Value {
    json!({
        "protocolVersion": version,
        "capabilities": {},
        "clientInfo": {
            "name": "morpheus",
            "version": env!("CARGO_PKG_VERSION"),
        }
    })
}

fn initialize_versions() -> impl Iterator<Item = &'static str> {
    std::iter::once(MCP_PROTOCOL_VERSION).chain(MCP_PROTOCOL_FALLBACKS.iter().copied())
}

/// Expand `${VAR}` and `${VAR:-default}` in a config value from the process
/// environment. Kept at connect time so secrets never appear in `/mcp show`.
fn expand_env(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let expression = &after[..end];
        let (name, default) = match expression.split_once(":-") {
            Some((name, default)) => (name, Some(default)),
            None => (expression, None),
        };
        match std::env::var(name) {
            Ok(value) => out.push_str(&value),
            Err(_) => out.push_str(default.unwrap_or("")),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn expand_map(map: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    map.iter()
        .map(|(key, value)| (key.clone(), expand_env(value)))
        .collect()
}

struct StdioClient {
    child: Option<Child>,
    stdin: ChildStdin,
    rx: Receiver<Value>,
    next_id: u64,
    label: String,
    call_timeout: Duration,
}

impl StdioClient {
    fn connect(server: &McpServer) -> Result<Self> {
        let command = server
            .command
            .as_deref()
            .filter(|command| !command.trim().is_empty())
            .ok_or_else(|| RuntimeError::Mcp(format!("{} has no command", server.name)))?;
        let command = expand_env(command);
        let args = server
            .args
            .iter()
            .map(|arg| expand_env(arg))
            .collect::<Vec<_>>();
        let env = expand_map(&server.env);
        let mut process = Command::new(&command);
        // Strip inherited host secrets and HERDR_* vars before applying explicit
        // per-server env overrides configured by the operator.
        crate::hooks::strip_sensitive_env(&mut process);
        process
            .args(&args)
            .envs(&env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(cwd) = &server.cwd {
            process.current_dir(expand_env(&cwd.display().to_string()));
        }
        crate::hooks::spawn_in_own_process_group(&mut process);
        let mut child = process.spawn().map_err(|error| {
            RuntimeError::Mcp(format!("{}: cannot start {command}: {error}", server.name))
        })?;
        let Some(stdin) = child.stdin.take() else {
            let _ = crate::hooks::kill_process_tree(&mut child);
            return Err(RuntimeError::Mcp(format!("{}: no stdin pipe", server.name)));
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = crate::hooks::kill_process_tree(&mut child);
            return Err(RuntimeError::Mcp(format!(
                "{}: no stdout pipe",
                server.name
            )));
        };
        let (tx, rx) = mpsc::sync_channel(256);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(line)) = read_bounded_line(&mut reader, MAX_MCP_LINE_BYTES) {
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    if tx.send(value).is_err() {
                        break;
                    }
                }
            }
        });
        let mut client = Self {
            child: Some(child),
            stdin,
            rx,
            next_id: 0,
            label: server.name.clone(),
            call_timeout: server.call_timeout(),
        };
        if let Err(error) = client.initialize(server.startup_timeout()) {
            if let Some(mut child) = client.child.take() {
                let _ = crate::hooks::kill_process_tree(&mut child);
            }
            return Err(error);
        }
        Ok(client)
    }

    fn write_value(&mut self, value: &Value) -> Result<()> {
        serde_json::to_writer(&mut self.stdin, value)?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()?;
        Ok(())
    }

    fn initialize(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut last_error = None;
        for version in initialize_versions() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let result =
                self.request_with_timeout("initialize", initialize_params(version), remaining);
            match result {
                Ok(_) => {
                    self.notify("notifications/initialized", json!({}))?;
                    return Ok(());
                }
                Err(error) => {
                    if is_fatal_initialize_error(&error) {
                        return Err(error);
                    }
                    last_error = Some(error);
                }
            }
        }
        Err(last_error
            .unwrap_or_else(|| RuntimeError::Mcp(format!("{}: initialize timed out", self.label))))
    }

    fn request_with_timeout(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.write_value(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(RuntimeError::Mcp(format!(
                    "{}: {method} timed out after {} ms",
                    self.label,
                    timeout.as_millis()
                )));
            }
            match self.rx.recv_timeout(remaining) {
                Ok(value) => {
                    if value.get("method").is_some() && value.get("id").is_some() {
                        let _ = self.write_value(&json!({
                            "jsonrpc": "2.0",
                            "id": value.get("id").cloned().unwrap_or(Value::Null),
                            "error": {"code": -32601, "message": "method not supported"},
                        }));
                        continue;
                    }
                    if !id_matches(&value, id) {
                        continue;
                    }
                    return rpc_result(value, method);
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(RuntimeError::Mcp(format!(
                        "{}: {method} timed out after {} ms",
                        self.label,
                        timeout.as_millis()
                    )));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(RuntimeError::Mcp(format!(
                        "{}: server exited during {method}",
                        self.label
                    )));
                }
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.request_with_timeout(method, params, self.call_timeout)
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.write_value(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
    }
}

impl Drop for StdioClient {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = crate::hooks::kill_process_tree(&mut child);
        }
    }
}

struct HttpClient {
    agent: ureq::Agent,
    url: String,
    headers: BTreeMap<String, String>,
    session_id: Option<String>,
    protocol_version: Option<String>,
    next_id: u64,
    label: String,
    call_timeout: Duration,
}

fn http_agent(timeout: Duration) -> ureq::Agent {
    crate::http::hardened_agent_config()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(timeout))
        .build()
        .into()
}

impl HttpClient {
    fn connect(server: &McpServer) -> Result<Self> {
        let url = server
            .url
            .as_deref()
            .filter(|url| !url.trim().is_empty())
            .ok_or_else(|| RuntimeError::Mcp(format!("{} has no url", server.name)))?;
        let agent = http_agent(server.startup_timeout());
        let mut client = Self {
            agent,
            url: expand_env(url),
            headers: expand_map(&server.headers),
            session_id: None,
            protocol_version: None,
            next_id: 0,
            label: server.name.clone(),
            call_timeout: server.call_timeout(),
        };
        client.initialize(server.startup_timeout())?;
        client.agent = http_agent(client.call_timeout);
        Ok(client)
    }

    fn initialize(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut last_error = None;
        for version in initialize_versions() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            self.agent = http_agent(remaining);
            match self.request_with_timeout("initialize", initialize_params(version), remaining) {
                Ok(result) => {
                    self.protocol_version = Some(
                        result
                            .get("protocolVersion")
                            .and_then(Value::as_str)
                            .unwrap_or(version)
                            .to_string(),
                    );
                    self.notify("notifications/initialized", json!({}))?;
                    return Ok(());
                }
                Err(error) => {
                    if is_fatal_initialize_error(&error) {
                        return Err(error);
                    }
                    last_error = Some(error);
                }
            }
        }
        Err(last_error
            .unwrap_or_else(|| RuntimeError::Mcp(format!("{}: initialize timed out", self.label))))
    }

    fn post(&mut self, payload: &Value, want_id: Option<u64>) -> Result<Option<Value>> {
        let has_content_type = self
            .headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("content-type"));
        let has_accept = self
            .headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("accept"));
        let mut request = self.agent.post(&self.url);
        if !has_content_type {
            request = request.header("content-type", "application/json");
        }
        if !has_accept {
            request = request.header("accept", "application/json, text/event-stream");
        }
        for (key, value) in &self.headers {
            request = request.header(key, value);
        }
        if let Some(session_id) = &self.session_id {
            request = request.header("mcp-session-id", session_id);
        }
        if let Some(version) = &self.protocol_version {
            request = request.header("mcp-protocol-version", version);
        }
        let response = match crate::http::send_json_ureq(request, payload) {
            Ok(response) => {
                if matches!(response.status().as_u16(), 202 | 204) {
                    return Ok(None);
                }
                response
            }
            Err(crate::http::SafeUreqError::Status(code, response)) => {
                let detail = crate::http::read_response_string(*response)
                    .unwrap_or_else(|_| "(unreadable body)".into());
                return Err(RuntimeError::Mcp(format!(
                    "{} returned HTTP {code}: {}",
                    self.label,
                    truncate_text(&detail, 800)
                )));
            }
            Err(crate::http::SafeUreqError::Transport(error)) => {
                return Err(RuntimeError::Mcp(format!(
                    "{} transport error: {error}",
                    self.label
                )));
            }
            Err(crate::http::SafeUreqError::MalformedResponse(reason)) => {
                return Err(RuntimeError::Mcp(format!("{}: {reason}", self.label)));
            }
        };
        if let Some(session_id) = crate::http::response_header(&response, "mcp-session-id") {
            self.session_id = Some(session_id.to_string());
        }
        let content_type = crate::http::response_header(&response, "content-type")
            .unwrap_or("application/json")
            .to_ascii_lowercase();
        if content_type.contains("text/event-stream") {
            if want_id.is_none() {
                let _ = crate::http::read_response_string(response);
                return Ok(None);
            }
            return parse_sse_reader(response.into_body().into_reader(), want_id, &self.label)
                .map(Some);
        }
        let text = crate::http::read_response_string(response)
            .map_err(|error| RuntimeError::Mcp(format!("{} read response: {error}", self.label)))?;
        if text.trim().is_empty() {
            return Ok(None);
        }
        let value = serde_json::from_str::<Value>(&text).map_err(|error| {
            RuntimeError::Mcp(format!(
                "{} decode response: {error}: {}",
                self.label,
                truncate_text(&text, 400)
            ))
        })?;
        Ok(Some(value))
    }

    fn request_with_timeout(
        &mut self,
        method: &str,
        params: Value,
        _timeout: Duration,
    ) -> Result<Value> {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let Some(value) = self.post(&payload, Some(id))? else {
            return Err(RuntimeError::Mcp(format!(
                "{}: {method} returned no response",
                self.label
            )));
        };
        let selected = select_response(value, id).ok_or_else(|| {
            RuntimeError::Mcp(format!(
                "{}: {method} returned no matching response",
                self.label
            ))
        })?;
        rpc_result(selected, method)
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.request_with_timeout(method, params, self.call_timeout)
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let _ = self.post(&payload, None)?;
        Ok(())
    }
}

struct SseClient {
    agent: ureq::Agent,
    message_url: String,
    headers: BTreeMap<String, String>,
    session_id: Option<String>,
    rx: Receiver<Value>,
    next_id: u64,
    label: String,
    call_timeout: Duration,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl SseClient {
    fn connect(server: &McpServer) -> Result<Self> {
        use std::sync::atomic::{AtomicBool, Ordering};

        let url = server
            .url
            .as_deref()
            .filter(|url| !url.trim().is_empty())
            .ok_or_else(|| RuntimeError::Mcp(format!("{} has no url", server.name)))?;
        let (endpoint_tx, endpoint_rx) = mpsc::channel::<std::result::Result<String, String>>();
        let (tx, rx) = mpsc::sync_channel::<Value>(256);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let stream_url = expand_env(url);
        let stream_base = stream_url.clone();
        let stream_headers = expand_map(&server.headers);
        let label = server.name.clone();
        std::thread::spawn(move || {
            let agent: ureq::Agent = crate::http::hardened_agent_config()
                .timeout_connect(Some(Duration::from_secs(10)))
                .timeout_per_read(Some(Duration::from_secs(60 * 60)))
                .build()
                .into();
            let has_accept = stream_headers
                .keys()
                .any(|k| k.eq_ignore_ascii_case("accept"));
            let mut request = agent.get(&stream_url);
            if !has_accept {
                request = request.header("accept", "text/event-stream");
            }
            for (key, value) in &stream_headers {
                request = request.header(key, value);
            }
            let response = match crate::http::call_ureq(request) {
                Ok(response) => response,
                Err(crate::http::SafeUreqError::Status(code, _)) => {
                    let _ = endpoint_tx.send(Err(format!("SSE connect failed: HTTP {code}")));
                    return;
                }
                Err(crate::http::SafeUreqError::Transport(error)) => {
                    let _ = endpoint_tx.send(Err(format!("SSE connect failed: {error}")));
                    return;
                }
                Err(crate::http::SafeUreqError::MalformedResponse(reason)) => {
                    let _ = endpoint_tx.send(Err(format!("SSE connect failed: {reason}")));
                    return;
                }
            };
            let mut reader = BufReader::new(response.into_body().into_reader());
            let mut event = String::new();
            let mut data: Vec<String> = Vec::new();
            while let Ok(Some(line)) = read_bounded_line(&mut reader, MAX_MCP_LINE_BYTES) {
                if stop_thread.load(Ordering::Relaxed) {
                    break;
                }
                if line.is_empty() {
                    let joined = data.join("\n");
                    if event == "endpoint" {
                        let _ = endpoint_tx.send(Ok(joined.clone()));
                    } else if (event.is_empty() || event == "message") && !joined.is_empty() {
                        if let Ok(value) = serde_json::from_str::<Value>(&joined) {
                            if tx.send(value).is_err() {
                                break;
                            }
                        }
                    }
                    event.clear();
                    data.clear();
                    continue;
                }
                if let Some(rest) = line.strip_prefix("event:") {
                    event = rest.trim().to_string();
                } else if let Some(rest) = line.strip_prefix("data:") {
                    data.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
                }
            }
        });
        let endpoint = match endpoint_rx.recv_timeout(server.startup_timeout()) {
            Ok(Ok(endpoint)) => endpoint,
            Ok(Err(error)) => {
                stop.store(true, Ordering::Relaxed);
                return Err(RuntimeError::Mcp(format!("{label}: {error}")));
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                return Err(RuntimeError::Mcp(format!(
                    "{}: SSE endpoint did not arrive within {} ms",
                    label,
                    server.startup_timeout().as_millis()
                )));
            }
        };
        let message_url = match resolve_endpoint(&stream_base, &endpoint, &label) {
            Ok(resolved) => resolved,
            Err(error) => {
                stop.store(true, Ordering::Relaxed);
                return Err(error);
            }
        };
        let agent = http_agent(server.startup_timeout());
        let mut client = Self {
            agent,
            message_url,
            headers: expand_map(&server.headers),
            session_id: None,
            rx,
            next_id: 0,
            label,
            call_timeout: server.call_timeout(),
            stop,
        };
        client.initialize(server.startup_timeout())?;
        client.agent = http_agent(client.call_timeout);
        Ok(client)
    }

    fn initialize(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut last_error = None;
        for version in initialize_versions() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            self.agent = http_agent(remaining);
            match self.request_with_timeout("initialize", initialize_params(version), remaining) {
                Ok(_) => {
                    self.notify("notifications/initialized", json!({}))?;
                    return Ok(());
                }
                Err(error) => {
                    if is_fatal_initialize_error(&error) {
                        return Err(error);
                    }
                    last_error = Some(error);
                }
            }
        }
        Err(last_error
            .unwrap_or_else(|| RuntimeError::Mcp(format!("{}: initialize timed out", self.label))))
    }

    fn post(&mut self, payload: &Value) -> Result<Option<Value>> {
        let has_content_type = self
            .headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("content-type"));
        let has_accept = self
            .headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("accept"));
        let mut request = self.agent.post(&self.message_url);
        if !has_content_type {
            request = request.header("content-type", "application/json");
        }
        if !has_accept {
            request = request.header("accept", "application/json, text/event-stream");
        }
        for (key, value) in &self.headers {
            request = request.header(key, value);
        }
        if let Some(session_id) = &self.session_id {
            request = request.header("mcp-session-id", session_id);
        }
        match crate::http::send_json_ureq(request, payload) {
            Ok(response) => {
                if matches!(response.status().as_u16(), 202 | 204) {
                    return Ok(None);
                }
                if let Some(session_id) = crate::http::response_header(&response, "mcp-session-id")
                {
                    self.session_id = Some(session_id.to_string());
                }
                let text = crate::http::read_response_string(response).unwrap_or_default();
                if text.trim().is_empty() {
                    Ok(None)
                } else {
                    Ok(serde_json::from_str::<Value>(&text).ok())
                }
            }
            Err(crate::http::SafeUreqError::Status(code, response)) => {
                let detail = crate::http::read_response_string(*response)
                    .unwrap_or_else(|_| "(unreadable body)".into());
                Err(RuntimeError::Mcp(format!(
                    "{} returned HTTP {code}: {}",
                    self.label,
                    truncate_text(&detail, 800)
                )))
            }
            Err(crate::http::SafeUreqError::Transport(error)) => Err(RuntimeError::Mcp(format!(
                "{} transport error: {error}",
                self.label
            ))),
            Err(crate::http::SafeUreqError::MalformedResponse(reason)) => {
                Err(RuntimeError::Mcp(format!("{}: {reason}", self.label)))
            }
        }
    }

    fn request_with_timeout(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(value) = self.post(&payload)? {
            if let Some(selected) = select_response(value, id) {
                return rpc_result(selected, method);
            }
        }
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(RuntimeError::Mcp(format!(
                    "{}: {method} timed out after {} ms",
                    self.label,
                    timeout.as_millis()
                )));
            }
            match self.rx.recv_timeout(remaining) {
                Ok(value) => {
                    if value.get("method").is_some() && value.get("id").is_some() {
                        let _ = self.post(&json!({
                            "jsonrpc": "2.0",
                            "id": value.get("id").cloned().unwrap_or(Value::Null),
                            "error": {"code": -32601, "message": "method not supported"},
                        }));
                        continue;
                    }
                    if !id_matches(&value, id) {
                        continue;
                    }
                    return rpc_result(value, method);
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(RuntimeError::Mcp(format!(
                        "{}: {method} timed out after {} ms",
                        self.label,
                        timeout.as_millis()
                    )));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(RuntimeError::Mcp(format!(
                        "{}: SSE stream closed during {method}",
                        self.label
                    )));
                }
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.request_with_timeout(method, params, self.call_timeout)
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let _ = self.post(&payload)?;
        Ok(())
    }
}

impl Drop for SseClient {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

enum McpClient {
    Stdio(StdioClient),
    Http(HttpClient),
    Sse(SseClient),
}

impl McpClient {
    fn connect(server: &McpServer) -> Result<Self> {
        match server.effective_transport() {
            McpTransport::Stdio => StdioClient::connect(server).map(Self::Stdio),
            McpTransport::Http => HttpClient::connect(server).map(Self::Http),
            McpTransport::Sse => SseClient::connect(server).map(Self::Sse),
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        match self {
            Self::Stdio(client) => client.request(method, params),
            Self::Http(client) => client.request(method, params),
            Self::Sse(client) => client.request(method, params),
        }
    }

    fn list_tools(&mut self) -> Result<Vec<McpToolInfo>> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0usize;
        loop {
            pages += 1;
            if pages > 64 {
                return Ok(tools);
            }
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let result = self.request("tools/list", params)?;
            if let Some(items) = result.get("tools").and_then(Value::as_array) {
                for item in items {
                    if let Some(tool) = McpToolInfo::from_value(item) {
                        tools.push(tool);
                        if tools.len() >= MAX_MCP_TOOLS {
                            return Ok(tools);
                        }
                    }
                }
            }
            cursor = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|cursor| !cursor.is_empty())
                .map(str::to_string);
            if cursor.is_none() {
                return Ok(tools);
            }
        }
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Result<McpCallResult> {
        let result = self.request("tools/call", json!({"name": name, "arguments": arguments}))?;
        Ok(McpCallResult::from_value(&result))
    }
}

fn select_response(value: Value, id: u64) -> Option<Value> {
    if let Value::Array(items) = value {
        return items
            .into_iter()
            .find(|item| item.get("method").is_none() && id_matches(item, id));
    }
    if value.get("method").is_some() {
        return None;
    }
    if id_matches(&value, id) || value.get("id").is_none() {
        return Some(value);
    }
    None
}

fn is_fatal_initialize_error(error: &RuntimeError) -> bool {
    match error {
        RuntimeError::Io(_) => true,
        RuntimeError::Mcp(msg) => {
            msg.contains("timed out")
                || msg.contains("server exited")
                || msg.contains("SSE stream closed")
                || msg.contains("transport error")
        }
        _ => false,
    }
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    let limit = max_bytes.saturating_add(1) as u64;
    let read = reader.take(limit).read_until(b'\n', &mut buf)?;
    if read == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes && !buf.ends_with(b"\n") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("MCP line exceeded {max_bytes} bytes"),
        ));
    }
    if buf.ends_with(b"\n") {
        buf.pop();
        if buf.ends_with(b"\r") {
            buf.pop();
        }
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

fn parse_sse_reader(reader: impl Read, want_id: Option<u64>, label: &str) -> Result<Value> {
    let mut reader = BufReader::new(reader);
    let mut event = String::new();
    let mut data: Vec<String> = Vec::new();
    while let Some(line) = read_bounded_line(&mut reader, MAX_MCP_LINE_BYTES)
        .map_err(|error| RuntimeError::Mcp(format!("{label}: read SSE stream: {error}")))?
    {
        if line.is_empty() {
            let joined = data.join("\n");
            if (event.is_empty() || event == "message") && !joined.is_empty() {
                if let Ok(value) = serde_json::from_str::<Value>(&joined) {
                    match want_id {
                        Some(id) => {
                            if let Some(selected) = select_response(value, id) {
                                return Ok(selected);
                            }
                        }
                        None => return Ok(Value::Null),
                    }
                }
            }
            event.clear();
            data.clear();
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            event = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("data:") {
            data.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
        }
    }
    Err(RuntimeError::Mcp(format!(
        "{label}: SSE stream ended without a response"
    )))
}

fn parse_http_origin(url: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => 80u16,
        "https" => 443u16,
        _ => return None,
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if hostport.is_empty() {
        return None;
    }
    let (host, port) = if let Some(rest) = hostport.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = format!("[{}]", rest[..end].to_ascii_lowercase());
        let after = &rest[end + 1..];
        let port = if let Some(port_str) = after.strip_prefix(':') {
            port_str.parse::<u16>().ok()?
        } else if after.is_empty() {
            default_port
        } else {
            return None;
        };
        (host, port)
    } else if let Some((host, port_str)) = hostport.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            return None;
        }
        (host.to_ascii_lowercase(), port_str.parse::<u16>().ok()?)
    } else {
        (hostport.to_ascii_lowercase(), default_port)
    };
    Some((scheme, host, port))
}

fn resolve_endpoint(base: &str, endpoint: &str, label: &str) -> Result<String> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return Err(RuntimeError::Mcp(format!(
            "{label}: SSE server sent an empty endpoint"
        )));
    }
    if endpoint.starts_with("//") {
        return Err(RuntimeError::Mcp(format!(
            "{label}: SSE endpoint rejected (protocol-relative redirect)"
        )));
    }
    if endpoint.contains("://") {
        let Some(base_origin) = parse_http_origin(base) else {
            return Err(RuntimeError::Mcp(format!(
                "{label}: invalid SSE base URL origin"
            )));
        };
        let Some(target_origin) = parse_http_origin(endpoint) else {
            return Err(RuntimeError::Mcp(format!(
                "{label}: SSE endpoint rejected (unsupported scheme or invalid origin)"
            )));
        };
        if base_origin != target_origin {
            return Err(RuntimeError::Mcp(format!(
                "{label}: SSE endpoint rejected (cross-origin redirect blocked)"
            )));
        }
        return Ok(endpoint.to_string());
    }
    let Some((scheme, rest)) = base.split_once("://") else {
        return Err(RuntimeError::Mcp(format!("{label}: invalid SSE base URL")));
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let origin = format!("{scheme}://{}", &rest[..authority_end]);
    if endpoint.starts_with('/') {
        Ok(format!("{origin}{endpoint}"))
    } else {
        let base_no_query = base.split(['?', '#']).next().unwrap_or(base);
        let directory = base_no_query
            .rsplit_once('/')
            .filter(|(dir, _)| dir.contains("://"))
            .map(|(dir, _)| dir)
            .unwrap_or(&origin);
        Ok(format!("{directory}/{endpoint}"))
    }
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out = text.chars().take(max_chars).collect::<String>();
    out.push('…');
    out
}

// ---------------------------------------------------------------------------
// Shared sessions, tool cache, and the toolset-facing manager
// ---------------------------------------------------------------------------

type SharedClient = Arc<Mutex<McpClient>>;

fn session_cache() -> &'static Mutex<HashMap<String, SharedClient>> {
    static CACHE: OnceLock<Mutex<HashMap<String, SharedClient>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

type ToolCache = HashMap<String, (Instant, Vec<McpToolInfo>)>;

fn tool_cache() -> &'static Mutex<ToolCache> {
    static CACHE: OnceLock<Mutex<ToolCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Tool schemas change rarely but starting a server is expensive. Keep a
/// per-fingerprint disk cache so a fresh process does not spawn every server
/// just to build the tool list. Config changes flip the fingerprint; `/mcp
/// reload` removes the directory.
const DISK_TOOL_CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// A failed probe is cached on disk for much less time than a success, so
/// fixing a misconfigured server takes effect within minutes.
const DISK_TOOL_FAILURE_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Serialize, Deserialize)]
struct DiskToolCache {
    fetched_at_unix_s: u64,
    #[serde(default)]
    tools: Vec<McpToolInfo>,
    /// Present when the server failed to start or list. Persisted briefly so a
    /// broken entry costs one probe per TTL instead of one per process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// True when any raw tool schema advertised by this server required RE2
    /// sanitization. Persisted so hot-path ACP forwarding can exclude known
    /// non-RE2 servers without spawning them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    has_non_re2_schema: bool,
}

// ---------------------------------------------------------------------------
// registry snapshot cache
// ---------------------------------------------------------------------------

/// Bump when the shape of discovery changes; old snapshots are ignored.
const MCP_REGISTRY_CACHE_VERSION: u32 = 1;
/// A fingerprint match is already exact; the TTL only bounds files whose
/// mtime was preserved while their contents changed.
const MCP_REGISTRY_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MCP_REGISTRY_CACHE_PRUNE_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

#[derive(Debug, Serialize, Deserialize)]
struct DiskRegistryCache {
    version: u32,
    fetched_at_unix_s: u64,
    fingerprint: String,
    registry: McpRegistry,
    /// `source_path` is skipped by `McpServer`'s own serde (it is discovery
    /// metadata, not config); carry it alongside so a cached registry still
    /// points at the file each server came from.
    #[serde(default)]
    source_paths: BTreeMap<String, PathBuf>,
}

fn registry_cache_dir() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    if let Some(dir) =
        std::env::var_os("MORPHEUS_MCP_REGISTRY_CACHE_DIR").filter(|value| !value.is_empty())
    {
        return Some(PathBuf::from(dir));
    }
    if let Some(cache) = std::env::var_os("XDG_CACHE_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(cache).join("morpheus").join("mcp-registry"));
    }
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".cache")
                .join("morpheus")
                .join("mcp-registry")
        })
}

fn file_state(path: &Path) -> String {
    match std::fs::metadata(path) {
        Ok(meta) => format!("{}|{}|{}", path.display(), meta.len(), mtime_nanos(&meta)),
        Err(_) => format!("{}|-", path.display()),
    }
}

fn mtime_nanos(meta: &std::fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|age| age.as_nanos())
        .unwrap_or(0)
}

/// Hash every config path and plugin tree `discover_uncached` can read.
///
/// Files are identified by `(path, len, mtime)`; plugin trees by the state of
/// each `<plugin>/mcp_config.json`. Adding, removing, or editing any config
/// flips the fingerprint. Nothing else is hashed: unrelated churn in `$HOME`
/// or the workspace must not invalidate the snapshot.
///
/// When `discover_uncached` learns a new config path, add it here (and bump
/// [`MCP_REGISTRY_CACHE_VERSION`] if the change is not obvious) or the
/// snapshot can mask it.
fn registry_fingerprint(
    workspace: Option<&Path>,
    home: Option<&Path>,
    workspace_trusted: bool,
) -> String {
    use crate::hash::sha256_hex;

    let mut parts: Vec<String> = vec![
        format!("v{MCP_REGISTRY_CACHE_VERSION}"),
        format!("trusted:{workspace_trusted}"),
    ];
    if let Some(home) = home {
        let config_home = config_home(Some(home));
        let codex_home = codex_home(home);
        for file in [
            home.join(".claude.json"),
            home.join(".claude/settings.json"),
            home.join(".claude/settings.local.json"),
            codex_home.join("config.toml"),
            home.join(".pi/agent/mcp.json"),
            home.join(".pi/agent/mcp_config.json"),
            home.join(".pi/agent/settings.json"),
            home.join(".pi/mcp.json"),
            home.join(".pi/settings.json"),
            home.join(".gemini/settings.json"),
            home.join(".gemini/config/mcp_config.json"),
            home.join(".reasonix/config.toml"),
            // `discover_uncached` falls back to this literal path when
            // `.reasonix/config.toml` is absent, regardless of XDG_CONFIG_HOME.
            home.join(".config/reasonix/config.toml"),
            home.join(".copilot/mcp-config.json"),
            home.join(".cursor/mcp.json"),
            home.join(".codeium/windsurf/mcp_config.json"),
        ] {
            parts.push(file_state(&file));
        }
        if let Some(config) = &config_home {
            for file in [
                config.join("morpheus/mcp.toml"),
                config.join("opencode/opencode.json"),
                config.join("opencode/opencode.jsonc"),
                config.join("Code/User/mcp.json"),
                config.join("Code - OSS/User/mcp.json"),
                config.join("Claude/claude_desktop_config.json"),
                config.join("claude/claude_desktop_config.json"),
                config.join("reasonix/config.toml"),
            ] {
                parts.push(file_state(&file));
            }
        }
        // Only the plugin trees are dynamic: a new plugin directory has to be
        // seen even though it was absent when the snapshot was written.
        parts.push(plugin_config_state(&home.join(".gemini/config/plugins")));
        parts.push(plugin_config_state(&home.join(".gemini/extensions")));
        for flavor in [
            "antigravity",
            "antigravity-cli",
            "antigravity-ide",
            "antigravity-backup",
        ] {
            // Antigravity declares servers both at the flavor root and inside
            // each plugin; both are read, so both must invalidate the snapshot.
            parts.push(file_state(
                &home.join(format!(".gemini/{flavor}/mcp_config.json")),
            ));
            parts.push(plugin_config_state(
                &home.join(format!(".gemini/{flavor}/plugins")),
            ));
        }
    }
    if let Some(workspace) = workspace {
        let canonical =
            std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
        parts.push(format!("ws:{}", canonical.display()));
        for file in [
            canonical.join(".morpheus/mcp.toml"),
            canonical.join(".mcp.json"),
            canonical.join(".claude/settings.json"),
            canonical.join(".claude/settings.local.json"),
            canonical.join(".codex/config.toml"),
            canonical.join("opencode.json"),
            canonical.join("opencode.jsonc"),
            canonical.join(".opencode/opencode.json"),
            canonical.join(".opencode/opencode.jsonc"),
            canonical.join(".pi/mcp.json"),
            canonical.join(".gemini/settings.json"),
            canonical.join(".agents/mcp_config.json"),
            canonical.join("reasonix.toml"),
            canonical.join(".cursor/mcp.json"),
            canonical.join(".vscode/mcp.json"),
        ] {
            parts.push(file_state(&file));
        }
    }
    sha256_hex(parts.join("\n").as_bytes())
}

/// State of every `<plugin>/mcp_config.json` under a plugin root. One
/// `read_dir` plus one stat per plugin, instead of recursing into each tree.
fn plugin_config_state(root: &Path) -> String {
    let mut out = format!("p:{}|", root.display());
    if root.is_symlink() {
        out.push_str("-;");
        return out;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        out.push_str("-;");
        return out;
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten().take(MAX_MCP_PLUGIN_DIRS) {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        paths.push(entry.path().join("mcp_config.json"));
    }
    paths.sort();
    for path in paths {
        out.push_str(&file_state(&path));
        out.push(';');
    }
    out
}

fn read_cached_registry(dir: &Path, fingerprint: &str) -> Option<McpRegistry> {
    let text = std::fs::read_to_string(dir.join(format!("{fingerprint}.json"))).ok()?;
    let cache: DiskRegistryCache = serde_json::from_str(&text).ok()?;
    if cache.version != MCP_REGISTRY_CACHE_VERSION || cache.fingerprint != fingerprint {
        return None;
    }
    let now = crate::now_unix_ms() / 1000;
    if now.saturating_sub(cache.fetched_at_unix_s) > MCP_REGISTRY_CACHE_TTL.as_secs() {
        return None;
    }
    let mut registry = cache.registry;
    for server in &mut registry.servers {
        if let Some(path) = cache.source_paths.get(&server.name) {
            server.source_path = path.clone();
        }
    }
    Some(registry)
}

fn write_cached_registry(dir: &Path, fingerprint: &str, registry: &McpRegistry) {
    let _ = std::fs::create_dir_all(dir);
    let cache = DiskRegistryCache {
        version: MCP_REGISTRY_CACHE_VERSION,
        fetched_at_unix_s: crate::now_unix_ms() / 1000,
        fingerprint: fingerprint.to_string(),
        registry: registry.clone(),
        source_paths: registry
            .servers()
            .iter()
            .filter(|server| !server.source_path.as_os_str().is_empty())
            .map(|server| (server.name.clone(), server.source_path.clone()))
            .collect(),
    };
    let Ok(bytes) = serde_json::to_vec(&cache) else {
        return;
    };
    let tmp = dir.join(format!(".{fingerprint}.tmp.{}", std::process::id()));
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, dir.join(format!("{fingerprint}.json")));
    }
    prune_registry_cache(dir);
}

fn prune_registry_cache(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let stale = meta
            .modified()
            .ok()
            .and_then(|time| now.duration_since(time).ok())
            .is_some_and(|age| age > MCP_REGISTRY_CACHE_PRUNE_AGE);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn disk_tool_cache_dir() -> Option<PathBuf> {
    // Unit tests must never touch the developer's real cache.
    if cfg!(test) {
        return None;
    }
    if let Some(dir) = std::env::var_os("MORPHEUS_MCP_CACHE_DIR").filter(|value| !value.is_empty())
    {
        return Some(PathBuf::from(dir));
    }
    if let Some(cache) = std::env::var_os("XDG_CACHE_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(cache).join("morpheus").join("mcp-tools"));
    }
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".cache")
                .join("morpheus")
                .join("mcp-tools")
        })
}

fn read_disk_tools_in(
    dir: &Path,
    key: &str,
) -> Option<std::result::Result<Vec<McpToolInfo>, String>> {
    let text = std::fs::read_to_string(dir.join(format!("{key}.json"))).ok()?;
    let cache: DiskToolCache = serde_json::from_str(&text).ok()?;
    let now = crate::now_unix_ms() / 1000;
    let ttl = if cache.error.is_some() {
        DISK_TOOL_FAILURE_TTL
    } else {
        DISK_TOOL_CACHE_TTL
    };
    if now.saturating_sub(cache.fetched_at_unix_s) > ttl.as_secs() {
        return None;
    }
    match cache.error {
        Some(error) => Some(Err(error)),
        None => {
            let mut tools = sanitize_tool_info_vec(cache.tools);
            if cache.has_non_re2_schema && !tools.iter().any(|t| t.had_non_re2_schema) {
                if let Some(first) = tools.first_mut() {
                    first.had_non_re2_schema = true;
                }
            }
            Some(Ok(tools))
        }
    }
}

fn write_disk_tools_in(dir: &Path, key: &str, tools: &[McpToolInfo]) {
    let has_non_re2_schema = tools.iter().any(|tool| tool.had_non_re2_schema);
    write_disk_tool_cache(
        dir,
        key,
        DiskToolCache {
            fetched_at_unix_s: crate::now_unix_ms() / 1000,
            tools: tools.to_vec(),
            error: None,
            has_non_re2_schema,
        },
    );
}

fn write_disk_tool_failure_in(dir: &Path, key: &str, error: &str) {
    write_disk_tool_cache(
        dir,
        key,
        DiskToolCache {
            fetched_at_unix_s: crate::now_unix_ms() / 1000,
            tools: Vec::new(),
            error: Some(error.to_string()),
            has_non_re2_schema: false,
        },
    );
}

fn write_disk_tool_cache(dir: &Path, key: &str, cache: DiskToolCache) {
    let _ = std::fs::create_dir_all(dir);
    let Ok(bytes) = serde_json::to_vec(&cache) else {
        return;
    };
    let tmp = dir.join(format!(".{key}.tmp.{}", std::process::id()));
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, dir.join(format!("{key}.json")));
    }
}

/// Remove the on-disk tool schema cache (config reload). Process exit only
/// clears memory, so the cache actually survives between runs.
pub fn clear_mcp_disk_cache() {
    if let Some(dir) = disk_tool_cache_dir() {
        let _ = std::fs::remove_dir_all(dir);
    }
    // A reload must re-read configs, not serve the parsed snapshot.
    if let Some(dir) = registry_cache_dir() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

type FailureCache = HashMap<String, (Instant, String)>;

fn failure_cache() -> &'static Mutex<FailureCache> {
    static CACHE: OnceLock<Mutex<FailureCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Drop every cached MCP session and tool schema. Called by `/mcp reload` and
/// by tests; the next turn reconnects on demand.
pub fn clear_mcp_caches() {
    if let Ok(mut cache) = session_cache().lock() {
        cache.clear();
    }
    if let Ok(mut cache) = tool_cache().lock() {
        cache.clear();
    }
    if let Ok(mut cache) = failure_cache().lock() {
        cache.clear();
    }
}

fn session_for(server: &McpServer) -> Result<SharedClient> {
    let key = server.fingerprint();
    {
        let cache = session_cache()
            .lock()
            .map_err(|_| RuntimeError::Mcp("MCP session cache poisoned".into()))?;
        if let Some(client) = cache.get(&key) {
            return Ok(Arc::clone(client));
        }
    }
    let client = Arc::new(Mutex::new(McpClient::connect(server)?));
    let mut cache = session_cache()
        .lock()
        .map_err(|_| RuntimeError::Mcp("MCP session cache poisoned".into()))?;
    Ok(cache
        .entry(key)
        .or_insert_with(|| Arc::clone(&client))
        .clone())
}

fn cached_tools_without_connect(server: &McpServer) -> Option<Vec<McpToolInfo>> {
    let key = server.fingerprint();
    if let Ok(cache) = tool_cache().lock() {
        if let Some((at, tools)) = cache.get(&key) {
            if at.elapsed() < TOOL_CACHE_TTL {
                return Some(sanitize_tool_info_vec(tools.clone()));
            }
        }
    }
    if let Some(dir) = disk_tool_cache_dir() {
        if let Some(Ok(tools)) = read_disk_tools_in(&dir, &key) {
            if let Ok(mut cache) = tool_cache().lock() {
                cache.insert(key, (Instant::now(), tools.clone()));
            }
            return Some(tools);
        }
    }
    None
}

/// Return `true` when cached tool metadata (in-memory or on-disk, never
/// spawning the server) shows that `server` advertised a non-RE2 JSON Schema
/// regex that required sanitization.
pub fn server_has_cached_non_re2_schema(server: &McpServer) -> bool {
    cached_tools_without_connect(server)
        .is_some_and(|tools| tools.iter().any(|tool| tool.had_non_re2_schema))
}

#[cfg(test)]
pub(crate) fn seed_tool_cache_for_test(server: &McpServer, tools: Vec<McpToolInfo>) {
    if let Ok(mut cache) = tool_cache().lock() {
        cache.insert(server.fingerprint(), (Instant::now(), tools));
    }
}

fn is_in_failure_cache(server: &McpServer) -> bool {
    let key = server.fingerprint();
    if let Ok(cache) = failure_cache().lock() {
        if let Some((at, _)) = cache.get(&key) {
            if at.elapsed() < TOOL_FAILURE_TTL {
                return true;
            }
        }
    }
    if let Some(dir) = disk_tool_cache_dir() {
        if matches!(read_disk_tools_in(&dir, &key), Some(Err(_))) {
            return true;
        }
    }
    false
}

fn score_tool_match(
    query_lc: &str,
    tokens: &[&str],
    server_lc: &str,
    tool: &McpToolInfo,
    qualified_name: &str,
) -> u32 {
    let name_lc = tool.name.to_ascii_lowercase();
    let qualified_lc = qualified_name.to_ascii_lowercase();
    let desc_lc = tool.description.to_ascii_lowercase();

    let mut score = 0u32;
    if name_lc == query_lc || qualified_lc == query_lc {
        score += 1000;
    } else if name_lc.starts_with(query_lc) {
        score += 500;
    } else if name_lc.contains(query_lc) {
        score += 300;
    }
    if server_lc == query_lc {
        score += 250;
    } else if server_lc.contains(query_lc) {
        score += 150;
    }
    if qualified_lc.contains(query_lc) {
        score += 200;
    }
    if desc_lc.contains(query_lc) {
        score += 100;
    }

    if !tokens.is_empty() {
        let mut matched_tokens = 0usize;
        for token in tokens {
            let mut token_score = 0u32;
            if name_lc == *token {
                token_score += 160;
            } else if name_lc
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|seg| seg == *token)
            {
                token_score += 120;
            } else if name_lc.contains(token) {
                token_score += 80;
            }
            if server_lc == *token {
                token_score += 90;
            } else if server_lc.contains(token) {
                token_score += 50;
            }
            if qualified_lc.contains(token) {
                token_score += 40;
            }
            if desc_lc.contains(token) {
                token_score += 25;
            }
            if token_score > 0 {
                matched_tokens += 1;
                score = score.saturating_add(token_score);
            }
        }
        if matched_tokens == tokens.len() && tokens.len() > 1 {
            score = score.saturating_add(200);
        }
    }

    score
}

fn list_tools_cached(server: &McpServer) -> Result<Vec<McpToolInfo>> {
    let key = server.fingerprint();
    if let Ok(cache) = tool_cache().lock() {
        if let Some((at, tools)) = cache.get(&key) {
            if at.elapsed() < TOOL_CACHE_TTL {
                return Ok(sanitize_tool_info_vec(tools.clone()));
            }
        }
    }
    if let Some(dir) = disk_tool_cache_dir() {
        match read_disk_tools_in(&dir, &key) {
            Some(Ok(tools)) => {
                if let Ok(mut cache) = tool_cache().lock() {
                    cache.insert(key.clone(), (Instant::now(), tools.clone()));
                }
                return Ok(tools);
            }
            Some(Err(message)) => {
                if let Ok(mut cache) = failure_cache().lock() {
                    cache.insert(key.clone(), (Instant::now(), message.clone()));
                }
                return Err(RuntimeError::Mcp(message));
            }
            None => {}
        }
    }
    if let Ok(cache) = failure_cache().lock() {
        if let Some((at, message)) = cache.get(&key) {
            if at.elapsed() < TOOL_FAILURE_TTL {
                return Err(RuntimeError::Mcp(message.clone()));
            }
        }
    }
    let client = match session_for(server) {
        Ok(client) => client,
        Err(error) => {
            let message = error.to_string();
            if let Ok(mut cache) = failure_cache().lock() {
                cache.insert(key.clone(), (Instant::now(), message.clone()));
            }
            if let Some(dir) = disk_tool_cache_dir() {
                write_disk_tool_failure_in(&dir, &key, &message);
            }
            return Err(error);
        }
    };
    let result = {
        let mut client = client
            .lock()
            .map_err(|_| RuntimeError::Mcp("MCP session poisoned".into()))?;
        client.list_tools()
    };
    match result {
        Ok(tools) => {
            if let Ok(mut cache) = tool_cache().lock() {
                cache.insert(key.clone(), (Instant::now(), tools.clone()));
            }
            if let Some(dir) = disk_tool_cache_dir() {
                write_disk_tools_in(&dir, &key, &tools);
            }
            if let Ok(mut cache) = failure_cache().lock() {
                cache.remove(&key);
            }
            Ok(tools)
        }
        Err(error) => {
            if let Ok(mut cache) = session_cache().lock() {
                cache.remove(&key);
            }
            let message = error.to_string();
            if let Ok(mut cache) = failure_cache().lock() {
                cache.insert(key.clone(), (Instant::now(), message.clone()));
            }
            if let Some(dir) = disk_tool_cache_dir() {
                write_disk_tool_failure_in(&dir, &key, &message);
            }
            Err(error)
        }
    }
}

fn call_tool_raw(server: &McpServer, tool: &str, arguments: Value) -> Result<McpCallResult> {
    let client = session_for(server)?;
    let result = {
        let mut client = client
            .lock()
            .map_err(|_| RuntimeError::Mcp("MCP session poisoned".into()))?;
        client.call_tool(tool, arguments)
    };
    if result.is_err() {
        if let Ok(mut cache) = session_cache().lock() {
            cache.remove(&server.fingerprint());
        }
    }
    result
}

/// One MCP tool exposed to the built-in loop.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExposedTool {
    server: String,
    tool: String,
}

/// Connects to discovered servers, caches their live tool schemas, and routes
/// calls from the built-in loop. Cheap to construct: no process starts until a
/// tool surface is built or a tool is invoked.
///
/// How MCP tools are exposed to a built-in loop turn.
#[derive(Debug, Clone)]
pub enum McpSurface {
    /// No enabled, reachable MCP tools match the role's grant.
    Empty,
    /// Small setup (`<= lazy_threshold` tools): expose direct
    /// `mcp__<server>__<tool>` schemas with zero extra search turn.
    Direct(Vec<ToolDefinition>),
    /// Large setup (`> lazy_threshold` tools): emit a compact `<mcp_servers>`
    /// inventory in the system prompt and expose `mcp_search_tools` + `mcp_call`.
    Lazy {
        inventory_block: String,
        total_tools: usize,
        server_count: usize,
    },
}

/// Live MCP session pool shared across built-in turns.
///
/// Connections stay lazy: constructing a manager spawns nothing until the
/// tool surface is built or a tool is invoked.
#[derive(Clone)]
pub struct McpManager {
    registry: Arc<McpRegistry>,
    exposed: Arc<Mutex<HashMap<String, ExposedTool>>>,
}

impl std::fmt::Debug for McpManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpManager")
            .field("servers", &self.registry.len())
            .finish()
    }
}

impl McpManager {
    pub fn new(registry: McpRegistry) -> Self {
        Self {
            registry: Arc::new(registry),
            exposed: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn discover(workspace: Option<&Path>) -> Self {
        Self::new(McpRegistry::discover_for(workspace))
    }

    pub fn registry(&self) -> &McpRegistry {
        &self.registry
    }

    pub fn servers(&self) -> &[McpServer] {
        self.registry.servers()
    }

    /// Live tools for one named server, or a best-effort union across every
    /// enabled server (a broken server does not hide the others).
    pub fn list_tools(&self, server: Option<&str>) -> Result<Vec<(String, McpToolInfo)>> {
        if let Some(server) = server {
            let tools = self.list_server_tools(server)?;
            return Ok(tools
                .into_iter()
                .map(|tool| (server.to_string(), tool))
                .collect());
        }
        let mut out = Vec::new();
        for candidate in self.registry.enabled() {
            if let Ok(tools) = list_tools_cached(candidate) {
                out.extend(tools.into_iter().map(|tool| (candidate.name.clone(), tool)));
            }
        }
        Ok(out)
    }

    /// Per-server probe results, including failures, for `/mcp tools` and
    /// `morpheus mcp tools`.
    pub fn probe_tools(&self) -> Vec<(String, Result<Vec<McpToolInfo>>)> {
        let servers: Vec<McpServer> = self.registry.enabled().cloned().collect();
        let results: Vec<Result<Vec<McpToolInfo>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = servers
                .iter()
                .cloned()
                .map(|server| scope.spawn(move || list_tools_cached(&server)))
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| {
                        Err(RuntimeError::Mcp("MCP tool discovery panicked".into()))
                    })
                })
                .collect()
        });
        servers
            .into_iter()
            .zip(results)
            .map(|(server, result)| (server.name, result))
            .collect()
    }

    /// Live tools for one server without the catalog wrapper.
    pub fn list_server_tools(&self, server: &str) -> Result<Vec<McpToolInfo>> {
        let server = self
            .registry
            .get(server)
            .ok_or_else(|| RuntimeError::Mcp(format!("unknown MCP server {server:?}")))?;
        list_tools_cached(server)
    }

    /// Build the `ToolDefinition`s for the built-in loop. `read_only_only`
    /// keeps tools that declare `readOnlyHint` and is what read-only roles
    /// (orchestrator, reviewer, verifier) see.
    pub fn tool_definitions(&self, read_only_only: bool) -> Vec<ToolDefinition> {
        let discovered = self.discover_enabled_tools(read_only_only);
        self.build_direct_definitions(&discovered)
    }

    /// Resolve the MCP tool surface using [`LAZY_MCP_TOOL_THRESHOLD`].
    pub fn tool_surface_default(&self, read_only_only: bool) -> McpSurface {
        self.tool_surface(read_only_only, LAZY_MCP_TOOL_THRESHOLD)
    }

    /// Resolve whether the built-in loop should attach direct MCP schemas
    /// (`<= lazy_threshold`) or defer them behind `<mcp_servers>` +
    /// `mcp_search_tools`/`mcp_call` (`> lazy_threshold`).
    ///
    /// Inspects in-memory and disk tool caches first so setups with more than
    /// `lazy_threshold` cached tools or enabled servers enter lazy mode
    /// immediately without blocking on cold server connects.
    pub fn tool_surface(&self, read_only_only: bool, lazy_threshold: usize) -> McpSurface {
        let enabled: Vec<McpServer> = self.registry.enabled().cloned().collect();
        if enabled.is_empty() {
            return McpSurface::Empty;
        }
        let mut discovered: Vec<(McpServer, Vec<McpToolInfo>)> = Vec::new();
        let mut uncached: Vec<McpServer> = Vec::new();
        let mut cached_total = 0usize;
        for server in &enabled {
            if let Some(tools) = cached_tools_without_connect(server) {
                let filtered: Vec<McpToolInfo> = tools
                    .into_iter()
                    .filter(|tool| !read_only_only || tool.read_only)
                    .take(MAX_MCP_TOOLS)
                    .collect();
                cached_total = cached_total.saturating_add(filtered.len());
                if !filtered.is_empty() {
                    discovered.push((server.clone(), filtered));
                }
            } else if !is_in_failure_cache(server) {
                uncached.push(server.clone());
            }
        }
        if cached_total > lazy_threshold || (!uncached.is_empty() && enabled.len() > lazy_threshold)
        {
            discovered.sort_by(|(a, _), (b, _)| a.name.cmp(&b.name));
            uncached.sort_by(|a, b| a.name.cmp(&b.name));
            let server_count = discovered.len() + uncached.len();
            if server_count == 0 {
                return McpSurface::Empty;
            }
            let inventory_block = render_lazy_mcp_inventory_with_uncached(
                &discovered,
                &uncached,
                cached_total,
                read_only_only,
            );
            return McpSurface::Lazy {
                inventory_block,
                total_tools: cached_total,
                server_count,
            };
        }
        if !uncached.is_empty() {
            discovered.extend(probe_servers_filtered(&uncached, read_only_only));
        }
        discovered.sort_by(|(a, _), (b, _)| a.name.cmp(&b.name));
        let total_tools: usize = discovered.iter().map(|(_, tools)| tools.len()).sum();
        if total_tools == 0 {
            return McpSurface::Empty;
        }
        if total_tools <= lazy_threshold {
            return McpSurface::Direct(self.build_direct_definitions(&discovered));
        }
        let server_count = discovered.len();
        let inventory_block = render_lazy_mcp_inventory(&discovered, total_tools, read_only_only);
        McpSurface::Lazy {
            inventory_block,
            total_tools,
            server_count,
        }
    }

    /// Search cached/discovered MCP tools by case-insensitive keyword/token
    /// matching, optionally scoped to one server, strictly honoring
    /// `read_only_only`.
    pub fn search_tools(
        &self,
        query: &str,
        server_filter: Option<&str>,
        read_only_only: bool,
        limit: usize,
    ) -> Vec<McpToolMatch> {
        if limit == 0 {
            return Vec::new();
        }
        let limit = limit.clamp(1, 50);
        let query_lower = query.trim().to_ascii_lowercase();
        let tokens: Vec<&str> = query_lower
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
            .filter(|token| !token.is_empty())
            .collect();
        let server_filter = server_filter
            .map(str::trim)
            .filter(|value| !value.is_empty());

        let servers: Vec<McpServer> = self
            .registry
            .enabled()
            .filter(|server| {
                server_filter.is_none_or(|filter| server.name.eq_ignore_ascii_case(filter))
            })
            .cloned()
            .collect();
        if servers.is_empty() {
            return Vec::new();
        }
        let discovered = probe_servers_filtered(&servers, read_only_only);
        let mut scored: Vec<(u32, McpToolMatch)> = Vec::new();
        for (server, tools) in discovered {
            let server_lower = server.name.to_ascii_lowercase();
            for tool in tools {
                let name_lower = tool.name.to_ascii_lowercase();
                let desc_lower = tool.description.to_ascii_lowercase();
                let score = if tokens.is_empty() {
                    1
                } else {
                    score_mcp_tool_match(
                        &query_lower,
                        &tokens,
                        &server_lower,
                        &name_lower,
                        &desc_lower,
                    )
                };
                if score == 0 {
                    continue;
                }
                let qualified_name = exposed_tool_name(&server.name, &tool.name);
                scored.push((
                    score,
                    McpToolMatch {
                        server: server.name.clone(),
                        name: tool.name.clone(),
                        qualified_name,
                        description: truncate_text(tool.description.trim(), 240),
                        input_schema: sanitize_mcp_input_schema(&tool.input_schema),
                        read_only: tool.read_only,
                    },
                ));
            }
        }
        scored.sort_by(|(score_a, a), (score_b, b)| {
            score_b
                .cmp(score_a)
                .then_with(|| a.server.cmp(&b.server))
                .then_with(|| a.name.cmp(&b.name))
        });
        scored
            .into_iter()
            .take(limit)
            .map(|(_, matched)| matched)
            .collect()
    }

    fn discover_enabled_tools(&self, read_only_only: bool) -> Vec<(McpServer, Vec<McpToolInfo>)> {
        let servers: Vec<McpServer> = self.registry.enabled().cloned().collect();
        probe_servers_filtered(&servers, read_only_only)
    }

    fn build_direct_definitions(
        &self,
        discovered: &[(McpServer, Vec<McpToolInfo>)],
    ) -> Vec<ToolDefinition> {
        let mut definitions = Vec::new();
        let mut mapping = self.exposed.lock().ok();
        let mut schema_bytes = 0usize;
        for (server, tools) in discovered {
            if definitions.len() >= MAX_MCP_TOOLS {
                break;
            }
            for tool in tools {
                if definitions.len() >= MAX_MCP_TOOLS {
                    break;
                }
                let mut exposed = exposed_tool_name(&server.name, &tool.name);
                if definitions
                    .iter()
                    .any(|existing: &ToolDefinition| existing.name == exposed)
                {
                    let hash = sha256_hex(format!("{}::{}", server.name, tool.name).as_bytes());
                    exposed = format!("{}_{}", truncate_ascii(&exposed, 55), &hash[..8]);
                }
                let description = if tool.description.trim().is_empty() {
                    format!("MCP tool `{}` from `{}`.", tool.name, server.name)
                } else {
                    format!(
                        "MCP tool `{}` from `{}`: {}",
                        tool.name,
                        server.name,
                        truncate_text(tool.description.trim(), 512)
                    )
                };
                let parameters = sanitize_mcp_input_schema(&tool.input_schema);
                let schema_len = serde_json::to_vec(&parameters)
                    .map(|bytes| bytes.len())
                    .unwrap_or(usize::MAX);
                if schema_len > 64 * 1024
                    || schema_bytes.saturating_add(schema_len) > MAX_MCP_SCHEMA_BYTES
                {
                    continue;
                }
                schema_bytes = schema_bytes.saturating_add(schema_len);
                definitions.push(ToolDefinition {
                    name: std::borrow::Cow::Owned(exposed.clone()),
                    description: std::borrow::Cow::Owned(description),
                    parameters,
                });
                if let Some(mapping) = mapping.as_mut() {
                    mapping.insert(
                        exposed,
                        ExposedTool {
                            server: server.name.clone(),
                            tool: tool.name.clone(),
                        },
                    );
                }
            }
        }
        definitions
    }

    /// Execute a tool by native MCP `(server, tool)` while enforcing enabled
    /// state and `read_only_only` (`readOnlyHint`) for lazy `mcp_call`.
    pub fn call_tool_checked(
        &self,
        server_name: &str,
        tool_name: &str,
        arguments: Value,
        read_only_only: bool,
    ) -> Result<McpCallResult> {
        let server = self
            .registry
            .get(server_name)
            .ok_or_else(|| RuntimeError::Tool(format!("unknown MCP server {server_name:?}")))?;
        if !server.enabled {
            return Err(RuntimeError::Tool(format!(
                "MCP server {:?} is disabled",
                server.name
            )));
        }
        let tool_name = tool_name.trim();
        if tool_name.is_empty() {
            return Err(RuntimeError::Tool("MCP tool name must not be empty".into()));
        }
        if read_only_only {
            let tools = list_tools_cached(server)?;
            let allowed = tools
                .iter()
                .find(|info| info.name == tool_name)
                .is_some_and(|info| info.read_only);
            if !allowed {
                return Err(RuntimeError::Tool(format!(
                    "MCP tool {:?} on {:?} is not allowed under a read-only grant (requires readOnlyHint)",
                    tool_name, server.name
                )));
            }
        }
        let arguments = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        call_tool_raw(server, tool_name, arguments)
    }

    pub fn handles(&self, exposed: &str) -> bool {
        self.exposed
            .lock()
            .map(|mapping| mapping.contains_key(exposed))
            .unwrap_or(false)
    }

    /// Execute one exposed tool name.
    pub fn call_tool(&self, exposed: &str, arguments: Value) -> Result<McpCallResult> {
        let target = {
            let mapping = self
                .exposed
                .lock()
                .map_err(|_| RuntimeError::Mcp("MCP tool map poisoned".into()))?;
            mapping.get(exposed).cloned()
        };
        let Some(target) = target else {
            return Err(RuntimeError::Tool(format!("unknown MCP tool {exposed:?}")));
        };
        self.call_raw(&target.server, &target.tool, arguments)
    }

    /// Execute a tool by its native MCP name (used by the CLI and `/mcp call`).
    pub fn call_raw(&self, server: &str, tool: &str, arguments: Value) -> Result<McpCallResult> {
        let server = self
            .registry
            .get(server)
            .ok_or_else(|| RuntimeError::Mcp(format!("unknown MCP server {server:?}")))?;
        call_tool_raw(server, tool, arguments)
    }

    /// Delegates to [`McpRegistry::should_use_lazy_mode`].
    pub fn should_use_lazy_mode(&self, read_only: bool) -> bool {
        self.registry.should_use_lazy_mode(read_only)
    }

    /// Delegates to [`McpRegistry::lazy_server_inventory`].
    pub fn lazy_server_inventory(&self, read_only: bool) -> Option<String> {
        self.registry.lazy_server_inventory(read_only)
    }

    /// Delegates to [`McpRegistry::call_tool_direct`].
    pub fn call_tool_direct(
        &self,
        server: &str,
        tool_name: &str,
        args: Value,
        read_only: bool,
    ) -> std::result::Result<String, String> {
        self.registry
            .call_tool_direct(server, tool_name, args, read_only)
    }

    /// Delegates to [`McpRegistry::call_tool_direct_rich`].
    pub fn call_tool_direct_rich(
        &self,
        server: &str,
        tool_name: &str,
        args: Value,
        read_only: bool,
    ) -> Result<McpCallResult> {
        self.registry
            .call_tool_direct_rich(server, tool_name, args, read_only)
    }
}

fn score_mcp_tool_match(
    query_lower: &str,
    tokens: &[&str],
    server_lower: &str,
    name_lower: &str,
    desc_lower: &str,
) -> u32 {
    if name_lower == query_lower {
        return 100;
    }
    let mut score = 0u32;
    if name_lower.starts_with(query_lower) {
        score += 60;
    } else if name_lower.contains(query_lower) {
        score += 45;
    }
    if server_lower == query_lower {
        score += 40;
    } else if server_lower.contains(query_lower) {
        score += 25;
    }
    if desc_lower.contains(query_lower) {
        score += 20;
    }
    let mut matched_tokens = 0u32;
    for token in tokens {
        if name_lower.contains(token) {
            score += 18;
            matched_tokens += 1;
        } else if server_lower.contains(token) {
            score += 12;
            matched_tokens += 1;
        } else if desc_lower.contains(token) {
            score += 6;
            matched_tokens += 1;
        }
    }
    if matched_tokens == 0 && score == 0 {
        0
    } else {
        if matched_tokens as usize == tokens.len() {
            score += 15;
        }
        score
    }
}

fn probe_servers_filtered(
    servers: &[McpServer],
    read_only_only: bool,
) -> Vec<(McpServer, Vec<McpToolInfo>)> {
    if servers.is_empty() {
        return Vec::new();
    }
    let results: Vec<Result<Vec<McpToolInfo>>> = std::thread::scope(|scope| {
        let handles: Vec<_> = servers
            .iter()
            .cloned()
            .map(|server| scope.spawn(move || list_tools_cached(&server)))
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle.join().unwrap_or_else(|_| {
                    Err(RuntimeError::Mcp("MCP tool discovery panicked".into()))
                })
            })
            .collect()
    });
    let mut out = Vec::new();
    for (server, result) in servers.iter().cloned().zip(results) {
        let Ok(tools) = result else {
            continue;
        };
        let filtered: Vec<McpToolInfo> = tools
            .into_iter()
            .filter(|tool| !read_only_only || tool.read_only)
            .take(MAX_MCP_TOOLS)
            .collect();
        if !filtered.is_empty() {
            out.push((server, filtered));
        }
    }
    out.sort_by(|(a, _), (b, _)| a.name.cmp(&b.name));
    out
}

fn render_lazy_mcp_inventory(
    discovered: &[(McpServer, Vec<McpToolInfo>)],
    total_tools: usize,
    read_only_only: bool,
) -> String {
    render_lazy_mcp_inventory_with_uncached(discovered, &[], total_tools, read_only_only)
}

fn render_lazy_mcp_inventory_with_uncached(
    discovered: &[(McpServer, Vec<McpToolInfo>)],
    uncached: &[McpServer],
    cached_tools: usize,
    read_only_only: bool,
) -> String {
    let mut out = String::new();
    let mode = if read_only_only { " (read-only)" } else { "" };
    let server_count = discovered.len() + uncached.len();
    out.push_str(&format!(
        "<mcp_servers count=\"{server_count}\" total_tools=\"{cached_tools}\"{mode}>\n"
    ));
    out.push_str(
        "MCP tool schemas are deferred to save context. Call mcp_search_tools(query, server?) to inspect matching schemas, then mcp_call(server, tool, arguments) to run them.\n",
    );
    for (server, tools) in discovered {
        let mut sample_names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        sample_names.sort_unstable();
        let sample: Vec<&str> = sample_names.iter().copied().take(5).collect();
        let extra = tools.len().saturating_sub(sample.len());
        let suffix = if extra > 0 {
            format!(", +{extra} more")
        } else {
            String::new()
        };
        out.push_str(&format!(
            "- {} ({} tools): {}{}\n",
            server.name,
            tools.len(),
            sample.join(", "),
            suffix
        ));
    }
    for server in uncached {
        out.push_str(&format!("- {} (lazy)\n", server.name));
    }
    out.push_str("</mcp_servers>");
    out
}

fn exposed_tool_name(server: &str, tool: &str) -> String {
    let name = format!(
        "mcp__{}__{}",
        sanitize_component(server),
        sanitize_component(tool)
    );
    if name.len() <= 64 {
        return name;
    }
    let hash = sha256_hex(format!("{server}::{tool}").as_bytes());
    format!("{}_{}", truncate_ascii(&name, 55), &hash[..8])
}

fn sanitize_component(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let out = out.trim_matches('_').to_string();
    if out.is_empty() {
        "tool".to_string()
    } else if out.len() > 48 {
        let hash = sha256_hex(raw.as_bytes());
        format!("{}_{}", truncate_ascii(&out, 39), &hash[..8])
    } else {
        out
    }
}

fn sanitize_tool_info_vec(mut tools: Vec<McpToolInfo>) -> Vec<McpToolInfo> {
    for tool in &mut tools {
        let (clean, modified) = sanitize_mcp_input_schema_tracked(&tool.input_schema);
        tool.input_schema = clean;
        tool.had_non_re2_schema |= modified;
    }
    tools
}

/// Recursively sanitize an MCP JSON Schema so invalid or unsupported Perl/PCRE
/// `pattern` regular expressions (lookarounds `(?!`, `(?=`, `(?<=`, `(?<!`,
/// backreferences `\1`..`\9`, possessive quantifiers, unclosed classes/groups)
/// are stripped before provider or ACP toolbox compilers reject the whole tool,
/// while preserving all valid RE2 patterns and every sibling schema field.
pub fn sanitize_mcp_input_schema(schema: &Value) -> Value {
    sanitize_mcp_input_schema_tracked(schema).0
}

/// Same as [`sanitize_mcp_input_schema`], also returning `true` when at least
/// one non-RE2 or invalid regex pattern was stripped from the schema.
pub fn sanitize_mcp_input_schema_tracked(schema: &Value) -> (Value, bool) {
    let mut modified = false;
    let clean = sanitize_schema_node(schema, false, 0, &mut modified);
    (clean, modified)
}

const MAX_SCHEMA_SANITIZE_DEPTH: usize = 64;

fn sanitize_schema_node(
    value: &Value,
    is_named_subschema_map: bool,
    depth: usize,
    modified: &mut bool,
) -> Value {
    if depth > MAX_SCHEMA_SANITIZE_DEPTH {
        return value.clone();
    }
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| sanitize_schema_node(item, false, depth + 1, modified))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            if is_named_subschema_map {
                // Keys here are property or `$defs`/`definitions` names (e.g. a
                // tool parameter literally named `"pattern"`), never keywords.
                for (name, subschema) in map {
                    out.insert(
                        name.clone(),
                        sanitize_schema_node(subschema, false, depth + 1, modified),
                    );
                }
                return Value::Object(out);
            }

            for (key, val) in map {
                match key.as_str() {
                    "pattern" => {
                        if let Some(pat) = val.as_str() {
                            if is_valid_re2_pattern(pat) {
                                out.insert(key.clone(), Value::String(pat.to_string()));
                            } else {
                                *modified = true;
                            }
                        } else {
                            *modified = true;
                        }
                    }
                    "patternProperties" => {
                        if let Some(pat_map) = val.as_object() {
                            let mut clean_map = serde_json::Map::with_capacity(pat_map.len());
                            for (pat_key, subschema) in pat_map {
                                if is_valid_re2_pattern(pat_key) {
                                    clean_map.insert(
                                        pat_key.clone(),
                                        sanitize_schema_node(subschema, false, depth + 1, modified),
                                    );
                                } else {
                                    *modified = true;
                                }
                            }
                            if !clean_map.is_empty() {
                                out.insert(key.clone(), Value::Object(clean_map));
                            }
                        }
                    }
                    "properties" | "$defs" | "definitions" | "dependentSchemas"
                    | "dependencies" => {
                        out.insert(
                            key.clone(),
                            sanitize_schema_node(val, true, depth + 1, modified),
                        );
                    }
                    _ => {
                        out.insert(
                            key.clone(),
                            sanitize_schema_node(val, false, depth + 1, modified),
                        );
                    }
                }
            }
            Value::Object(out)
        }
        _ => value.clone(),
    }
}

const MAX_RE2_GROUP_DEPTH: usize = 64;
const MAX_RE2_REPEAT: u32 = 1000;

/// Validate that `pattern` uses only portable RE2 regular expression syntax
/// accepted by strict provider/ACP schema validators (rejecting Perl lookaround,
/// backreferences, possessive quantifiers, unknown escapes, and syntax errors).
pub fn is_valid_re2_pattern(pattern: &str) -> bool {
    let mut validator = Re2Validator {
        chars: pattern.chars().collect(),
        pos: 0,
    };
    validator.parse_expr(0, false) && validator.pos == validator.chars.len()
}

#[derive(Clone, Copy)]
enum ClassAtom {
    Single(char),
    Set,
}

struct Re2Validator {
    chars: Vec<char>,
    pos: usize,
}

impl Re2Validator {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn parse_expr(&mut self, depth: usize, in_group: bool) -> bool {
        if depth > MAX_RE2_GROUP_DEPTH {
            return false;
        }
        loop {
            if !self.parse_branch(depth, in_group) {
                return false;
            }
            if self.peek() == Some('|') {
                self.next();
            } else {
                break;
            }
        }
        true
    }

    fn parse_branch(&mut self, depth: usize, in_group: bool) -> bool {
        let mut can_quantify = false;
        while let Some(ch) = self.peek() {
            match ch {
                '|' => break,
                ')' => {
                    if in_group {
                        break;
                    }
                    return false;
                }
                '^' | '$' => {
                    self.next();
                    can_quantify = false;
                }
                '*' | '+' | '?' => {
                    if !can_quantify {
                        return false;
                    }
                    self.next();
                    if !self.consume_quantifier_modifier() {
                        return false;
                    }
                    can_quantify = false;
                }
                '{' => {
                    if !can_quantify || !self.parse_counted_repeat() {
                        return false;
                    }
                    if !self.consume_quantifier_modifier() {
                        return false;
                    }
                    can_quantify = false;
                }
                '.' => {
                    self.next();
                    can_quantify = true;
                }
                '[' => {
                    self.next();
                    if !self.parse_char_class() {
                        return false;
                    }
                    can_quantify = true;
                }
                '(' => {
                    self.next();
                    match self.parse_group(depth + 1) {
                        Some(quantifiable) => can_quantify = quantifiable,
                        None => return false,
                    }
                }
                '\\' => {
                    self.next();
                    match self.parse_outer_escape() {
                        Some(quantifiable) => can_quantify = quantifiable,
                        None => return false,
                    }
                }
                _ => {
                    self.next();
                    can_quantify = true;
                }
            }
        }
        true
    }

    fn consume_quantifier_modifier(&mut self) -> bool {
        match self.peek() {
            // Lazy quantifier (`*?`, `+?`, `??`, `{n,m}?`) is valid RE2,
            // provided no extra quantifier immediately stacks onto it.
            Some('?') => {
                self.next();
                !matches!(self.peek(), Some('*' | '+' | '?' | '{'))
            }
            // Possessive (`*+`, `++`, `?+`, `{n,m}+`) or stacked (`**`) is rejected by RE2.
            Some('*' | '+' | '{') => false,
            _ => true,
        }
    }

    fn parse_counted_repeat(&mut self) -> bool {
        if self.next() != Some('{') {
            return false;
        }
        let Some(min) = self.parse_repeat_num() else {
            return false;
        };
        if min > MAX_RE2_REPEAT {
            return false;
        }
        match self.next() {
            Some('}') => true,
            Some(',') => {
                if self.peek() == Some('}') {
                    self.next();
                    return true;
                }
                let Some(max) = self.parse_repeat_num() else {
                    return false;
                };
                if max > MAX_RE2_REPEAT || min > max {
                    return false;
                }
                self.next() == Some('}')
            }
            _ => false,
        }
    }

    fn parse_repeat_num(&mut self) -> Option<u32> {
        let start = self.pos;
        let mut val: u32 = 0;
        while let Some(c) = self.peek() {
            if !c.is_ascii_digit() {
                break;
            }
            self.next();
            val = val.checked_mul(10)?.checked_add(c as u32 - '0' as u32)?;
        }
        (self.pos > start).then_some(val)
    }

    /// Parse after `(`. Returns `Some(is_quantifiable)` if valid, `None` if invalid.
    fn parse_group(&mut self, depth: usize) -> Option<bool> {
        if self.peek() != Some('?') {
            if !self.parse_expr(depth, true) || self.next() != Some(')') {
                return None;
            }
            return Some(true);
        }
        self.next(); // consume '?'
        match self.peek()? {
            // Perl lookahead, atomic group, conditional, comment, recursion/subroutine: all invalid in RE2.
            '=' | '!' | '>' | '(' | '#' | '&' | 'R' | '0'..='9' => None,
            ':' => {
                self.next();
                if !self.parse_expr(depth, true) || self.next() != Some(')') {
                    return None;
                }
                Some(true)
            }
            'P' => {
                self.next();
                // `(?P<name>...)` is valid RE2; `(?P=name)` and `(?P>name)` are Perl backrefs/subroutines.
                if self.next() != Some('<') || !self.consume_group_name_until_gt() {
                    return None;
                }
                if !self.parse_expr(depth, true) || self.next() != Some(')') {
                    return None;
                }
                Some(true)
            }
            '<' => {
                self.next();
                // `(?<=...)` and `(?<!...)` are Perl lookbehinds (rejected!).
                if matches!(self.peek(), Some('=' | '!')) || !self.consume_group_name_until_gt() {
                    return None;
                }
                if !self.parse_expr(depth, true) || self.next() != Some(')') {
                    return None;
                }
                Some(true)
            }
            // Inline RE2 flags: `(?imsU-imsU)` or `(?imsU-imsU:...)`.
            'i' | 'm' | 's' | 'U' | '-' => {
                let mut saw_flag = false;
                let mut after_dash = false;
                let mut saw_after_dash = false;
                while let Some(c) = self.peek() {
                    match c {
                        'i' | 'm' | 's' | 'U' => {
                            self.next();
                            saw_flag = true;
                            if after_dash {
                                saw_after_dash = true;
                            }
                        }
                        '-' if !after_dash => {
                            self.next();
                            after_dash = true;
                        }
                        ':' => {
                            if !saw_flag || (after_dash && !saw_after_dash) {
                                return None;
                            }
                            self.next();
                            if !self.parse_expr(depth, true) || self.next() != Some(')') {
                                return None;
                            }
                            return Some(true);
                        }
                        ')' => {
                            if !saw_flag || (after_dash && !saw_after_dash) {
                                return None;
                            }
                            self.next();
                            return Some(false);
                        }
                        _ => return None,
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn consume_group_name_until_gt(&mut self) -> bool {
        let Some(first) = self.next() else {
            return false;
        };
        if !(first.is_ascii_alphabetic() || first == '_') {
            return false;
        }
        while let Some(c) = self.next() {
            if c == '>' {
                return true;
            }
            if !(c.is_ascii_alphanumeric() || c == '_') {
                return false;
            }
        }
        false
    }

    /// Parse escape sequence outside `[...]`. Returns `Some(is_quantifiable)`.
    fn parse_outer_escape(&mut self) -> Option<bool> {
        let esc = self.next()?;
        match esc {
            // Backreferences `\1`..`\9` are rejected by RE2.
            '1'..='9' => None,
            '0' => {
                if self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    return None;
                }
                Some(true)
            }
            'd' | 'D' | 'w' | 'W' | 's' | 'S' | 'a' | 'f' | 'n' | 'r' | 't' | 'v' => Some(true),
            'b' | 'B' | 'A' | 'z' => Some(false),
            'x' => self.parse_hex_escape().map(|_| true),
            'p' | 'P' => self.parse_unicode_prop().then_some(true),
            c if !c.is_ascii_alphanumeric() => Some(true),
            // Reject Perl/unknown letter escapes (`\Z`, `\G`, `\K`, `\R`, `\X`, `\k`, `\g`, `\u`, `\Q`, `\E`, ...).
            _ => None,
        }
    }

    fn parse_hex_escape(&mut self) -> Option<char> {
        if self.peek() == Some('{') {
            self.next();
            let start = self.pos;
            let mut code: u32 = 0;
            while let Some(c) = self.peek() {
                if c == '}' {
                    self.next();
                    if self.pos - 1 == start || self.pos - 1 - start > 6 {
                        return None;
                    }
                    return char::from_u32(code);
                }
                let digit = c.to_digit(16)?;
                self.next();
                code = code.checked_mul(16)?.checked_add(digit)?;
            }
            None
        } else {
            let h1 = self.next()?.to_digit(16)?;
            let h2 = self.next()?.to_digit(16)?;
            char::from_u32(h1 * 16 + h2)
        }
    }

    fn parse_unicode_prop(&mut self) -> bool {
        match self.next() {
            Some('{') => {
                let start = self.pos;
                while let Some(c) = self.next() {
                    if c == '}' {
                        return self.pos - 1 > start;
                    }
                    if !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '=' | '^')) {
                        return false;
                    }
                }
                false
            }
            Some(c) => c.is_ascii_alphabetic(),
            None => false,
        }
    }

    fn parse_char_class(&mut self) -> bool {
        if self.peek() == Some('^') {
            self.next();
        }
        let mut first = true;
        while let Some(c) = self.peek() {
            if c == ']' && !first {
                self.next();
                return true;
            }
            first = false;
            let Some(lo_atom) = self.parse_class_atom() else {
                return false;
            };
            // Check for `lo-hi` range (when `-` is not immediately followed by closing `]`).
            if self.peek() == Some('-') && self.peek_at(1) != Some(']') {
                self.next(); // consume '-'
                let Some(hi_atom) = self.parse_class_atom() else {
                    return false;
                };
                match (lo_atom, hi_atom) {
                    (ClassAtom::Single(lo), ClassAtom::Single(hi)) if lo <= hi => {}
                    _ => return false,
                }
            }
        }
        false
    }

    fn parse_class_atom(&mut self) -> Option<ClassAtom> {
        let c = self.next()?;
        if c == '[' && self.peek() == Some(':') {
            self.next(); // consume ':'
            if self.peek() == Some('^') {
                self.next();
            }
            let mut name = String::new();
            while let Some(nc) = self.next() {
                if nc == ':' && self.peek() == Some(']') {
                    self.next();
                    return matches!(
                        name.as_str(),
                        "alnum"
                            | "alpha"
                            | "ascii"
                            | "blank"
                            | "cntrl"
                            | "digit"
                            | "graph"
                            | "lower"
                            | "print"
                            | "punct"
                            | "space"
                            | "upper"
                            | "word"
                            | "xdigit"
                    )
                    .then_some(ClassAtom::Set);
                }
                if !nc.is_ascii_alphabetic() || name.len() >= 16 {
                    return None;
                }
                name.push(nc);
            }
            return None;
        }
        if c != '\\' {
            return Some(ClassAtom::Single(c));
        }
        let esc = self.next()?;
        match esc {
            '1'..='9' => None,
            '0' => {
                if self.peek().is_some_and(|d| d.is_ascii_digit()) {
                    return None;
                }
                Some(ClassAtom::Single('\0'))
            }
            'a' => Some(ClassAtom::Single('\x07')),
            'f' => Some(ClassAtom::Single('\x0c')),
            'n' => Some(ClassAtom::Single('\n')),
            'r' => Some(ClassAtom::Single('\r')),
            't' => Some(ClassAtom::Single('\t')),
            'v' => Some(ClassAtom::Single('\x0b')),
            'd' | 'D' | 'w' | 'W' | 's' | 'S' => Some(ClassAtom::Set),
            'x' => self.parse_hex_escape().map(ClassAtom::Single),
            'p' | 'P' => self.parse_unicode_prop().then_some(ClassAtom::Set),
            ch if !ch.is_ascii_alphanumeric() => Some(ClassAtom::Single(ch)),
            _ => None,
        }
    }
}

fn truncate_ascii(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn temp_dir(label: &str) -> PathBuf {
        crate::test_support::temp_dir(label)
    }

    /// MCP sessions are cached process-wide, so tests that create or clear
    /// them must not interleave with one another.
    fn mcp_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, text).unwrap();
    }

    fn stdio_server(name: &str, command: &str, args: &[&str]) -> McpServer {
        McpServer {
            name: name.into(),
            transport: Some(McpTransport::Stdio),
            command: Some(command.into()),
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            enabled: true,
            startup_timeout_ms: Some(10_000),
            call_timeout_ms: Some(10_000),
            source: "test".into(),
            sources: vec!["test".into()],
            source_path: PathBuf::new(),
        }
    }

    #[test]
    fn strip_jsonc_handles_comments_trailing_commas_and_unicode() {
        let text = r#"{
            // a line comment
            "name": "café ☕",
            /* block
               comment */
            "items": [1, 2, 3,],
        }"#;
        let stripped = strip_jsonc(text);
        let value: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(value["name"], "café ☕");
        assert_eq!(value["items"][2], 3);
    }

    #[test]
    fn discovers_servers_from_every_harness_and_merges_duplicates() {
        let root = temp_dir("mcp-discovery");
        let home = root.join("home");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let config = match config_home(Some(&home)) {
            Some(config) if config.starts_with(&home) => config,
            _ => return,
        };
        write(
            &home.join(".claude.json"),
            r#"{"mcpServers":{"claude-only":{"command":"node","args":["claude.js"]},
                "switchboard":{"command":"claude-node","args":["different.js"]}}}"#,
        );
        write(
            &home.join(".codex/config.toml"),
            r#"[mcp_servers.codex-only]
command = "codex-cmd"
args = ["--stdio"]

[mcp_servers.remote-only]
url = "https://example.test/mcp"
"#,
        );
        write(
            &config.join("opencode/opencode.json"),
            r#"{"mcp":{
                "opencode-only":{"type":"local","command":["npx","pkg"]},
                "switchboard":{"type":"local","command":["gemini-node","shared.js"]}
            }}"#,
        );
        write(
            &home.join(".reasonix/config.toml"),
            r#"[[plugins]]
name = "switchboard"
command = "gemini-node"
args = ["shared.js"]

[[plugins]]
name = "reasonix-only"
type = "http"
url = "https://reasonix.test/mcp"
"#,
        );
        write(
            &home.join(".gemini/config/mcp_config.json"),
            r#"{"mcpServers":{
                "switchboard":{"command":"gemini-node","args":["shared.js"]},
                "gemini-only":{"command":"node","args":["gemini.js"]}
            }}"#,
        );
        write(
            &home.join(".pi/agent/mcp.json"),
            r#"{"mcpServers":{"pi-only":{"command":"pi-mcp"}}}"#,
        );
        write(
            &config.join("morpheus/mcp.toml"),
            r#"disabled = ["patched-off"]

[[servers]]
name = "morpheus-only"
command = "morpheus-mcp"

[[servers]]
name = "patched-off"
command = "never-run"
"#,
        );
        write(
            &workspace.join(".mcp.json"),
            r#"{"mcpServers":{"workspace-only":{"command":"workspace-mcp"}}}"#,
        );

        let registry = McpRegistry::discover(Some(&workspace), Some(&home), false);
        assert!(registry.get("claude-only").is_some());
        assert!(registry.get("codex-only").is_some());
        assert!(registry.get("remote-only").is_some());
        assert!(registry.get("opencode-only").is_some());
        assert!(registry.get("reasonix-only").is_some());
        assert!(registry.get("gemini-only").is_some());
        assert!(registry.get("pi-only").is_some());
        assert!(registry.get("morpheus-only").is_some());
        assert!(
            registry.get("workspace-only").is_none(),
            "untrusted workspace config must be ignored"
        );
        assert!(
            registry
                .get("patched-off")
                .is_some_and(|server| !server.enabled),
            "the Morpheus disabled list must win"
        );

        let switchboard = registry.get("switchboard").expect("merged switchboard");
        assert_eq!(switchboard.command.as_deref(), Some("gemini-node"));
        for source in ["agy", "opencode", "reasonix"] {
            assert!(
                switchboard
                    .sources
                    .iter()
                    .any(|candidate| candidate == source),
                "missing source {source}: {:?}",
                switchboard.sources
            );
        }
        assert!(
            registry.get("switchboard@claude").is_some(),
            "a conflicting Claude declaration must stay reachable"
        );
        assert_eq!(registry.enabled().count(), registry.len() - 1);

        let trusted = McpRegistry::discover(Some(&workspace), Some(&home), true);
        let workspace_only = trusted
            .get("workspace-only")
            .expect("trusted workspace server");
        assert_eq!(workspace_only.cwd.as_deref(), Some(workspace.as_path()));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn config_file_round_trips_upsert_remove_and_enable() {
        let root = temp_dir("mcp-config");
        let path = root.join("mcp.toml");
        let mut config = McpConfigFile::default();
        config.upsert(stdio_server("one", "node", &["one.js"]));
        config.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("source"));
        assert!(!text.contains("source_path"));
        let mut loaded = McpConfigFile::load(&path).unwrap();
        assert_eq!(loaded.servers.len(), 1);
        loaded.set_enabled("one", false);
        loaded.save(&path).unwrap();
        let loaded = McpConfigFile::load(&path).unwrap();
        assert_eq!(loaded.disabled, vec!["one".to_string()]);
        assert!(!loaded.servers[0].enabled);
        let mut loaded = loaded;
        assert!(loaded.remove("one"));
        assert!(!loaded.remove("one"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sse_reader_selects_the_matching_response() {
        let body =
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[]}}\n\n";
        let value = parse_sse_reader(std::io::Cursor::new(body), Some(2), "test").unwrap();
        assert_eq!(value["id"], 2);
        assert_eq!(
            resolve_endpoint("https://host.test/sse", "/messages?session_id=1", "test").unwrap(),
            "https://host.test/messages?session_id=1"
        );
        assert_eq!(
            resolve_endpoint("https://host.test/a/sse", "messages", "test").unwrap(),
            "https://host.test/a/messages"
        );
        assert_eq!(
            resolve_endpoint(
                "https://host.test/sse",
                "https://HOST.TEST:443/messages",
                "test"
            )
            .unwrap(),
            "https://HOST.TEST:443/messages"
        );
        assert!(
            resolve_endpoint("https://host.test/sse", "https://evil.test/steal", "test").is_err()
        );
        assert!(resolve_endpoint(
            "https://host.test/sse",
            "http://host.test/downgrade",
            "test"
        )
        .is_err());
        assert!(resolve_endpoint(
            "https://host.test/sse",
            "https://host.test:8443/other",
            "test"
        )
        .is_err());
        assert!(resolve_endpoint("https://host.test/sse", "//evil.test/steal", "test").is_err());
    }

    #[test]
    fn read_bounded_line_enforces_limit() {
        let mut ok = std::io::Cursor::new("hello\r\nworld\n");
        assert_eq!(
            read_bounded_line(&mut ok, 16).unwrap(),
            Some("hello".into())
        );
        assert_eq!(
            read_bounded_line(&mut ok, 16).unwrap(),
            Some("world".into())
        );
        assert_eq!(read_bounded_line(&mut ok, 16).unwrap(), None);

        let mut too_big = std::io::Cursor::new("0123456789abcdef\n");
        assert!(read_bounded_line(&mut too_big, 8).is_err());
    }

    fn python_fixture(root: &Path) -> Option<PathBuf> {
        let probe = Command::new("python3").arg("--version").output();
        if probe.is_err() {
            return None;
        }
        let script = root.join("mcp_fixture.py");
        write(
            &script,
            r#"import json, sys
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()
for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        send({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"0"}}})
    elif method == "tools/list":
        send({"jsonrpc":"2.0","id":msg["id"],"result":{"tools":[
            {"name":"echo","description":"Echo text","inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]},"annotations":{"readOnlyHint":True}},
            {"name":"write_note","description":"Write a note","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":False}}
        ]}})
    elif method == "tools/call":
        args = msg["params"].get("arguments", {})
        name = msg["params"]["name"]
        if name == "echo":
            send({"jsonrpc":"2.0","id":msg["id"],"result":{"content":[{"type":"text","text":"echo:" + str(args.get("text",""))}],"isError":False}})
        else:
            send({"jsonrpc":"2.0","id":msg["id"],"result":{"content":[{"type":"text","text":"wrote"}],"isError":False}})
    elif "id" in msg:
        send({"jsonrpc":"2.0","id":msg["id"],"result":{}})
"#,
        );
        Some(script)
    }

    #[test]
    fn stdio_client_lists_calls_and_filters_read_only_tools() {
        let _guard = mcp_test_lock();
        let root = temp_dir("mcp-stdio");
        let Some(script) = python_fixture(&root) else {
            return;
        };
        clear_mcp_caches();
        let server = stdio_server("fixture", "python3", &[script.to_str().unwrap()]);
        let manager = McpManager::new(McpRegistry::from_servers(vec![server]));
        let all = manager.tool_definitions(false);
        let names: Vec<&str> = all.iter().map(|tool| tool.name.as_ref()).collect();
        assert!(names.contains(&"mcp__fixture__echo"), "{names:?}");
        assert!(names.contains(&"mcp__fixture__write_note"), "{names:?}");

        let read_only = manager.tool_definitions(true);
        let names: Vec<&str> = read_only.iter().map(|tool| tool.name.as_ref()).collect();
        assert!(names.contains(&"mcp__fixture__echo"), "{names:?}");
        assert!(!names.contains(&"mcp__fixture__write_note"), "{names:?}");

        let result = manager
            .call_tool("mcp__fixture__echo", json!({"text": "hi"}))
            .unwrap();
        assert!(!result.is_error);
        assert_eq!(result.content, "echo:hi");
        let result = manager
            .call_raw("fixture", "write_note", json!({"text": "n"}))
            .unwrap();
        assert_eq!(result.content, "wrote");
        clear_mcp_caches();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tool_executor_routes_exposed_mcp_tools() {
        let _guard = mcp_test_lock();
        use crate::memory::MemoryStore;
        use crate::tools::{ToolCall, ToolExecutor};

        let root = temp_dir("mcp-executor");
        let Some(script) = python_fixture(&root) else {
            return;
        };
        clear_mcp_caches();
        let server = stdio_server("fixture", "python3", &[script.to_str().unwrap()]);
        let manager = McpManager::new(McpRegistry::from_servers(vec![server]));
        let definitions = manager.tool_definitions(false);
        let memory = MemoryStore::open(&root).unwrap();
        let executor = ToolExecutor::new(&root, &memory, definitions).with_mcp(manager);
        let outcome = executor.execute(&ToolCall::new(
            "call-1",
            "mcp__fixture__echo",
            json!({"text": "exec"}),
        ));
        assert!(!outcome.is_error, "{}", outcome.content);
        assert_eq!(outcome.content, "echo:exec");
        clear_mcp_caches();
        let _ = std::fs::remove_dir_all(&root);
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> Option<(String, Value)> {
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(header_end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&buffer[..header_end]).to_string();
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        if key.eq_ignore_ascii_case("content-length") {
                            value.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                let body_start = header_end + 4;
                while buffer.len() < body_start + content_length {
                    let read = stream.read(&mut chunk).ok()?;
                    if read == 0 {
                        return None;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                }
                let body =
                    String::from_utf8_lossy(&buffer[body_start..body_start + content_length]);
                return Some((headers, serde_json::from_str(&body).ok()?));
            }
        }
    }

    fn http_response(stream: &mut std::net::TcpStream, status: &str, body: &str) {
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
    }

    #[test]
    fn sse_transport_initializes_lists_and_calls() {
        let _guard = mcp_test_lock();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            // Consume the GET request headers, then keep this connection open
            // as the server-to-client event stream.
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let Ok(read) = stream.read(&mut chunk) else {
                    return;
                };
                buffer.extend_from_slice(&chunk[..read]);
                if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            if stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\n",
                )
                .is_err()
            {
                return;
            }
            if stream
                .write_all(b"event: endpoint\ndata: /messages?session_id=1\n\n")
                .is_err()
            {
                return;
            }
            let _ = stream.flush();
            for _ in 0..4 {
                let Ok((mut post, _)) = listener.accept() else {
                    break;
                };
                let Some((_headers, request)) = read_http_request(&mut post) else {
                    continue;
                };
                let _ = post.write_all(
                    b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let method = request.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "notifications/initialized" {
                    continue;
                }
                let id = request.get("id").cloned().unwrap_or(Value::Null);
                let result = match method {
                    "initialize" => json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "sse-fixture", "version": "0"}
                    }),
                    "tools/list" => json!({
                        "tools": [{
                            "name": "lookup",
                            "description": "Look something up",
                            "inputSchema": {"type": "object"},
                            "annotations": {"readOnlyHint": true}
                        }]
                    }),
                    "tools/call" => json!({
                        "content": [{"type": "text", "text": "sse found it"}],
                        "isError": false
                    }),
                    _ => json!({}),
                };
                let body = json!({"jsonrpc": "2.0", "id": id, "result": result});
                if writeln!(stream, "event: message\ndata: {body}\n").is_err() {
                    break;
                }
                let _ = stream.flush();
            }
        });

        clear_mcp_caches();
        let config = McpServer {
            name: "sse-fixture".into(),
            transport: Some(McpTransport::Sse),
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: Some(format!("http://{address}/sse")),
            headers: BTreeMap::new(),
            enabled: true,
            startup_timeout_ms: Some(5_000),
            call_timeout_ms: Some(5_000),
            source: "test".into(),
            sources: vec!["test".into()],
            source_path: PathBuf::new(),
        };
        let manager = McpManager::new(McpRegistry::from_servers(vec![config]));
        let tools = manager.tool_definitions(false);
        assert_eq!(tools.len(), 1, "{tools:?}");
        assert_eq!(tools[0].name.as_ref(), "mcp__sse-fixture__lookup");
        let result = manager
            .call_tool("mcp__sse-fixture__lookup", json!({"q": "x"}))
            .unwrap();
        assert_eq!(result.content, "sse found it");
        let _ = server.join();
        clear_mcp_caches();
    }

    #[test]
    fn http_transport_initializes_lists_and_calls() {
        let _guard = mcp_test_lock();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let Some((_headers, request)) = read_http_request(&mut stream) else {
                    continue;
                };
                let method = request.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "notifications/initialized" {
                    http_response(&mut stream, "202 Accepted", "");
                    continue;
                }
                let id = request.get("id").cloned().unwrap_or(Value::Null);
                let result = match method {
                    "initialize" => json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "http-fixture", "version": "0"}
                    }),
                    "tools/list" => json!({
                        "tools": [{
                            "name": "lookup",
                            "description": "Look something up",
                            "inputSchema": {"type": "object"},
                            "annotations": {"readOnlyHint": true}
                        }]
                    }),
                    "tools/call" => json!({
                        "content": [{"type": "text", "text": "found it"}],
                        "isError": false
                    }),
                    _ => json!({}),
                };
                http_response(
                    &mut stream,
                    "200 OK",
                    &json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
                );
            }
        });

        clear_mcp_caches();
        let server_url = format!("http://{address}/mcp");
        let config = McpServer {
            name: "http-fixture".into(),
            transport: Some(McpTransport::Http),
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: Some(server_url),
            headers: BTreeMap::new(),
            enabled: true,
            startup_timeout_ms: Some(5_000),
            call_timeout_ms: Some(5_000),
            source: "test".into(),
            sources: vec!["test".into()],
            source_path: PathBuf::new(),
        };
        let manager = McpManager::new(McpRegistry::from_servers(vec![config]));
        let tools = manager.tool_definitions(false);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name.as_ref(), "mcp__http-fixture__lookup");
        let result = manager
            .call_tool("mcp__http-fixture__lookup", json!({"q": "x"}))
            .unwrap();
        assert_eq!(result.content, "found it");
        let _ = server.join();
        clear_mcp_caches();
    }

    #[test]
    fn registry_fingerprint_tracks_edits_additions_and_trust() {
        let root = temp_dir("mcp-fingerprint");
        let home = root.join("home");
        let ws = root.join("ws");
        std::fs::create_dir_all(home.join(".gemini/config/plugins/first")).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(home.join(".claude.json"), br#"{"mcpServers":{}}"#).unwrap();

        let before = registry_fingerprint(Some(&ws), Some(&home), false);

        // Editing a config (different length, so even coarse mtimes differ).
        std::fs::write(
            home.join(".claude.json"),
            br#"{"mcpServers":{"x":{"command":"echo"}}}"#,
        )
        .unwrap();
        let edited = registry_fingerprint(Some(&ws), Some(&home), false);
        assert_ne!(
            before, edited,
            "an edited config must invalidate the snapshot"
        );

        // Trust changes which workspace files are read.
        let trusted = registry_fingerprint(Some(&ws), Some(&home), true);
        assert_ne!(edited, trusted);

        // Adding a plugin config.
        std::fs::write(
            home.join(".gemini/config/plugins/first/mcp_config.json"),
            b"{}",
        )
        .unwrap();
        let added = registry_fingerprint(Some(&ws), Some(&home), true);
        assert_ne!(trusted, added, "a new plugin must invalidate the snapshot");

        // Editing that plugin config.
        std::fs::write(
            home.join(".gemini/config/plugins/first/mcp_config.json"),
            br#"{"mcpServers":{"y":{"command":"echo"}}}"#,
        )
        .unwrap();
        let edited_plugin = registry_fingerprint(Some(&ws), Some(&home), true);
        assert_ne!(added, edited_plugin);

        // A workspace config.
        std::fs::write(ws.join(".mcp.json"), b"{}").unwrap();
        let workspace = registry_fingerprint(Some(&ws), Some(&home), true);
        assert_ne!(edited_plugin, workspace);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn registry_fingerprint_tracks_antigravity_server_configs() {
        let root = temp_dir("mcp-fingerprint-agy");
        let home = root.join("home");
        let ws = root.join("ws");
        let config = home.join(".gemini/antigravity/mcp_config.json");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(&config, br#"{"mcpServers":{"first":{"command":"echo"}}}"#).unwrap();

        let before = registry_fingerprint(Some(&ws), Some(&home), false);
        std::fs::write(&config, br#"{"mcpServers":{"second":{"command":"echo"}}}"#).unwrap();
        let after = registry_fingerprint(Some(&ws), Some(&home), false);

        // The flavor root config is read by `discover_uncached`, so an edit
        // must flip the snapshot key; otherwise `mcp list` serves dead servers.
        assert_ne!(
            before, after,
            "editing an Antigravity server config must invalidate the snapshot"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn registry_cache_round_trips_and_rejects_mismatches() {
        let dir = temp_dir("mcp-registry-cache");
        let registry = McpRegistry::from_servers(vec![McpServer {
            name: "x".into(),
            transport: None,
            command: Some("echo".into()),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            enabled: true,
            startup_timeout_ms: None,
            call_timeout_ms: None,
            source: "test".into(),
            sources: Vec::new(),
            source_path: PathBuf::from("/tmp/mcp.json"),
        }]);
        write_cached_registry(&dir, "fp1", &registry);

        let hit = read_cached_registry(&dir, "fp1").expect("cache hit");
        assert_eq!(hit.servers(), registry.servers());
        assert_eq!(
            hit.servers()[0].source_path,
            PathBuf::from("/tmp/mcp.json"),
            "source_path must survive the cache"
        );
        assert!(
            read_cached_registry(&dir, "fp2").is_none(),
            "wrong key misses"
        );

        // A stale TTL and an old version are both rejected.
        let path = dir.join("fp1.json");
        let mut cache: DiskRegistryCache =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        cache.fetched_at_unix_s = 0;
        std::fs::write(&path, serde_json::to_vec(&cache).unwrap()).unwrap();
        assert!(
            read_cached_registry(&dir, "fp1").is_none(),
            "stale TTL misses"
        );

        cache.fetched_at_unix_s = crate::now_unix_ms() / 1000;
        cache.version = 999;
        std::fs::write(&path, serde_json::to_vec(&cache).unwrap()).unwrap();
        assert!(
            read_cached_registry(&dir, "fp1").is_none(),
            "old version misses"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_tool_cache_round_trips_and_expires() {
        let dir = temp_dir("mcp-disk-cache");
        let tools = vec![McpToolInfo {
            name: "lookup".into(),
            description: "find it".into(),
            input_schema: json!({"type": "object"}),
            read_only: true,
            had_non_re2_schema: false,
        }];
        write_disk_tools_in(&dir, "fresh", &tools);
        let loaded = read_disk_tools_in(&dir, "fresh")
            .expect("fresh cache")
            .expect("fresh cache is a success");
        assert_eq!(loaded, tools);

        let stale = DiskToolCache {
            fetched_at_unix_s: 0,
            tools: tools.clone(),
            error: None,
            has_non_re2_schema: false,
        };
        std::fs::write(dir.join("stale.json"), serde_json::to_vec(&stale).unwrap()).unwrap();
        assert!(read_disk_tools_in(&dir, "stale").is_none());

        std::fs::write(dir.join("broken.json"), b"{").unwrap();
        assert!(read_disk_tools_in(&dir, "broken").is_none());

        // A failed probe is persisted so a broken server is not re-spawned by
        // every process.
        write_disk_tool_failure_in(&dir, "failed", "agy-node not found");
        let failed = read_disk_tools_in(&dir, "failed")
            .expect("failure cache")
            .expect_err("failure cache is an error");
        assert_eq!(failed, "agy-node not found");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ambient_mcp_discovery_is_bounded_skips_symlinks_and_rejects_oversized_configs() {
        let root = temp_dir("mcp-ambient-bounds");
        let home = root.join("home");

        // 1) Nested plugin entry cap (`MAX_MCP_PLUGIN_DIRS`).
        let plugins_root = home.join(".gemini/config/plugins");
        let total_plugins = MAX_MCP_PLUGIN_DIRS + 32;
        for idx in 0..total_plugins {
            let dir = plugins_root.join(format!("plugin-{idx:04}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("mcp_config.json"),
                format!(r#"{{"mcpServers":{{"plugin-srv-{idx:04}":{{"command":"echo"}}}}}}"#),
            )
            .unwrap();
        }

        // 2) Small separate plugin root so symlink and size rejections are tested
        // independently of the directory entry cap.
        let extensions_root = home.join(".gemini/extensions");
        let valid_dir = extensions_root.join("00-valid");
        std::fs::create_dir_all(&valid_dir).unwrap();
        std::fs::write(
            valid_dir.join("mcp_config.json"),
            r#"{"mcpServers":{"valid-ext":{"command":"echo"}}}"#,
        )
        .unwrap();

        let oversized_dir = extensions_root.join("01-oversized");
        std::fs::create_dir_all(&oversized_dir).unwrap();
        let oversized_json = format!(
            r#"{{"padding":"{}","mcpServers":{{"oversized-plugin":{{"command":"echo"}}}}}}"#,
            "a".repeat(MAX_MCP_CONFIG_BYTES as usize + 64)
        );
        std::fs::write(oversized_dir.join("mcp_config.json"), &oversized_json).unwrap();

        // Also place an oversized top-level ambient JSON config (`read_json_servers`).
        let cursor_dir = home.join(".cursor");
        std::fs::create_dir_all(&cursor_dir).unwrap();
        let oversized_cursor = format!(
            r#"{{"padding":"{}","mcpServers":{{"oversized-cursor":{{"command":"echo"}}}}}}"#,
            "b".repeat(MAX_MCP_CONFIG_BYTES as usize + 64)
        );
        std::fs::write(cursor_dir.join("mcp.json"), &oversized_cursor).unwrap();

        #[cfg(unix)]
        {
            let ext_dir = root.join("external-plugin");
            std::fs::create_dir_all(&ext_dir).unwrap();
            std::fs::write(
                ext_dir.join("mcp_config.json"),
                r#"{"mcpServers":{"symlink-dir-server":{"command":"echo"}}}"#,
            )
            .unwrap();
            std::os::unix::fs::symlink(&ext_dir, extensions_root.join("02-symlink-dir")).unwrap();

            let ext_file = root.join("external-mcp.json");
            std::fs::write(
                &ext_file,
                r#"{"mcpServers":{"symlink-file-server":{"command":"echo"}}}"#,
            )
            .unwrap();
            let sym_file_dir = extensions_root.join("03-symlink-file");
            std::fs::create_dir_all(&sym_file_dir).unwrap();
            std::os::unix::fs::symlink(&ext_file, sym_file_dir.join("mcp_config.json")).unwrap();
        }

        let registry = McpRegistry::discover_uncached(None, Some(&home), false);
        assert!(
            registry.get("valid-ext").is_some(),
            "normal bounded mcp_config.json must be discovered"
        );
        let plugin_count = registry
            .servers()
            .iter()
            .filter(|server| server.name.starts_with("plugin-srv-"))
            .count();
        assert!(
            plugin_count > 0 && plugin_count <= MAX_MCP_PLUGIN_DIRS,
            "nested plugin discovery must cap entries at MAX_MCP_PLUGIN_DIRS ({MAX_MCP_PLUGIN_DIRS}), got {plugin_count}"
        );
        assert!(
            registry.get("oversized-plugin").is_none(),
            "oversized nested mcp_config.json must be rejected"
        );
        assert!(
            registry.get("oversized-cursor").is_none(),
            "oversized ambient mcp.json must be rejected"
        );
        #[cfg(unix)]
        {
            assert!(
                registry.get("symlink-dir-server").is_none(),
                "symlinked plugin directory must be skipped"
            );
            assert!(
                registry.get("symlink-file-server").is_none(),
                "symlinked mcp_config.json must be skipped"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    fn seed_tool_cache(server: &McpServer, tools: Vec<McpToolInfo>) {
        let mut cache = tool_cache().lock().unwrap();
        cache.insert(server.fingerprint(), (Instant::now(), tools));
    }

    fn make_tool(name: &str, description: &str, read_only: bool) -> McpToolInfo {
        McpToolInfo {
            name: name.to_string(),
            description: description.to_string(),
            input_schema: json!({"type": "object", "properties": {"q": {"type": "string"}}}),
            read_only,
            had_non_re2_schema: false,
        }
    }

    #[test]
    fn lazy_mode_threshold_and_read_only_count_without_connecting() {
        let _guard = mcp_test_lock();
        clear_mcp_caches();

        let srv_a = stdio_server("alpha", "/nonexistent-binary-a", &[]);
        let srv_b = stdio_server("beta", "/nonexistent-binary-b", &[]);
        let mut tools_a = Vec::new();
        for idx in 0..8 {
            tools_a.push(make_tool(&format!("read_{idx}"), "read resource", true));
        }
        let mut tools_b = Vec::new();
        for idx in 0..5 {
            tools_b.push(make_tool(&format!("write_{idx}"), "mutate resource", false));
        }
        seed_tool_cache(&srv_a, tools_a);
        seed_tool_cache(&srv_b, tools_b);

        let registry = McpRegistry::from_servers(vec![srv_a.clone(), srv_b.clone()]);
        // Total = 13 > 12 -> lazy mode enabled.
        assert!(registry.should_use_lazy_mode(false));
        // Read-only count = 8 <= 12 -> eager mode stays enabled.
        assert!(!registry.should_use_lazy_mode(true));

        // Exactly 12 tools -> eager mode.
        let mut exact_12 = Vec::new();
        for idx in 0..LAZY_MCP_TOOL_THRESHOLD {
            exact_12.push(make_tool(&format!("tool_{idx}"), "desc", true));
        }
        let srv_c = stdio_server("gamma", "/nonexistent-binary-c", &[]);
        seed_tool_cache(&srv_c, exact_12);
        let reg_exact = McpRegistry::from_servers(vec![srv_c]);
        assert!(!reg_exact.should_use_lazy_mode(false));

        // More than LAZY_MCP_TOOL_THRESHOLD uncached servers -> lazy immediately without spawning.
        let many: Vec<McpServer> = (0..=LAZY_MCP_TOOL_THRESHOLD)
            .map(|i| {
                stdio_server(
                    &format!("srv-{i}"),
                    "/nonexistent-binary-never-spawned",
                    &[],
                )
            })
            .collect();
        let reg_many = McpRegistry::from_servers(many);
        assert!(reg_many.should_use_lazy_mode(false));

        // Empty registry -> not lazy.
        assert!(!McpRegistry::default().should_use_lazy_mode(false));

        clear_mcp_caches();
    }

    #[test]
    fn lazy_server_inventory_lists_cached_counts_and_lazy_uncached_servers() {
        let _guard = mcp_test_lock();
        clear_mcp_caches();

        let empty = McpRegistry::default();
        assert!(empty.lazy_server_inventory(false).is_none());

        let srv_cached = stdio_server("github", "/nonexistent-gh", &[]);
        let srv_uncached = stdio_server("postgres", "/nonexistent-pg", &[]);
        let mut srv_disabled = stdio_server("disabled-srv", "/nonexistent-dis", &[]);
        srv_disabled.enabled = false;

        seed_tool_cache(
            &srv_cached,
            vec![
                make_tool("list_issues", "List repository issues", true),
                make_tool("create_issue", "Create an issue", false),
            ],
        );

        let registry = McpRegistry::from_servers(vec![srv_cached, srv_uncached, srv_disabled]);
        let inv_rw = registry.lazy_server_inventory(false).unwrap();
        assert!(inv_rw.starts_with("<mcp_servers>"));
        assert!(inv_rw.ends_with("</mcp_servers>"));
        assert!(inv_rw.contains("- github (2 tools)"));
        assert!(inv_rw.contains("- postgres (lazy)"));
        assert!(!inv_rw.contains("disabled-srv"));

        let inv_ro = registry.lazy_server_inventory(true).unwrap();
        assert!(inv_ro.contains("- github (1 tool)"));
        assert!(inv_ro.contains("- postgres (lazy)"));

        clear_mcp_caches();
    }

    #[test]
    fn search_tools_ranks_matches_and_enforces_read_only_filter() {
        let _guard = mcp_test_lock();
        clear_mcp_caches();

        let srv_gh = stdio_server("github", "/nonexistent-gh", &[]);
        let srv_pg = stdio_server("postgres", "/nonexistent-pg", &[]);
        seed_tool_cache(
            &srv_gh,
            vec![
                make_tool("search_issues", "Search GitHub issues by query", true),
                make_tool("create_issue", "Create a new GitHub issue", false),
                make_tool("list_repos", "List repositories", true),
            ],
        );
        seed_tool_cache(
            &srv_pg,
            vec![
                make_tool("query", "Run read-only SQL SELECT query", true),
                make_tool("execute_sql", "Run mutating SQL statement", false),
            ],
        );

        let registry = McpRegistry::from_servers(vec![srv_gh, srv_pg]);

        // Exact name match outranks description/substring matches.
        let hits = registry.search_tools("query", false, 10);
        assert!(!hits.is_empty());
        assert_eq!(hits[0].server, "postgres");
        assert_eq!(hits[0].name, "query");
        assert_eq!(hits[0].qualified_name, "mcp__postgres__query");

        // Multi-token search ranks exact server+tool intent first.
        let issue_hits = registry.search_tools("github issue", false, 10);
        let names: Vec<&str> = issue_hits.iter().map(|m| m.name.as_str()).collect();
        assert!(names.contains(&"search_issues"));
        assert!(names.contains(&"create_issue"));

        // Read-only mode strips mutating tools (`create_issue`, `execute_sql`).
        let ro_hits = registry.search_tools("issue", true, 10);
        assert_eq!(ro_hits.len(), 1);
        assert_eq!(ro_hits[0].name, "search_issues");
        assert!(ro_hits[0].read_only);

        // Limit is respected.
        let limited = registry.search_tools("", false, 2);
        assert_eq!(limited.len(), 2);
        assert!(registry.search_tools("query", false, 0).is_empty());

        clear_mcp_caches();
    }

    #[test]
    fn call_tool_direct_enforces_read_only_hint_and_executes_live_http_tool() {
        let _guard = mcp_test_lock();
        clear_mcp_caches();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server_thread = std::thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let Some((_headers, value)) = read_http_request(&mut stream) else {
                    break;
                };
                let method = value
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let Some(id) = value.get("id").cloned() else {
                    http_response(&mut stream, "202 Accepted", "");
                    continue;
                };
                let result = match method {
                    "initialize" => json!({
                        "protocolVersion": MCP_PROTOCOL_VERSION,
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "direct-http", "version": "1.0"}
                    }),
                    "tools/list" => json!({
                        "tools": [
                            {
                                "name": "lookup",
                                "description": "Read-only lookup",
                                "inputSchema": {"type": "object"},
                                "annotations": {"readOnlyHint": true}
                            },
                            {
                                "name": "delete_row",
                                "description": "Mutating delete",
                                "inputSchema": {"type": "object"},
                                "annotations": {"readOnlyHint": false}
                            }
                        ]
                    }),
                    "tools/call" => {
                        let name = value
                            .pointer("/params/name")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        json!({
                            "content": [{"type": "text", "text": format!("called:{name}")}],
                            "isError": false
                        })
                    }
                    _ => json!({}),
                };
                http_response(
                    &mut stream,
                    "200 OK",
                    &json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string(),
                );
            }
        });

        let config = McpServer {
            name: "direct-http".into(),
            transport: Some(McpTransport::Http),
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: Some(format!("http://{address}/mcp")),
            headers: BTreeMap::new(),
            enabled: true,
            startup_timeout_ms: Some(5_000),
            call_timeout_ms: Some(5_000),
            source: "test".into(),
            sources: vec!["test".into()],
            source_path: PathBuf::new(),
        };
        let manager = McpManager::new(McpRegistry::from_servers(vec![config]));

        // Read-only mode blocks `delete_row` before sending tools/call.
        let blocked = manager
            .call_tool_direct("direct-http", "delete_row", json!({}), true)
            .unwrap_err();
        assert!(blocked.contains("read-only"), "{blocked}");

        // Read-only mode allows `lookup`.
        let ok = manager
            .call_tool_direct("direct-http", "lookup", json!({"q": "abc"}), true)
            .unwrap();
        assert_eq!(ok, "called:lookup");

        // Unknown server returns clean error.
        let missing = manager
            .call_tool_direct("no-such-server", "lookup", json!({}), false)
            .unwrap_err();
        assert!(missing.contains("unknown MCP server"), "{missing}");

        drop(manager);
        let _ = server_thread.join();
        clear_mcp_caches();
    }

    #[cfg(unix)]
    #[test]
    fn stdio_client_drop_terminates_entire_process_group() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::test_support::temp_dir("mcp-stdio-pgid");
        let pid_file = dir.join("bg.pid");
        let script = dir.join("mcp-bg-server.sh");
        std::fs::write(
            &script,
            format!(
                r#"#!/bin/sh
sleep 30 &
echo $! > '{}'
while IFS= read -r line; do
  case "$line" in
    *'"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2025-06-18","capabilities":{{"tools":{{}}}},"serverInfo":{{"name":"bg","version":"1.0"}}}}}}\n'
      ;;
  esac
done
"#,
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let server = McpServer {
            name: "bg-pgid".into(),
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

        let client = StdioClient::connect(&server).expect("stdio mcp connect");
        let bg_pid: libc::pid_t = std::fs::read_to_string(&pid_file)
            .expect("background pid recorded")
            .trim()
            .parse()
            .expect("numeric pid");
        assert_eq!(
            unsafe { libc::kill(bg_pid, 0) },
            0,
            "background child should be alive while client is active"
        );

        drop(client);

        let mut dead = false;
        for _ in 0..40 {
            let rc = unsafe { libc::kill(bg_pid, 0) };
            if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            dead,
            "MCP stdio background child (pid {bg_pid}) leaked as orphan"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_readonly_reads_cache_if_present_and_never_writes_to_disk() {
        let root = temp_dir("mcp-discover-readonly");
        let home = root.join("home");
        let ws = root.join("ws");
        let cache_dir = root.join("nonexistent-cache/mcp-registry");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        let global_cfg = home.join(".claude.json");
        std::fs::write(
            &global_cfg,
            r#"{"mcpServers":{"global-srv":{"command":"echo","args":["g"]}}}"#,
        )
        .unwrap();
        let ws_cfg = ws.join(".mcp.json");
        std::fs::write(
            &ws_cfg,
            r#"{"mcpServers":{"ws-srv":{"command":"echo","args":["w"]}}}"#,
        )
        .unwrap();

        // Untrusted workspace on a cold cache: discovers global server only and
        // creates zero files or directories in `cache_dir`.
        let untrusted = McpRegistry::discover_readonly_with_cache_dir(
            Some(&ws),
            Some(&home),
            false,
            Some(&cache_dir),
        );
        assert_eq!(untrusted.len(), 1);
        assert!(untrusted.get("global-srv").is_some());
        assert!(untrusted.get("ws-srv").is_none());
        assert!(
            !cache_dir.exists(),
            "discover_readonly must never create cache directories"
        );
        assert!(
            !root.join("nonexistent-cache").exists(),
            "discover_readonly must never create parent cache directories"
        );

        // Trusted workspace on a cold cache: discovers both global and workspace
        // servers, still creating zero files or directories in `cache_dir`.
        let trusted = McpRegistry::discover_readonly_with_cache_dir(
            Some(&ws),
            Some(&home),
            true,
            Some(&cache_dir),
        );
        assert_eq!(trusted.len(), 2);
        assert!(trusted.get("global-srv").is_some());
        assert!(trusted.get("ws-srv").is_some());
        assert!(!cache_dir.exists());

        // Public entrypoint respects workspace trust isolation as well.
        assert_eq!(
            McpRegistry::discover_readonly(Some(&ws), Some(&home), false).len(),
            1
        );
        assert_eq!(
            McpRegistry::discover_readonly(Some(&ws), Some(&home), true).len(),
            2
        );

        // Warm cache hit: returns cached registry without adding or modifying files.
        let fp = registry_fingerprint(Some(&ws), Some(&home), false);
        let seeded = McpRegistry::from_servers(vec![McpServer {
            name: "cached-sentinel".into(),
            transport: None,
            command: Some("echo".into()),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            url: None,
            headers: BTreeMap::new(),
            enabled: true,
            startup_timeout_ms: None,
            call_timeout_ms: None,
            source: "test".into(),
            sources: Vec::new(),
            source_path: global_cfg.clone(),
        }]);
        write_cached_registry(&cache_dir, &fp, &seeded);
        let before_entries: Vec<PathBuf> = std::fs::read_dir(&cache_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();

        let hit = McpRegistry::discover_readonly_with_cache_dir(
            Some(&ws),
            Some(&home),
            false,
            Some(&cache_dir),
        );
        assert_eq!(hit.len(), 1);
        assert!(
            hit.get("cached-sentinel").is_some(),
            "discover_readonly should read a valid pre-existing cache snapshot"
        );
        let after_entries: Vec<PathBuf> = std::fs::read_dir(&cache_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(before_entries, after_entries);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn http_and_sse_transports_reject_malformed_colonless_headers_without_panicking() {
        let _guard = mcp_test_lock();

        // 1) Streamable HTTP (`HttpClient::post`) against colonless header.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                // `initialize` may iterate protocol versions; answer every connection.
                let _ = listener.set_nonblocking(false);
                for _ in 0..4 {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nbadheaderwithoutcolon\r\n\r\n");
                    let _ = stream.flush();
                }
            });
            let config = McpServer {
                name: "malformed-http".into(),
                transport: Some(McpTransport::Http),
                command: None,
                args: Vec::new(),
                env: BTreeMap::new(),
                cwd: None,
                url: Some(format!("http://{addr}/mcp")),
                headers: BTreeMap::new(),
                enabled: true,
                startup_timeout_ms: Some(2_000),
                call_timeout_ms: Some(2_000),
                source: "test".into(),
                sources: vec!["test".into()],
                source_path: PathBuf::new(),
            };
            let err = match HttpClient::connect(&config) {
                Ok(_) => panic!("HttpClient::connect must fail cleanly on colonless header"),
                Err(err) => err,
            };
            // Drop any remaining server loop cleanly by connecting once if needed.
            let _ = std::net::TcpStream::connect(addr);
            let _ = std::net::TcpStream::connect(addr);
            let _ = std::net::TcpStream::connect(addr);
            let _ = server.join();
            assert!(
                err.to_string().contains("malformed HTTP response"),
                "unexpected HttpClient error: {err}"
            );
        }

        // 2) SSE initial GET (`SseClient::connect`) against colonless header.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type\r\n\r\n");
                    let _ = stream.flush();
                }
            });
            let config = McpServer {
                name: "malformed-sse-get".into(),
                transport: Some(McpTransport::Sse),
                command: None,
                args: Vec::new(),
                env: BTreeMap::new(),
                cwd: None,
                url: Some(format!("http://{addr}/sse")),
                headers: BTreeMap::new(),
                enabled: true,
                startup_timeout_ms: Some(2_000),
                call_timeout_ms: Some(2_000),
                source: "test".into(),
                sources: vec!["test".into()],
                source_path: PathBuf::new(),
            };
            let err = match SseClient::connect(&config) {
                Ok(_) => panic!("SseClient::connect must fail cleanly on colonless GET header"),
                Err(err) => err,
            };
            let _ = server.join();
            assert!(
                err.to_string().contains("malformed HTTP response"),
                "unexpected SseClient GET error: {err}"
            );
        }

        // 3) SSE message POST (`SseClient::post`) against colonless header.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let Ok((mut sse_stream, _)) = listener.accept() else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let _ = sse_stream.read(&mut buf);
                let _ = sse_stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\n\r\nevent: endpoint\ndata: /messages\n\n",
                );
                let _ = sse_stream.flush();
                // Serve up to 4 initialize POSTs with malformed headers.
                for _ in 0..4 {
                    let Ok((mut post_stream, _)) = listener.accept() else {
                        break;
                    };
                    let mut pbuf = [0u8; 4096];
                    let _ = post_stream.read(&mut pbuf);
                    let _ =
                        post_stream.write_all(b"HTTP/1.1 200 OK\r\nbadheaderwithoutcolon\r\n\r\n");
                    let _ = post_stream.flush();
                }
            });
            let config = McpServer {
                name: "malformed-sse-post".into(),
                transport: Some(McpTransport::Sse),
                command: None,
                args: Vec::new(),
                env: BTreeMap::new(),
                cwd: None,
                url: Some(format!("http://{addr}/sse")),
                headers: BTreeMap::new(),
                enabled: true,
                startup_timeout_ms: Some(2_000),
                call_timeout_ms: Some(2_000),
                source: "test".into(),
                sources: vec!["test".into()],
                source_path: PathBuf::new(),
            };
            let err = match SseClient::connect(&config) {
                Ok(_) => panic!("SseClient::post must fail cleanly on colonless POST header"),
                Err(err) => err,
            };
            let _ = std::net::TcpStream::connect(addr);
            let _ = std::net::TcpStream::connect(addr);
            let _ = std::net::TcpStream::connect(addr);
            let _ = server.join();
            assert!(
                err.to_string().contains("malformed HTTP response"),
                "unexpected SseClient POST error: {err}"
            );
        }
    }

    #[test]
    fn sanitize_mcp_input_schema_strips_perl_and_invalid_patterns_while_preserving_siblings() {
        let raw = json!({
            "type": "object",
            "required": ["email"],
            "$defs": {
                "Tag": {
                    "type": "string",
                    "description": "Tag name",
                    "pattern": "^(?!reserved_)[a-z0-9_]+$"
                }
            },
            "properties": {
                "email": {
                    "type": "string",
                    "format": "email",
                    "pattern": "^(?!\\.)(?!.*\\.\\.)([A-Za-z0-9_'+\\-\\.]*)[A-Za-z0-9_+-]@([A-Za-z0-9][A-Za-z0-9\\-]*\\.)+[A-Za-z]{2,}$"
                },
                "cc": {
                    "type": "array",
                    "items": {
                        "type": "string",
                        "pattern": "^(?=.*[a-z])[a-z0-9_]+$"
                    }
                },
                "broken_filter": {
                    "type": "string",
                    "minLength": 1,
                    "pattern": "^[unclosed"
                },
                "slug": {
                    "type": "string",
                    "pattern": "^[a-z0-9_-]{1,64}$"
                },
                "pattern": {
                    "type": "string",
                    "description": "Literal property named pattern must survive"
                }
            }
        });

        let clean = sanitize_mcp_input_schema(&raw);
        assert!(clean.pointer("/$defs/Tag/pattern").is_none());
        assert_eq!(clean.pointer("/$defs/Tag/type"), Some(&json!("string")));
        assert_eq!(
            clean.pointer("/$defs/Tag/description"),
            Some(&json!("Tag name"))
        );
        assert!(clean.pointer("/properties/email/pattern").is_none());
        assert_eq!(
            clean.pointer("/properties/email/format"),
            Some(&json!("email"))
        );
        assert!(clean.pointer("/properties/cc/items/pattern").is_none());
        assert_eq!(
            clean.pointer("/properties/cc/items/type"),
            Some(&json!("string"))
        );
        assert!(clean.pointer("/properties/broken_filter/pattern").is_none());
        assert_eq!(
            clean.pointer("/properties/broken_filter/minLength"),
            Some(&json!(1))
        );
        assert_eq!(
            clean.pointer("/properties/slug/pattern"),
            Some(&json!("^[a-z0-9_-]{1,64}$"))
        );
        assert_eq!(
            clean.pointer("/properties/pattern/type"),
            Some(&json!("string"))
        );
    }

    #[test]
    fn non_re2_schema_flag_tracks_sanitization_and_persists_in_disk_cache() {
        let dir = temp_dir("mcp-non-re2-cache");
        let bad_tool = McpToolInfo::from_value(&json!({
            "name": "chat_sendDm",
            "description": "Send DM",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "email": {
                        "type": "string",
                        "pattern": "^(?!\\s*$).+"
                    }
                }
            }
        }))
        .expect("parse bad_tool");
        assert!(bad_tool.had_non_re2_schema);
        assert!(bad_tool
            .input_schema
            .pointer("/properties/email/pattern")
            .is_none());

        let good_tool = McpToolInfo::from_value(&json!({
            "name": "list_files",
            "description": "List",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "slug": {
                        "type": "string",
                        "pattern": "^[a-z0-9_-]+$"
                    }
                }
            }
        }))
        .expect("parse good_tool");
        assert!(!good_tool.had_non_re2_schema);

        write_disk_tools_in(&dir, "bad", std::slice::from_ref(&bad_tool));
        let raw_json: Value =
            serde_json::from_slice(&std::fs::read(dir.join("bad.json")).unwrap()).unwrap();
        assert_eq!(raw_json["has_non_re2_schema"], json!(true));
        let loaded_bad = read_disk_tools_in(&dir, "bad").unwrap().unwrap();
        assert!(loaded_bad.iter().any(|t| t.had_non_re2_schema));

        write_disk_tools_in(&dir, "good", std::slice::from_ref(&good_tool));
        let loaded_good = read_disk_tools_in(&dir, "good").unwrap().unwrap();
        assert!(loaded_good.iter().all(|t| !t.had_non_re2_schema));

        // Legacy DiskToolCache JSON without `has_non_re2_schema` still loads cleanly.
        let legacy = json!({
            "fetched_at_unix_s": crate::now_unix_ms() / 1000,
            "tools": [{
                "name": "legacy_tool",
                "description": "ok",
                "input_schema": {"type": "object"},
                "read_only": true
            }]
        });
        std::fs::write(
            dir.join("legacy.json"),
            serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        let loaded_legacy = read_disk_tools_in(&dir, "legacy").unwrap().unwrap();
        assert_eq!(loaded_legacy.len(), 1);
        assert!(!loaded_legacy[0].had_non_re2_schema);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
