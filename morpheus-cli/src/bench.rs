//! Fast read-only Day-0 absorption inventory (`morpheus absorb`) and
//! reproducible local overhead scoreboard (`morpheus bench`).
//!
//! Every measurement is computed live on the local machine:
//! - `morpheus absorb` is strictly read-only on user/workspace configs and
//!   bounds filesystem walks so it finishes well under 150 ms.
//! - `morpheus bench` measures real binary size, real `--version` cold-start
//!   timings (with a hard 3-second timeout per external CLI run), real
//!   absorption latency, real MCP eager-vs-lazy schema bytes, and real
//!   `HandoffPacket` seal/serialize/verify latency.

use crate::cli::BenchArgs;
use crate::commands::CliError;
use crate::theme::{self, Cell, Theme, Tone};
use crate::App;
use morpheus_core::MarkState;
use morpheus_runtime::tools::{mcp_call_tool, mcp_search_tools_tool, ToolDefinition};
use morpheus_runtime::{
    discover_all_instructions, discover_project_instructions, is_workspace_trusted,
    resolve_self_executable, HandoffMessage, HandoffPacket, McpRegistry, McpServer, McpToolInfo,
    SecretStore, SkillRegistry, LAZY_MCP_TOOL_THRESHOLD,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Per-run wall-clock timeout for `--version` cold-start probes so a hung
/// external CLI can never stall `morpheus bench`.
const EXTERNAL_CLI_TIMEOUT: Duration = Duration::from_secs(3);

/// Wall-clock budget for the bounded metadata-only session scan in `absorb`.
const SESSION_SCAN_BUDGET: Duration = Duration::from_millis(60);

/// Hard cap on visited filesystem entries during the bounded session scan.
const SESSION_SCAN_MAX_ENTRIES: usize = 15_000;

/// Number of iterations for the in-process `HandoffPacket` microbenchmark.
const HANDOFF_BENCH_ITERATIONS: usize = 25;

/// Card width for `morpheus absorb` receipt rendering.
const RECEIPT_WIDTH: usize = 80;

/// Harnesses checked by `morpheus absorb` in canonical display order.
const ABSORB_HARNESSES: &[(&str, &str)] = &[
    ("morpheus", "morpheus"),
    ("claude", "claude"),
    ("codex", "codex"),
    ("agy", "agy"),
    ("opencode", "opencode"),
    ("pi", "pi"),
    ("ollama", "ollama"),
];

/// External CLIs compared by `morpheus bench`.
const BENCH_EXTERNAL_CLIS: &[(&str, &str)] = &[
    ("claude", "claude"),
    ("codex", "codex"),
    ("agy", "agy"),
    ("opencode", "opencode"),
    ("pi", "pi"),
];

/// Built-in provider API-key env vars inspected (names only, never values).
const PROVIDER_KEY_ENVS: &[(&str, &str)] = &[
    ("ANTHROPIC_API_KEY", "anthropic"),
    ("OPENAI_API_KEY", "openai"),
    ("GEMINI_API_KEY", "gemini"),
    ("GOOGLE_API_KEY", "gemini"),
    ("DEEPSEEK_API_KEY", "deepseek"),
    ("OPENROUTER_API_KEY", "openrouter"),
];

// ---------------------------------------------------------------------------
// Data models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct HarnessInventoryItem {
    pub name: String,
    pub builtin: bool,
    pub installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub auth_ready: bool,
    pub auth_detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RulesInventory {
    pub total_active: usize,
    pub workspace_count: usize,
    pub global_count: usize,
    pub workspace_gated_count: usize,
    pub sources: BTreeMap<String, usize>,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillsInventory {
    pub total: usize,
    pub compiled_dags: usize,
    pub sources: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpInventory {
    pub servers_total: usize,
    pub servers_enabled: usize,
    pub servers_cached: usize,
    pub servers_uncached: usize,
    pub tools_cached: usize,
    pub lazy_threshold: usize,
    pub lazy_mode: bool,
    pub sources: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionsInventory {
    pub total: usize,
    pub truncated: bool,
    pub sources: BTreeMap<String, usize>,
}

/// Cached tool definitions grouped by MCP server name.
type CachedServerTools = Vec<(String, Vec<McpToolInfo>)>;

#[derive(Debug, Clone, Serialize)]
pub struct AbsorbReport {
    pub workspace: String,
    pub workspace_trusted: bool,
    pub read_only: bool,
    pub configs_modified: usize,
    pub absorption_ms: f64,
    pub harnesses_detected: usize,
    pub harnesses_checked: usize,
    pub ready_provider_keys: Vec<String>,
    pub harnesses: Vec<HarnessInventoryItem>,
    pub rules: RulesInventory,
    pub skills: SkillsInventory,
    pub mcp: McpInventory,
    pub sessions: SessionsInventory,
    #[serde(skip)]
    cached_mcp_tools: CachedServerTools,
    #[serde(skip)]
    uncached_mcp_servers: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct TimingStats {
    runs: usize,
    median_ms: f64,
    p95_ms: f64,
    min_ms: f64,
    max_ms: f64,
    samples_ms: Vec<f64>,
}

#[derive(Debug, Clone, Serialize)]
struct CliBenchRow {
    name: String,
    builtin: bool,
    installed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolved_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runtime_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    binary_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    binary_mib: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    timed_out: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    timing: Option<TimingStats>,
    #[serde(skip_serializing_if = "Option::is_none")]
    relative_vs_morpheus: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
struct McpSchemaBench {
    source: String,
    mode: String,
    servers_measured: usize,
    tools_measured: usize,
    local_servers_enabled: usize,
    local_tools_cached: usize,
    lazy_threshold: usize,
    eager_bytes: usize,
    eager_est_tokens: usize,
    lazy_bytes: usize,
    lazy_est_tokens: usize,
    saved_bytes: usize,
    saved_est_tokens: usize,
    saved_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
struct HandoffBench {
    iterations: usize,
    messages: usize,
    handles: usize,
    packet_bytes: usize,
    prompt_block_bytes: usize,
    median_us: f64,
    p95_us: f64,
    median_ms: f64,
    p95_ms: f64,
}

#[derive(Debug, Clone, Serialize)]
struct BenchReport {
    morpheus_version: String,
    os: String,
    arch: String,
    workspace: String,
    runs: usize,
    timeout_ms: u64,
    morpheus: CliBenchRow,
    absorption: AbsorbSummary,
    mcp_schema: McpSchemaBench,
    handoff: HandoffBench,
    comparisons: Vec<CliBenchRow>,
}

#[derive(Debug, Clone, Serialize)]
struct AbsorbSummary {
    absorption_ms: f64,
    harnesses_detected: usize,
    rules_active: usize,
    skills_total: usize,
    mcp_servers: usize,
    mcp_tools_cached: usize,
    mcp_lazy_mode: bool,
    sessions_total: usize,
    sessions_truncated: bool,
}

#[derive(Debug, Deserialize)]
struct DiskToolCacheEntry {
    #[serde(default)]
    tools: Vec<McpToolInfo>,
    #[serde(default)]
    error: Option<String>,
}

// ---------------------------------------------------------------------------
// Public CLI entrypoints
// ---------------------------------------------------------------------------

/// `morpheus absorb [--json]`
pub fn cmd_absorb(app: &App) -> Result<i32, CliError> {
    let host = crate::sanitize_segment(&crate::host_name(), "local");
    let report = collect_absorb_inventory(&app.dir, &host);

    if app.json {
        let value = absorb_report_json(&report);
        app.emit("", value);
    } else {
        let card = render_absorb_receipt(&app.theme, &report);
        app.emit(card, Value::Null);
    }
    Ok(0)
}

/// `morpheus bench [--markdown] [--json] [--runs N]`
pub fn cmd_bench(app: &App, args: BenchArgs) -> Result<i32, CliError> {
    let runs = args.runs.clamp(1, 50);
    let host = crate::sanitize_segment(&crate::host_name(), "local");
    let report = run_benchmark(&app.dir, &host, runs)?;

    if app.json {
        let value = serde_json::to_value(&report)?;
        app.emit("", value);
    } else if args.markdown {
        let md = render_bench_markdown(&report);
        app.emit(md, Value::Null);
    } else {
        let human = render_bench_terminal(&app.theme, &report);
        app.emit(human, Value::Null);
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// Absorption inventory (read-only, bounded)
// ---------------------------------------------------------------------------

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

fn find_on_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn env_non_empty(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| !v.is_empty())
}

fn mcp_tools_cache_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("MORPHEUS_MCP_CACHE_DIR").filter(|value| !value.is_empty())
    {
        return Some(PathBuf::from(dir));
    }
    if let Some(cache) = std::env::var_os("XDG_CACHE_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(cache).join("morpheus").join("mcp-tools"));
    }
    home_dir().map(|home| home.join(".cache").join("morpheus").join("mcp-tools"))
}

fn read_cached_tools_readonly(
    cache_dir: Option<&Path>,
    server: &McpServer,
) -> Option<Vec<McpToolInfo>> {
    let dir = cache_dir?;
    let path = dir.join(format!("{}.json", server.fingerprint()));
    let text = std::fs::read_to_string(path).ok()?;
    let entry: DiskToolCacheEntry = serde_json::from_str(&text).ok()?;
    if entry.error.is_some() {
        return None;
    }
    Some(entry.tools)
}

fn detect_ready_provider_keys() -> Vec<String> {
    let store = SecretStore::load().unwrap_or_default();
    let mut ready = Vec::new();
    for &(env_name, _provider) in PROVIDER_KEY_ENVS {
        let has_env = env_non_empty(env_name);
        let has_secret = store
            .get(env_name)
            .is_some_and(|val| !val.trim().is_empty());
        if has_env || has_secret {
            ready.push(env_name.to_string());
        }
    }
    ready
}

fn probe_harness_inventory(
    home: Option<&Path>,
    ready_keys: &[String],
) -> Vec<HarnessInventoryItem> {
    let codex_home = std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".codex")));
    let xdg_config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".config")));
    let xdg_data = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".local").join("share")));
    let ollama_installed = find_on_path("ollama").is_some();

    let mut items = Vec::with_capacity(ABSORB_HARNESSES.len());
    for &(name, binary) in ABSORB_HARNESSES {
        if name == "morpheus" {
            let exe = resolve_self_executable()
                .map(|s| s.program)
                .or_else(|_| std::env::current_exe())
                .ok()
                .map(|p| p.display().to_string());
            let (auth_ready, auth_detail) = if !ready_keys.is_empty() {
                (true, format!("{} provider key(s)", ready_keys.len()))
            } else if ollama_installed {
                (true, "built-in + local ollama".to_string())
            } else {
                (false, "built-in (set API key or ollama)".to_string())
            };
            items.push(HarnessInventoryItem {
                name: name.to_string(),
                builtin: true,
                installed: true,
                path: exe,
                auth_ready,
                auth_detail,
            });
            continue;
        }

        let found = find_on_path(binary);
        let installed = found.is_some();
        let path = found.map(|p| p.display().to_string());

        let (auth_ready, auth_detail) = if !installed {
            (false, "not on PATH".to_string())
        } else {
            match name {
                "claude" => {
                    if env_non_empty("ANTHROPIC_API_KEY") {
                        (true, "ANTHROPIC_API_KEY".to_string())
                    } else if home.is_some_and(|h| {
                        h.join(".claude").join(".credentials.json").is_file()
                            || h.join(".claude.json").is_file()
                    }) {
                        (true, "credentials/config".to_string())
                    } else {
                        (false, "login needed".to_string())
                    }
                }
                "codex" => {
                    if env_non_empty("OPENAI_API_KEY") {
                        (true, "OPENAI_API_KEY".to_string())
                    } else if codex_home.as_ref().is_some_and(|d| {
                        d.join("auth.json").is_file() || d.join("config.toml").is_file()
                    }) {
                        (true, "auth/config".to_string())
                    } else {
                        (false, "login needed".to_string())
                    }
                }
                "agy" => {
                    if env_non_empty("GEMINI_API_KEY") || env_non_empty("GOOGLE_API_KEY") {
                        (true, "GEMINI/GOOGLE key".to_string())
                    } else if home.is_some_and(|h| {
                        h.join(".gemini").join("oauth_creds.json").is_file()
                            || h.join(".gemini").join("google_accounts.json").is_file()
                            || h.join(".gemini").join("antigravity-cli").is_dir()
                    }) {
                        (true, "oauth/profile".to_string())
                    } else {
                        (false, "login needed".to_string())
                    }
                }
                "opencode" => {
                    if xdg_data
                        .as_ref()
                        .is_some_and(|d| d.join("opencode").join("auth.json").is_file())
                    {
                        (true, "auth.json".to_string())
                    } else if !ready_keys.is_empty() {
                        (true, "provider env key".to_string())
                    } else if xdg_config.as_ref().is_some_and(|d| {
                        d.join("opencode").join("opencode.json").is_file()
                            || d.join("opencode").join("opencode.jsonc").is_file()
                    }) {
                        (true, "config".to_string())
                    } else {
                        (false, "not configured".to_string())
                    }
                }
                "pi" => {
                    if home.is_some_and(|h| {
                        h.join(".pi").join("agent").join("auth.json").is_file()
                            || h.join(".pi").join("agent").join("models.json").is_file()
                    }) {
                        (true, "auth/models".to_string())
                    } else if !ready_keys.is_empty() {
                        (true, "provider env key".to_string())
                    } else {
                        (false, "not configured".to_string())
                    }
                }
                "ollama" => (true, "local (no key)".to_string()),
                _ => (false, "unknown".to_string()),
            }
        };

        items.push(HarnessInventoryItem {
            name: name.to_string(),
            builtin: false,
            installed,
            path,
            auth_ready,
            auth_detail,
        });
    }

    items
}

fn collect_rules_inventory(dir: &Path, home: Option<&Path>, trusted: bool) -> RulesInventory {
    let active = discover_all_instructions(Some(dir), home, trusted);
    let mut workspace_count = 0usize;
    let mut global_count = 0usize;
    let mut sources: BTreeMap<String, usize> = BTreeMap::new();
    let mut files = Vec::with_capacity(active.len());

    for inst in &active {
        if inst.is_global {
            global_count += 1;
        } else {
            workspace_count += 1;
        }
        *sources.entry(inst.source.to_string()).or_default() += 1;
        files.push(inst.relative_path.clone());
    }

    let workspace_gated_count = if trusted {
        0
    } else {
        discover_project_instructions(dir).len()
    };

    RulesInventory {
        total_active: active.len(),
        workspace_count,
        global_count,
        workspace_gated_count,
        sources,
        files,
    }
}

fn collect_skills_inventory(dir: &Path) -> SkillsInventory {
    let registry = SkillRegistry::discover_for(Some(dir));
    let mut sources: BTreeMap<String, usize> = BTreeMap::new();
    let mut compiled_dags = 0usize;

    for skill in registry.skills() {
        *sources.entry(skill.source.clone()).or_default() += 1;
        if skill.is_compiled() {
            compiled_dags += 1;
        }
    }

    SkillsInventory {
        total: registry.len(),
        compiled_dags,
        sources,
    }
}

fn collect_mcp_inventory(
    dir: &Path,
    home: Option<&Path>,
    trusted: bool,
) -> (McpInventory, CachedServerTools, Vec<String>) {
    let registry = McpRegistry::discover_readonly(Some(dir), home, trusted);
    let cache_dir = mcp_tools_cache_dir();

    let mut sources: BTreeMap<String, usize> = BTreeMap::new();
    let mut servers_enabled = 0usize;
    let mut servers_cached = 0usize;
    let mut servers_uncached = 0usize;
    let mut tools_cached = 0usize;
    let mut cached_mcp_tools = Vec::new();
    let mut uncached_mcp_servers = Vec::new();

    for server in registry.servers() {
        let src = if server.source.is_empty() {
            "other".to_string()
        } else {
            server.source.clone()
        };
        *sources.entry(src).or_default() += 1;
        if !server.enabled {
            continue;
        }
        servers_enabled += 1;
        if let Some(tools) = read_cached_tools_readonly(cache_dir.as_deref(), server) {
            servers_cached += 1;
            tools_cached = tools_cached.saturating_add(tools.len());
            cached_mcp_tools.push((server.name.clone(), tools));
        } else {
            servers_uncached += 1;
            uncached_mcp_servers.push(server.name.clone());
        }
    }

    let lazy_mode =
        tools_cached > LAZY_MCP_TOOL_THRESHOLD || servers_enabled > LAZY_MCP_TOOL_THRESHOLD;

    let inventory = McpInventory {
        servers_total: registry.len(),
        servers_enabled,
        servers_cached,
        servers_uncached,
        tools_cached,
        lazy_threshold: LAZY_MCP_TOOL_THRESHOLD,
        lazy_mode,
        sources,
    };
    (inventory, cached_mcp_tools, uncached_mcp_servers)
}

/// Bounded, metadata-only count of searchable sessions across Morpheus and
/// foreign harnesses (`pi`, `claude`, `codex`, `reasonix`, `qwen-code`, `agy`).
///
/// Opens zero session files and stops immediately when the wall-clock budget
/// or visited-entry cap is reached.
fn count_searchable_sessions_bounded(
    dir: &Path,
    host: &str,
    home: Option<&Path>,
) -> SessionsInventory {
    let deadline = Instant::now() + SESSION_SCAN_BUDGET;
    let mut visited = 0usize;
    let mut truncated = false;
    let mut sources: BTreeMap<String, usize> = BTreeMap::new();

    // 1. Morpheus tabs in the resolved profile state directory (read-only).
    let (_profile, state_dir) = crate::tui::resolve_cli_profile_state_dir(dir);
    let prefix = format!("{host}-");
    let mut morpheus_tabs: HashSet<String> = HashSet::new();
    for subdir in ["logs", "transcripts"] {
        if let Ok(entries) = std::fs::read_dir(state_dir.join(subdir)) {
            for entry in entries.flatten() {
                visited += 1;
                if visited >= SESSION_SCAN_MAX_ENTRIES || Instant::now() >= deadline {
                    truncated = true;
                    break;
                }
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                let Some(rest) = name.strip_prefix(&prefix) else {
                    continue;
                };
                let Some(tab) = rest.strip_suffix(".jsonl") else {
                    continue;
                };
                if !tab.is_empty() {
                    morpheus_tabs.insert(tab.to_string());
                }
            }
        }
        if truncated {
            break;
        }
    }
    if !morpheus_tabs.is_empty() {
        sources.insert("morpheus".to_string(), morpheus_tabs.len());
    }

    // 2. Foreign harness session roots (matching `morpheus-runtime/src/sessions.rs`).
    if let Some(home) = home {
        let codex_sessions = std::env::var_os("CODEX_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"))
            .join("sessions");

        let roots: Vec<(&str, PathBuf, usize)> = vec![
            ("claude", home.join(".claude").join("projects"), 3),
            ("codex", codex_sessions, 4),
            ("pi", home.join(".pi").join("agent").join("sessions"), 3),
            ("reasonix", home.join(".reasonix").join("sessions"), 3),
            ("reasonix", home.join(".reasonix").join("projects"), 4),
            (
                "reasonix",
                home.join(".local").join("share").join("reasonix"),
                3,
            ),
            ("qwen-code", home.join(".qwen").join("projects"), 3),
        ];

        for (label, root, max_depth) in roots {
            if truncated || Instant::now() >= deadline {
                truncated = true;
                break;
            }
            if !root.is_dir() {
                continue;
            }
            let mut count = 0usize;
            walk_jsonl_bounded(
                &root,
                max_depth,
                deadline,
                &mut visited,
                &mut count,
                &mut truncated,
            );
            if count > 0 {
                *sources.entry(label.to_string()).or_default() += count;
            }
        }

        // 3. Antigravity (`agy`) sessions under `~/.gemini/antigravity-cli/brain/`.
        if !truncated && Instant::now() < deadline {
            let brain = home.join(".gemini").join("antigravity-cli").join("brain");
            if let Ok(entries) = std::fs::read_dir(&brain) {
                let mut agy_count = 0usize;
                for entry in entries.flatten() {
                    visited += 1;
                    if visited >= SESSION_SCAN_MAX_ENTRIES || Instant::now() >= deadline {
                        truncated = true;
                        break;
                    }
                    if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                        continue;
                    }
                    let transcript = entry
                        .path()
                        .join(".system_generated")
                        .join("logs")
                        .join("transcript.jsonl");
                    if transcript.is_file() {
                        agy_count += 1;
                    }
                }
                if agy_count > 0 {
                    *sources.entry("agy".to_string()).or_default() += agy_count;
                }
            }
        }
    }

    let total: usize = sources.values().sum();
    SessionsInventory {
        total,
        truncated,
        sources,
    }
}

fn walk_jsonl_bounded(
    dir: &Path,
    depth_remaining: usize,
    deadline: Instant,
    visited: &mut usize,
    count: &mut usize,
    truncated: &mut bool,
) {
    if *truncated || Instant::now() >= deadline {
        *truncated = true;
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        *visited += 1;
        if *visited >= SESSION_SCAN_MAX_ENTRIES || Instant::now() >= deadline {
            *truncated = true;
            return;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            if depth_remaining == 0 {
                continue;
            }
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name == "subagents")
            {
                continue;
            }
            walk_jsonl_bounded(
                &entry.path(),
                depth_remaining - 1,
                deadline,
                visited,
                count,
                truncated,
            );
            if *truncated {
                return;
            }
        } else if ft.is_file()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.ends_with(".jsonl"))
        {
            *count += 1;
        }
    }
}

pub fn collect_absorb_inventory(dir: &Path, host: &str) -> AbsorbReport {
    let started = Instant::now();
    let home = home_dir();
    let trusted = is_workspace_trusted(dir);

    let ready_provider_keys = detect_ready_provider_keys();
    let harnesses = probe_harness_inventory(home.as_deref(), &ready_provider_keys);
    let harnesses_detected = harnesses.iter().filter(|h| h.installed).count();
    let harnesses_checked = harnesses.len();

    let rules = collect_rules_inventory(dir, home.as_deref(), trusted);
    let skills = collect_skills_inventory(dir);
    let (mcp, cached_mcp_tools, uncached_mcp_servers) =
        collect_mcp_inventory(dir, home.as_deref(), trusted);
    let sessions = count_searchable_sessions_bounded(dir, host, home.as_deref());

    let absorption_ms = round2(started.elapsed().as_secs_f64() * 1000.0);

    AbsorbReport {
        workspace: dir.display().to_string(),
        workspace_trusted: trusted,
        read_only: true,
        configs_modified: 0,
        absorption_ms,
        harnesses_detected,
        harnesses_checked,
        ready_provider_keys,
        harnesses,
        rules,
        skills,
        mcp,
        sessions,
        cached_mcp_tools,
        uncached_mcp_servers,
    }
}

fn absorb_report_json(report: &AbsorbReport) -> Value {
    json!({
        "status": "ok",
        "read_only": report.read_only,
        "configs_modified": report.configs_modified,
        "workspace": report.workspace,
        "workspace_trusted": report.workspace_trusted,
        "absorption_ms": report.absorption_ms,
        "harnesses": {
            "detected_count": report.harnesses_detected,
            "total_checked": report.harnesses_checked,
            "ready_provider_keys": report.ready_provider_keys,
            "items": report.harnesses,
        },
        "rules": report.rules,
        "skills": report.skills,
        "mcp": report.mcp,
        "sessions": report.sessions,
    })
}

// ---------------------------------------------------------------------------
// Absorption Receipt ANSI rendering
// ---------------------------------------------------------------------------

fn render_absorb_receipt(theme: &Theme, report: &AbsorbReport) -> String {
    let inner_width = RECEIPT_WIDTH - 4;
    let mut lines = Vec::new();

    // Top border with title
    let title = "MORPHEUS ABSORPTION RECEIPT";
    let fill = RECEIPT_WIDTH.saturating_sub(5 + title.chars().count());
    lines.push(format!(
        "{}{}{}{}",
        theme.dim("┌─ "),
        theme.bold(theme.teal(title)),
        theme.dim(format!(" {}", "─".repeat(fill))),
        theme.dim("┐"),
    ));

    // Headline summary bar
    let headline = format!(
        "Absorbed in {:.1} ms · read-only · zero configs modified",
        report.absorption_ms
    );
    lines.push(card_line(
        theme,
        &truncate_chars(&headline, inner_width),
        Tone::Verified,
        inner_width,
    ));
    lines.push(card_divider(theme, inner_width));

    // Harnesses row
    let installed_summary: Vec<String> = report
        .harnesses
        .iter()
        .filter(|h| h.installed)
        .map(|h| {
            let tag = if h.auth_ready { "ready" } else { "no-auth" };
            format!("{} ({tag})", h.name)
        })
        .collect();
    let harnesses_val = format!(
        "{}/{} detected · {}",
        report.harnesses_detected,
        report.harnesses_checked,
        installed_summary.join(", ")
    );
    push_labeled_row(
        theme,
        &mut lines,
        "Harnesses",
        &harnesses_val,
        Tone::Plain,
        inner_width,
    );

    // Rules row
    let mut rules_val = format!(
        "{} active ({} workspace, {} global)",
        report.rules.total_active, report.rules.workspace_count, report.rules.global_count
    );
    if report.rules.workspace_gated_count > 0 {
        rules_val.push_str(&format!(
            " · {} workspace gated (`morpheus trust`)",
            report.rules.workspace_gated_count
        ));
    } else if !report.rules.files.is_empty() {
        let preview: Vec<&str> = report
            .rules
            .files
            .iter()
            .take(4)
            .map(String::as_str)
            .collect();
        let extra = report.rules.files.len().saturating_sub(preview.len());
        rules_val.push_str(&format!(" · {}", preview.join(", ")));
        if extra > 0 {
            rules_val.push_str(&format!(", +{extra}"));
        }
    }
    push_labeled_row(
        theme,
        &mut lines,
        "Rules",
        &rules_val,
        if report.rules.total_active > 0 {
            Tone::Plain
        } else {
            Tone::Dim
        },
        inner_width,
    );

    // Skills row
    let skills_val = if report.skills.total == 0 {
        "0 skills discovered".to_string()
    } else {
        let mut s = format!(
            "{} skill{} · {}",
            format_usize(report.skills.total),
            if report.skills.total == 1 { "" } else { "s" },
            format_source_breakdown(&report.skills.sources, 5)
        );
        if report.skills.compiled_dags > 0 {
            s.push_str(&format!(" ({} compiled DAG)", report.skills.compiled_dags));
        }
        s
    };
    push_labeled_row(
        theme,
        &mut lines,
        "Skills",
        &skills_val,
        if report.skills.total > 0 {
            Tone::Plain
        } else {
            Tone::Dim
        },
        inner_width,
    );

    // MCP row
    let mcp_tone = if report.mcp.lazy_mode {
        Tone::Chrome
    } else if report.mcp.servers_enabled > 0 {
        Tone::Plain
    } else {
        Tone::Dim
    };
    let mcp_val = if report.mcp.servers_total == 0 {
        "0 MCP servers configured".to_string()
    } else {
        let server_noun = if report.mcp.servers_total == 1 {
            "server"
        } else {
            "servers"
        };
        let mut parts = vec![if report.mcp.servers_enabled == report.mcp.servers_total {
            format!("{} {server_noun}", report.mcp.servers_total)
        } else {
            format!(
                "{} {server_noun} ({} enabled)",
                report.mcp.servers_total, report.mcp.servers_enabled
            )
        }];
        if report.mcp.tools_cached > 0 {
            let suffix = if report.mcp.servers_uncached > 0 {
                format!("+ ({} uncached)", report.mcp.servers_uncached)
            } else {
                String::new()
            };
            parts.push(format!(
                "{} tool{}{suffix}",
                format_usize(report.mcp.tools_cached),
                if report.mcp.tools_cached == 1 {
                    ""
                } else {
                    "s"
                }
            ));
        } else if report.mcp.servers_uncached > 0 {
            parts.push(format!("{} uncached", report.mcp.servers_uncached));
        }
        if report.mcp.lazy_mode {
            parts.push(format!(
                "lazy-MCP active (>{} tools)",
                report.mcp.lazy_threshold
            ));
        } else {
            parts.push(format!(
                "direct mode (<={} tools)",
                report.mcp.lazy_threshold
            ));
        }
        parts.join(" · ")
    };
    push_labeled_row(theme, &mut lines, "MCP", &mcp_val, mcp_tone, inner_width);

    // Sessions row
    let sessions_val = if report.sessions.total == 0 {
        "0 past sessions found".to_string()
    } else {
        let plus = if report.sessions.truncated { "+" } else { "" };
        format!(
            "{}{plus} searchable · {}",
            format_usize(report.sessions.total),
            format_source_breakdown(&report.sessions.sources, 5)
        )
    };
    push_labeled_row(
        theme,
        &mut lines,
        "Sessions",
        &sessions_val,
        if report.sessions.total > 0 {
            Tone::Plain
        } else {
            Tone::Dim
        },
        inner_width,
    );

    lines.push(card_divider(theme, inner_width));
    push_labeled_row(
        theme,
        &mut lines,
        "Next",
        "morpheus · morpheus bench · Ctrl+P hotswap · /resume · /undo",
        Tone::Dim,
        inner_width,
    );

    lines.push(format!(
        "{}{}{}",
        theme.dim("└"),
        theme.dim("─".repeat(RECEIPT_WIDTH - 2)),
        theme.dim("┘"),
    ));
    lines.join("\n")
}

fn card_divider(theme: &Theme, inner_width: usize) -> String {
    format!(
        "{} {} {}",
        theme.dim("│"),
        theme.dim("─".repeat(inner_width)),
        theme.dim("│"),
    )
}

fn card_line(theme: &Theme, text: &str, tone: Tone, inner_width: usize) -> String {
    let len = text.chars().count();
    let pad = inner_width.saturating_sub(len);
    format!(
        "{} {}{} {}",
        theme.dim("│"),
        theme.tone(tone, text),
        " ".repeat(pad),
        theme.dim("│"),
    )
}

fn push_labeled_row(
    theme: &Theme,
    lines: &mut Vec<String>,
    label: &str,
    value: &str,
    tone: Tone,
    inner_width: usize,
) {
    let label_width = 11usize;
    let value_width = inner_width.saturating_sub(label_width);
    let wrapped = wrap_words(value, value_width);
    for (idx, chunk) in wrapped.into_iter().enumerate() {
        let lbl = if idx == 0 { label } else { "" };
        let lbl_pad = label_width.saturating_sub(lbl.chars().count());
        let val_pad = value_width.saturating_sub(chunk.chars().count());
        lines.push(format!(
            "{} {}{}{}{} {}",
            theme.dim("│"),
            theme.dim(lbl),
            " ".repeat(lbl_pad),
            theme.tone(tone, &chunk),
            " ".repeat(val_pad),
            theme.dim("│"),
        ));
    }
}

fn format_source_breakdown(sources: &BTreeMap<String, usize>, max_items: usize) -> String {
    let mut pairs: Vec<(&String, &usize)> = sources.iter().collect();
    pairs.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    let shown: Vec<String> = pairs
        .iter()
        .take(max_items)
        .map(|(k, v)| format!("{k} ({})", format_usize(**v)))
        .collect();
    let extra = pairs.len().saturating_sub(max_items);
    if extra > 0 {
        format!("{}, +{extra} more", shown.join(", "))
    } else {
        shown.join(", ")
    }
}

// ---------------------------------------------------------------------------
// Reproducible Harness Overhead Scoreboard (`morpheus bench`)
// ---------------------------------------------------------------------------

fn run_benchmark(dir: &Path, host: &str, runs: usize) -> Result<BenchReport, CliError> {
    // 1. Current morpheus binary size & cold-start `--version` timing.
    let self_path = resolve_self_executable()
        .map(|s| s.program)
        .or_else(|_| std::env::current_exe())
        .unwrap_or_else(|_| PathBuf::from("morpheus"));
    let morpheus_row = benchmark_cli("morpheus", true, &self_path, runs, None);
    let morpheus_median = morpheus_row.timing.as_ref().map(|t| t.median_ms);

    // 2. Real absorption latency.
    let absorb = collect_absorb_inventory(dir, host);

    // 3. Real MCP eager-vs-lazy schema overhead.
    let mcp_schema = benchmark_mcp_schema_overhead(&absorb);

    // 4. Real HandoffPacket serialize + verify latency.
    let handoff = benchmark_handoff_packet()?;

    // 5. Cold-start `--version` comparison against installed external CLIs.
    let mut comparisons = Vec::with_capacity(BENCH_EXTERNAL_CLIS.len());
    for &(name, binary) in BENCH_EXTERNAL_CLIS {
        if let Some(path) = find_on_path(binary) {
            comparisons.push(benchmark_cli(name, false, &path, runs, morpheus_median));
        } else {
            comparisons.push(CliBenchRow {
                name: name.to_string(),
                builtin: false,
                installed: false,
                path: None,
                resolved_path: None,
                runtime_kind: None,
                binary_bytes: None,
                binary_mib: None,
                version: None,
                timed_out: false,
                timing: None,
                relative_vs_morpheus: None,
            });
        }
    }

    Ok(BenchReport {
        morpheus_version: env!("CARGO_PKG_VERSION").to_string(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        workspace: dir.display().to_string(),
        runs,
        timeout_ms: EXTERNAL_CLI_TIMEOUT.as_millis() as u64,
        morpheus: morpheus_row,
        absorption: AbsorbSummary {
            absorption_ms: absorb.absorption_ms,
            harnesses_detected: absorb.harnesses_detected,
            rules_active: absorb.rules.total_active,
            skills_total: absorb.skills.total,
            mcp_servers: absorb.mcp.servers_enabled,
            mcp_tools_cached: absorb.mcp.tools_cached,
            mcp_lazy_mode: absorb.mcp.lazy_mode,
            sessions_total: absorb.sessions.total,
            sessions_truncated: absorb.sessions.truncated,
        },
        mcp_schema,
        handoff,
        comparisons,
    })
}

fn benchmark_cli(
    name: &str,
    builtin: bool,
    path: &Path,
    runs: usize,
    baseline_median_ms: Option<f64>,
) -> CliBenchRow {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let binary_bytes = std::fs::metadata(&resolved).ok().map(|m| m.len());
    let binary_mib = binary_bytes.map(|b| round2(b as f64 / (1024.0 * 1024.0)));
    let runtime_kind = detect_runtime_kind(&resolved);

    let mut samples_ms = Vec::with_capacity(runs);
    let mut version: Option<String> = None;
    let mut timed_out = false;

    // Isolate external CLI `--version` probes from the caller's HOME/XDG/workspace
    // directories because some third-party CLIs (e.g., `opencode --version`)
    // eagerly create cache/state/config/log directories on startup.
    let probe_env = (!builtin).then(|| TempProbeEnv::create(name));

    for idx in 0..runs {
        let capture_output = idx == 0;
        match run_version_timed(
            path,
            EXTERNAL_CLI_TIMEOUT,
            capture_output,
            probe_env.as_ref(),
        ) {
            VersionRun::Completed {
                duration_ms,
                version_line,
            } => {
                samples_ms.push(round2(duration_ms));
                if version.is_none() {
                    version = version_line;
                }
            }
            VersionRun::TimedOut => {
                timed_out = true;
                break;
            }
            VersionRun::Failed => {
                break;
            }
        }
    }

    let timing = compute_timing_stats(&samples_ms);
    let relative_vs_morpheus = match (baseline_median_ms, timing.as_ref()) {
        (Some(base), Some(t)) if base > 0.0 => Some(round2(t.median_ms / base)),
        (None, Some(_)) if builtin => Some(1.0),
        _ => None,
    };

    CliBenchRow {
        name: name.to_string(),
        builtin,
        installed: true,
        path: Some(path.display().to_string()),
        resolved_path: Some(resolved.display().to_string()),
        runtime_kind,
        binary_bytes,
        binary_mib,
        version,
        timed_out,
        timing,
        relative_vs_morpheus,
    }
}

fn detect_runtime_kind(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut header = [0u8; 96];
    let n = file.read(&mut header).ok()?;
    if n == 0 {
        return None;
    }
    let slice = &header[..n];
    if slice.starts_with(b"\x7fELF") {
        return Some("native (ELF)".to_string());
    }
    if n >= 4
        && matches!(
            &slice[..4],
            [0xfe, 0xed, 0xfa, 0xce]
                | [0xfe, 0xed, 0xfa, 0xcf]
                | [0xce, 0xfa, 0xed, 0xfe]
                | [0xcf, 0xfa, 0xed, 0xfe]
                | [0xca, 0xfe, 0xba, 0xbe]
        )
    {
        return Some("native (Mach-O)".to_string());
    }
    if slice.starts_with(b"MZ") {
        return Some("native (PE)".to_string());
    }
    if slice.starts_with(b"#!") {
        let first_line = String::from_utf8_lossy(slice)
            .lines()
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        if first_line.contains("node") || first_line.contains("bun") || first_line.contains("deno")
        {
            return Some("js wrapper".to_string());
        }
        return Some("shell wrapper".to_string());
    }
    Some("binary".to_string())
}

enum VersionRun {
    Completed {
        duration_ms: f64,
        version_line: Option<String>,
    },
    TimedOut,
    Failed,
}

struct TempProbeEnv {
    root: PathBuf,
}

impl TempProbeEnv {
    fn create(name: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let safe_name = crate::sanitize_segment(name, "cli");
        let root = std::env::temp_dir().join(format!(
            "morpheus-bench-probe-{safe_name}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&root);
        Self { root }
    }

    fn apply(&self, cmd: &mut Command) {
        if self.root.is_dir() {
            cmd.current_dir(&self.root);
        }
        cmd.env("HOME", &self.root)
            .env("USERPROFILE", &self.root)
            .env("XDG_CACHE_HOME", self.root.join("cache"))
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("CODEX_HOME", self.root.join("codex"))
            .env("CLAUDE_CONFIG_DIR", self.root.join("claude"))
            .env("PI_CODING_AGENT_DIR", self.root.join("pi"));
    }
}

impl Drop for TempProbeEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Time `<program> --version` with blocking `wait()` (zero polling jitter!)
/// guarded by a watchdog thread enforcing `timeout`.
fn run_version_timed(
    program: &Path,
    timeout: Duration,
    capture_output: bool,
    probe_env: Option<&TempProbeEnv>,
) -> VersionRun {
    let started = Instant::now();
    let mut cmd = Command::new(program);
    cmd.arg("--version").stdin(Stdio::null());
    if let Some(env) = probe_env {
        env.apply(&mut cmd);
    }
    if capture_output {
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(_) => return VersionRun::Failed,
    };

    let pid = child.id();
    let state = Arc::new((Mutex::new((false, false)), Condvar::new()));
    let watchdog_state = Arc::clone(&state);
    let watchdog = std::thread::spawn(move || {
        let (lock, cvar) = &*watchdog_state;
        let Ok(mut guard) = lock.lock() else {
            return;
        };
        let deadline = Instant::now() + timeout;
        while !guard.0 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let Ok((g, wait_res)) = cvar.wait_timeout(guard, remaining) else {
                return;
            };
            guard = g;
            if wait_res.timed_out() {
                break;
            }
        }
        if !guard.0 {
            guard.1 = true;
            drop(guard);
            kill_pid_best_effort(pid);
        }
    });

    let (ok, version_line) = if capture_output {
        match child.wait_with_output() {
            Ok(out) => {
                let text = if !out.stdout.is_empty() {
                    String::from_utf8_lossy(&out.stdout).into_owned()
                } else {
                    String::from_utf8_lossy(&out.stderr).into_owned()
                };
                let line = text
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .map(|l| truncate_chars(l, 48));
                (true, line)
            }
            Err(_) => (false, None),
        }
    } else {
        match child.wait() {
            Ok(_) => (true, None),
            Err(_) => (false, None),
        }
    };

    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;

    let timed_out = {
        let (lock, cvar) = &*state;
        if let Ok(mut guard) = lock.lock() {
            guard.0 = true;
            let did_timeout = guard.1;
            cvar.notify_all();
            did_timeout
        } else {
            false
        }
    };
    let _ = watchdog.join();

    if timed_out {
        VersionRun::TimedOut
    } else if !ok {
        VersionRun::Failed
    } else {
        VersionRun::Completed {
            duration_ms: elapsed_ms,
            version_line,
        }
    }
}

fn kill_pid_best_effort(pid: u32) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-9", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn compute_timing_stats(samples: &[f64]) -> Option<TimingStats> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    let median_ms = if n % 2 == 1 {
        sorted[n / 2]
    } else {
        round2((sorted[n / 2 - 1] + sorted[n / 2]) / 2.0)
    };
    let p95_idx = ((0.95 * n as f64).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1);
    let p95_ms = sorted[p95_idx];
    let min_ms = sorted[0];
    let max_ms = sorted[n - 1];
    Some(TimingStats {
        runs: n,
        median_ms: round2(median_ms),
        p95_ms: round2(p95_ms),
        min_ms: round2(min_ms),
        max_ms: round2(max_ms),
        samples_ms: samples.to_vec(),
    })
}

fn serialize_tool_definition(tool: &ToolDefinition) -> Vec<u8> {
    let doc = json!({
        "name": tool.name,
        "description": tool.description,
        "parameters": tool.parameters,
    });
    serde_json::to_vec(&doc).unwrap_or_default()
}

fn benchmark_mcp_schema_overhead(absorb: &AbsorbReport) -> McpSchemaBench {
    let lazy_meta_tools = [mcp_search_tools_tool(), mcp_call_tool()];
    let lazy_tools_bytes: usize = lazy_meta_tools
        .iter()
        .map(|t| serialize_tool_definition(t).len())
        .sum();

    let use_local = absorb.mcp.tools_cached > LAZY_MCP_TOOL_THRESHOLD;
    let (source, server_tools, uncached_names): (&str, CachedServerTools, Vec<String>) =
        if use_local {
            (
                "local_mcp_cache",
                absorb.cached_mcp_tools.clone(),
                absorb.uncached_mcp_servers.clone(),
            )
        } else {
            (
                "reference_40_tool_fixture",
                reference_mcp_fixture(),
                Vec::new(),
            )
        };

    // Exact eager payload: every tool serialized as an exposed `mcp__<server>__<tool>` definition.
    let mut eager_docs = Vec::new();
    let mut total_tools = 0usize;
    let mut inventory_lines = Vec::new();

    for (server_name, tools) in &server_tools {
        let count = tools.len();
        total_tools += count;
        let noun = if count == 1 { "tool" } else { "tools" };
        inventory_lines.push(format!("- {server_name} ({count} {noun})"));
        for tool in tools {
            eager_docs.push(json!({
                "name": format!("mcp__{server_name}__{}", tool.name),
                "description": tool.description,
                "parameters": tool.input_schema,
            }));
        }
    }
    for name in &uncached_names {
        inventory_lines.push(format!("- {name} (lazy)"));
    }

    let eager_bytes = serde_json::to_vec(&eager_docs)
        .map(|v| v.len())
        .unwrap_or(0);

    // Exact Morpheus lazy payload: `<mcp_servers>` prompt inventory + `mcp_search_tools` + `mcp_call`.
    let mut inventory = String::from(
        "<mcp_servers>\nMCP tools are loaded lazily. Use `mcp_search_tools` to find tools and inspect schemas, then `mcp_call` to invoke them.\n",
    );
    for line in &inventory_lines {
        inventory.push_str(line);
        inventory.push('\n');
    }
    inventory.push_str("</mcp_servers>");
    let lazy_bytes = inventory.len() + lazy_tools_bytes;

    let eager_est_tokens = est_tokens(eager_bytes);
    let lazy_est_tokens = est_tokens(lazy_bytes);
    let saved_bytes = eager_bytes.saturating_sub(lazy_bytes);
    let saved_est_tokens = eager_est_tokens.saturating_sub(lazy_est_tokens);
    let saved_pct = if eager_bytes > 0 {
        round2((saved_bytes as f64 / eager_bytes as f64) * 100.0)
    } else {
        0.0
    };

    McpSchemaBench {
        source: source.to_string(),
        mode: if total_tools > LAZY_MCP_TOOL_THRESHOLD {
            "lazy".to_string()
        } else {
            "direct".to_string()
        },
        servers_measured: server_tools.len() + uncached_names.len(),
        tools_measured: total_tools,
        local_servers_enabled: absorb.mcp.servers_enabled,
        local_tools_cached: absorb.mcp.tools_cached,
        lazy_threshold: LAZY_MCP_TOOL_THRESHOLD,
        eager_bytes,
        eager_est_tokens,
        lazy_bytes,
        lazy_est_tokens,
        saved_bytes,
        saved_est_tokens,
        saved_pct,
    }
}

/// Deterministic, realistic 4-server / 40-tool MCP schema fixture used only
/// when the local machine has `<= 12` cached MCP tools (clearly labeled in
/// both human and JSON output).
fn reference_mcp_fixture() -> Vec<(String, Vec<McpToolInfo>)> {
    let servers = [
        (
            "github",
            [
                "list_issues",
                "get_issue",
                "create_issue",
                "comment_issue",
                "list_pull_requests",
                "get_pull_request",
                "get_pull_request_diff",
                "create_review",
                "search_code",
                "get_file_contents",
            ],
        ),
        (
            "filesystem",
            [
                "read_text_file",
                "write_text_file",
                "edit_file",
                "list_directory",
                "directory_tree",
                "search_files",
                "get_file_info",
                "move_file",
                "create_directory",
                "read_multiple_files",
            ],
        ),
        (
            "postgres",
            [
                "query_readonly",
                "list_schemas",
                "list_tables",
                "describe_table",
                "explain_query",
                "list_indexes",
                "table_stats",
                "active_connections",
                "slow_queries",
                "database_size",
            ],
        ),
        (
            "browser",
            [
                "navigate",
                "snapshot_dom",
                "click_element",
                "type_text",
                "wait_for_selector",
                "take_screenshot",
                "list_console_logs",
                "list_network_requests",
                "evaluate_js",
                "close_tab",
            ],
        ),
    ];

    servers
        .into_iter()
        .map(|(server, tools)| {
            let list = tools
                .into_iter()
                .map(|tool_name| McpToolInfo {
                    name: tool_name.to_string(),
                    description: format!(
                        "Execute `{tool_name}` against the `{server}` MCP server with validated arguments and bounded output."
                    ),
                    input_schema: json!({
                        "type": "object",
                        "properties": {
                            "target": {
                                "type": "string",
                                "description": format!("Primary identifier, path, URL, or query for {server}.{tool_name}.")
                            },
                            "filter": {
                                "type": "string",
                                "description": "Optional filter expression or glob narrowing the returned records."
                            },
                            "limit": {
                                "type": "integer",
                                "description": "Maximum number of items to return (default 25, max 200)."
                            },
                            "cursor": {
                                "type": "string",
                                "description": "Opaque pagination cursor returned by a previous call."
                            },
                            "include_metadata": {
                                "type": "boolean",
                                "description": "Include timestamps, provenance, and schema annotations."
                            }
                        },
                        "required": ["target"],
                        "additionalProperties": false
                    }),
                    read_only: true,
                    had_non_re2_schema: false,
                })
                .collect();
            (server.to_string(), list)
        })
        .collect()
}

fn benchmark_handoff_packet() -> Result<HandoffBench, CliError> {
    let intent = "Refactor the authentication middleware to enforce strict token expiry checks, \
                  preserve backwards compatibility for existing session cookies, and keep all \
                  workspace tests and clippy checks green without adding external dependencies.";
    let handles: Vec<String> = (0..8).map(|i| format!("sha256:{i:064x}")).collect();
    let messages: Vec<HandoffMessage> = (0..6)
        .flat_map(|i| {
            [
                HandoffMessage::new(
                    "user",
                    format!(
                        "Turn {i}: Inspect src/auth/middleware.rs and update expiry handling for edge case #{i} while keeping latency under 2 ms."
                    ),
                ),
                HandoffMessage::new(
                    "assistant",
                    format!(
                        "Updated src/auth/middleware.rs lines {}-{} and verified unit tests pass (receipt sha256:{i:064x}).",
                        40 + i * 12,
                        52 + i * 12
                    ),
                ),
            ]
        })
        .collect();

    let mut samples_us = Vec::with_capacity(HANDOFF_BENCH_ITERATIONS);
    let mut packet_bytes = 0usize;
    let mut prompt_block_bytes = 0usize;

    for _ in 0..HANDOFF_BENCH_ITERATIONS {
        let t0 = Instant::now();
        let mut packet = HandoffPacket::new(
            intent,
            handles.clone(),
            MarkState::Marked,
            "claude",
            "codex",
        )
        .with_conversation(messages.clone());
        packet.set_packet_receipt(
            "sha256:abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
        );
        let serialized = packet.to_json()?;
        let parsed = HandoffPacket::from_json(&serialized)?;
        parsed.verify()?;
        let rendered = parsed.render_prompt_block(None);
        let elapsed_us = t0.elapsed().as_secs_f64() * 1_000_000.0;
        packet_bytes = std::hint::black_box(serialized.len());
        prompt_block_bytes = std::hint::black_box(rendered.len());
        samples_us.push(elapsed_us);
    }

    samples_us.sort_by(|a, b| a.total_cmp(b));
    let n = samples_us.len();
    let median_us = if n % 2 == 1 {
        samples_us[n / 2]
    } else {
        (samples_us[n / 2 - 1] + samples_us[n / 2]) / 2.0
    };
    let p95_idx = ((0.95 * n as f64).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1);
    let p95_us = samples_us[p95_idx];

    Ok(HandoffBench {
        iterations: HANDOFF_BENCH_ITERATIONS,
        messages: messages.len(),
        handles: handles.len(),
        packet_bytes,
        prompt_block_bytes,
        median_us: round2(median_us),
        p95_us: round2(p95_us),
        median_ms: round3(median_us / 1000.0),
        p95_ms: round3(p95_us / 1000.0),
    })
}

// ---------------------------------------------------------------------------
// Benchmark rendering (ANSI terminal & Markdown)
// ---------------------------------------------------------------------------

fn render_bench_terminal(theme: &Theme, report: &BenchReport) -> String {
    let mut out = String::new();

    out.push_str(&format!(
        "{} {}\n",
        theme.bold(theme.teal("MORPHEUS BENCH")),
        theme.dim(format!(
            "v{} · {}/{} · {} runs · 3s timeout",
            report.morpheus_version, report.os, report.arch, report.runs
        ))
    ));
    out.push('\n');

    // Section 1: Core Morpheus metrics
    out.push_str(&theme.section("Core Overhead"));
    out.push('\n');

    let build_note = if cfg!(debug_assertions) {
        ", debug build"
    } else {
        ""
    };
    let bin_text = match (report.morpheus.binary_mib, report.morpheus.binary_bytes) {
        (Some(mib), Some(bytes)) => format!("{mib:.2} MiB ({} B{build_note})", format_u64(bytes)),
        _ => "n/a".to_string(),
    };
    let cold_text = match &report.morpheus.timing {
        Some(t) => format!(
            "{:.1} ms median · {:.1} ms p95 (min {:.1} ms)",
            t.median_ms, t.p95_ms, t.min_ms
        ),
        None => "n/a".to_string(),
    };
    let rule_noun = if report.absorption.rules_active == 1 {
        "rule"
    } else {
        "rules"
    };
    let absorb_text = format!(
        "{:.1} ms ({} harnesses, {} {rule_noun}, {} skills, {} MCP, {}{} sessions)",
        report.absorption.absorption_ms,
        report.absorption.harnesses_detected,
        report.absorption.rules_active,
        format_usize(report.absorption.skills_total),
        report.absorption.mcp_servers,
        format_usize(report.absorption.sessions_total),
        if report.absorption.sessions_truncated {
            "+"
        } else {
            ""
        }
    );
    let mcp_source_note = if report.mcp_schema.source == "local_mcp_cache" {
        format!("{} local tools", report.mcp_schema.tools_measured)
    } else {
        format!(
            "{}-tool ref fixture ({} local cached)",
            report.mcp_schema.tools_measured, report.mcp_schema.local_tools_cached
        )
    };
    let mcp_text = format!(
        "{} -> {} B ({} -> {} est tok, {:.1}% saved) [{}]",
        format_usize(report.mcp_schema.eager_bytes),
        format_usize(report.mcp_schema.lazy_bytes),
        format_usize(report.mcp_schema.eager_est_tokens),
        format_usize(report.mcp_schema.lazy_est_tokens),
        report.mcp_schema.saved_pct,
        mcp_source_note
    );
    let handoff_text = format!(
        "{:.0} us median ({:.3} ms) · {:.0} us p95 ({} B packet, {} msgs)",
        report.handoff.median_us,
        report.handoff.median_ms,
        report.handoff.p95_us,
        format_usize(report.handoff.packet_bytes),
        report.handoff.messages
    );

    let core_rows = vec![
        vec![
            Cell::dim("Binary footprint"),
            Cell::toned(bin_text, Tone::Chrome),
        ],
        vec![
            Cell::dim("Cold start (--version)"),
            Cell::toned(cold_text, Tone::Verified),
        ],
        vec![
            Cell::dim("Machine absorption"),
            Cell::toned(absorb_text, Tone::Verified),
        ],
        vec![
            Cell::dim("MCP schema overhead"),
            Cell::toned(mcp_text, Tone::Verified),
        ],
        vec![
            Cell::dim("Handoff seal+verify"),
            Cell::toned(handoff_text, Tone::Verified),
        ],
    ];
    out.push_str(&theme::render_table(
        theme,
        &["Metric", "Measured"],
        &core_rows,
    ));
    out.push_str("\n\n");

    // Section 2: Cold-start comparison against installed CLIs
    out.push_str(&theme.section(&format!(
        "Cold-Start Comparison (--version, {} runs)",
        report.runs
    )));
    out.push('\n');

    let mut cmp_rows = Vec::new();
    cmp_rows.push(cli_bench_table_row(&report.morpheus));
    let mut missing = Vec::new();
    for row in &report.comparisons {
        if row.installed {
            cmp_rows.push(cli_bench_table_row(row));
        } else {
            missing.push(row.name.as_str());
        }
    }
    out.push_str(&theme::render_table(
        theme,
        &["CLI", "Median", "p95", "Relative", "Target / Size"],
        &cmp_rows,
    ));

    if !missing.is_empty() {
        out.push_str(&format!(
            "\n\n{}",
            theme.dim(format!("Skipped (not on PATH): {}", missing.join(", ")))
        ));
    }
    out.push_str(&format!(
        "\n\n{}",
        theme.dim("Share: `morpheus bench --markdown` · CI JSON: `morpheus bench --json`")
    ));
    out
}

fn cli_bench_table_row(row: &CliBenchRow) -> Vec<Cell> {
    let name_tone = if row.builtin {
        Tone::Chrome
    } else {
        Tone::Plain
    };
    let (med, p95, rel, time_tone) = if row.timed_out {
        (
            "timeout (>3s)".to_string(),
            "timeout".to_string(),
            "stalled".to_string(),
            Tone::Refused,
        )
    } else if let Some(t) = &row.timing {
        let rel_str = match row.relative_vs_morpheus {
            Some(_) if row.builtin => "1.0x (base)".to_string(),
            Some(r) if r >= 1.05 => format!("{r:.1}x slower"),
            Some(r) if r <= 0.95 => format!("{:.1}x faster", 1.0 / r.max(0.01)),
            Some(r) => format!("{r:.2}x"),
            None => "n/a".to_string(),
        };
        let tone = if row.builtin {
            Tone::Verified
        } else if row.relative_vs_morpheus.is_some_and(|r| r >= 5.0) {
            Tone::Pending
        } else {
            Tone::Plain
        };
        (
            format!("{:.1} ms", t.median_ms),
            format!("{:.1} ms", t.p95_ms),
            rel_str,
            tone,
        )
    } else {
        (
            "failed".to_string(),
            "n/a".to_string(),
            "n/a".to_string(),
            Tone::Refused,
        )
    };

    let target_info = match (row.runtime_kind.as_deref(), row.binary_mib) {
        (Some(kind), Some(mib)) if kind.starts_with("native") => format!("{kind} · {mib:.1} MiB"),
        (Some(kind), _) => kind.to_string(),
        (None, Some(mib)) => format!("{mib:.1} MiB"),
        _ => "n/a".to_string(),
    };

    vec![
        Cell::toned(&row.name, name_tone),
        Cell::toned(med, time_tone),
        Cell::dim(p95),
        Cell::toned(rel, time_tone),
        Cell::dim(target_info),
    ]
}

fn render_bench_markdown(report: &BenchReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "### Morpheus Overhead Scoreboard (`v{}`, `{}/{}`, {} runs)\n\n",
        report.morpheus_version, report.os, report.arch, report.runs
    ));

    out.push_str("| Metric | Measured |\n");
    out.push_str("| --- | --- |\n");

    let build_note = if cfg!(debug_assertions) {
        ", debug build"
    } else {
        ""
    };
    let bin = match (report.morpheus.binary_mib, report.morpheus.binary_bytes) {
        (Some(mib), Some(bytes)) => format!("{mib:.2} MiB ({} B{build_note})", format_u64(bytes)),
        _ => "n/a".to_string(),
    };
    out.push_str(&format!("| `morpheus` binary size | {bin} |\n"));

    if let Some(t) = &report.morpheus.timing {
        out.push_str(&format!(
            "| Cold start (`morpheus --version`) | {:.1} ms median ({:.1} ms p95) |\n",
            t.median_ms, t.p95_ms
        ));
    }

    let rule_noun = if report.absorption.rules_active == 1 {
        "rule"
    } else {
        "rules"
    };
    out.push_str(&format!(
        "| Read-only machine absorption (`morpheus absorb`) | {:.1} ms ({} harnesses, {} {rule_noun}, {} skills, {} MCP servers, {}{} sessions) |\n",
        report.absorption.absorption_ms,
        report.absorption.harnesses_detected,
        report.absorption.rules_active,
        format_usize(report.absorption.skills_total),
        report.absorption.mcp_servers,
        format_usize(report.absorption.sessions_total),
        if report.absorption.sessions_truncated { "+" } else { "" }
    ));

    let mcp_label = if report.mcp_schema.source == "local_mcp_cache" {
        format!(
            "{} cached tools across {} servers",
            report.mcp_schema.tools_measured, report.mcp_schema.servers_measured
        )
    } else {
        format!(
            "{}-tool reference fixture ({} local cached)",
            report.mcp_schema.tools_measured, report.mcp_schema.local_tools_cached
        )
    };
    out.push_str(&format!(
        "| MCP tool-schema overhead (eager vs lazy-MCP) | {} B (~{} tok) -> {} B (~{} tok), **{:.1}% saved** ({mcp_label}) |\n",
        format_usize(report.mcp_schema.eager_bytes),
        format_usize(report.mcp_schema.eager_est_tokens),
        format_usize(report.mcp_schema.lazy_bytes),
        format_usize(report.mcp_schema.lazy_est_tokens),
        report.mcp_schema.saved_pct
    ));

    out.push_str(&format!(
        "| Handoff packet seal + JSON + verify ({} msgs, {} B) | {:.0} us median ({:.3} ms) / {:.0} us p95 |\n\n",
        report.handoff.messages,
        format_usize(report.handoff.packet_bytes),
        report.handoff.median_us,
        report.handoff.median_ms,
        report.handoff.p95_us
    ));

    out.push_str("#### Cold-Start Comparison (`--version`)\n\n");
    out.push_str("| CLI | Median (ms) | p95 (ms) | Relative | Runtime / Size |\n");
    out.push_str("| --- | ---: | ---: | ---: | --- |\n");

    let all_rows =
        std::iter::once(&report.morpheus).chain(report.comparisons.iter().filter(|r| r.installed));
    for row in all_rows {
        let (med, p95, rel) = if row.timed_out {
            (
                "timeout".to_string(),
                "timeout".to_string(),
                "stalled".to_string(),
            )
        } else if let Some(t) = &row.timing {
            let rel_str = match row.relative_vs_morpheus {
                Some(_) if row.builtin => "1.0x".to_string(),
                Some(r) => format!("{r:.1}x"),
                None => "n/a".to_string(),
            };
            (
                format!("{:.1}", t.median_ms),
                format!("{:.1}", t.p95_ms),
                rel_str,
            )
        } else {
            ("failed".to_string(), "n/a".to_string(), "n/a".to_string())
        };
        let target = match (row.runtime_kind.as_deref(), row.binary_mib) {
            (Some(kind), Some(mib)) if kind.starts_with("native") => {
                format!("{kind}, {mib:.1} MiB")
            }
            (Some(kind), _) => kind.to_string(),
            (None, Some(mib)) => format!("{mib:.1} MiB"),
            _ => "n/a".to_string(),
        };
        let name = if row.builtin {
            format!("**`{}`**", row.name)
        } else {
            format!("`{}`", row.name)
        };
        out.push_str(&format!("| {name} | {med} | {p95} | {rel} | {target} |\n"));
    }

    let missing: Vec<&str> = report
        .comparisons
        .iter()
        .filter(|r| !r.installed)
        .map(|r| r.name.as_str())
        .collect();
    if !missing.is_empty() {
        out.push_str(&format!(
            "\n*Not installed on PATH (skipped): {}*\n",
            missing.join(", ")
        ));
    }
    out.push_str("\n*Reproduce locally with `morpheus bench --markdown` (token estimates use ~4 bytes/token).*\n");
    out
}

// ---------------------------------------------------------------------------
// Formatting & math helpers
// ---------------------------------------------------------------------------

fn est_tokens(bytes: usize) -> usize {
    bytes.div_ceil(4)
}

fn round2(val: f64) -> f64 {
    (val * 100.0).round() / 100.0
}

fn round3(val: f64) -> f64 {
    (val * 1000.0).round() / 1000.0
}

fn format_usize(value: usize) -> String {
    format_u64(value as u64)
}

fn format_u64(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (digits.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

fn wrap_words(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let word_len = word.chars().count();
        let cur_len = current.chars().count();
        if current.is_empty() {
            if word_len <= width {
                current.push_str(word);
            } else {
                for chunk in split_long_word(word, width) {
                    lines.push(chunk);
                }
            }
        } else if cur_len + 1 + word_len <= width {
            current.push(' ');
            current.push_str(word);
        } else {
            lines.push(std::mem::take(&mut current));
            if word_len <= width {
                current.push_str(word);
            } else {
                for chunk in split_long_word(word, width) {
                    lines.push(chunk);
                }
            }
        }
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

fn split_long_word(word: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut chunk = String::new();
    for ch in word.chars() {
        if chunk.chars().count() >= width {
            out.push(std::mem::take(&mut chunk));
        }
        chunk.push(ch);
    }
    if !chunk.is_empty() {
        out.push(chunk);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_stats_computes_median_and_p95() {
        let stats = compute_timing_stats(&[10.0, 2.0, 4.0, 8.0, 6.0]).expect("stats");
        assert_eq!(stats.runs, 5);
        assert_eq!(stats.min_ms, 2.0);
        assert_eq!(stats.median_ms, 6.0);
        assert_eq!(stats.p95_ms, 10.0);
        assert_eq!(stats.max_ms, 10.0);

        let even = compute_timing_stats(&[10.0, 2.0, 4.0, 6.0]).expect("even");
        assert_eq!(even.median_ms, 5.0);
    }

    #[test]
    fn reference_mcp_fixture_demonstrates_real_lazy_savings() {
        let report = AbsorbReport {
            workspace: ".".into(),
            workspace_trusted: false,
            read_only: true,
            configs_modified: 0,
            absorption_ms: 1.0,
            harnesses_detected: 1,
            harnesses_checked: 7,
            ready_provider_keys: Vec::new(),
            harnesses: Vec::new(),
            rules: RulesInventory {
                total_active: 0,
                workspace_count: 0,
                global_count: 0,
                workspace_gated_count: 0,
                sources: BTreeMap::new(),
                files: Vec::new(),
            },
            skills: SkillsInventory {
                total: 0,
                compiled_dags: 0,
                sources: BTreeMap::new(),
            },
            mcp: McpInventory {
                servers_total: 0,
                servers_enabled: 0,
                servers_cached: 0,
                servers_uncached: 0,
                tools_cached: 0,
                lazy_threshold: LAZY_MCP_TOOL_THRESHOLD,
                lazy_mode: false,
                sources: BTreeMap::new(),
            },
            sessions: SessionsInventory {
                total: 0,
                truncated: false,
                sources: BTreeMap::new(),
            },
            cached_mcp_tools: Vec::new(),
            uncached_mcp_servers: Vec::new(),
        };

        let mcp = benchmark_mcp_schema_overhead(&report);
        assert_eq!(mcp.source, "reference_40_tool_fixture");
        assert_eq!(mcp.tools_measured, 40);
        assert_eq!(mcp.mode, "lazy");
        assert!(mcp.eager_bytes > mcp.lazy_bytes * 5);
        assert!(
            mcp.saved_pct > 80.0,
            "expected >80% saved, got {}",
            mcp.saved_pct
        );
    }

    #[test]
    fn handoff_benchmark_round_trips_and_verifies() -> Result<(), CliError> {
        let h = benchmark_handoff_packet()?;
        assert_eq!(h.iterations, HANDOFF_BENCH_ITERATIONS);
        assert_eq!(h.messages, 12);
        assert_eq!(h.handles, 8);
        assert!(h.packet_bytes > 500);
        assert!(h.prompt_block_bytes > 500);
        assert!(h.median_us >= 0.0);
        assert!(h.p95_us >= h.median_us);
        Ok(())
    }
}
