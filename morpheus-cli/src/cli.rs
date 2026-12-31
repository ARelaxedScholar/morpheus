//! Command-line surface. Presentation lives in [`crate::theme`]; every actual
//! policy decision is made farther down, by the runtime and core gates.

use clap::{Parser, Subcommand, ValueEnum};
use morpheus_core::{BudgetMeterMode, EdgMode, FreehandMode, ModelTier, ReceiptsMode};
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "morpheus",
    version,
    about = "Fast single-binary terminal control plane for AI coding agents",
    long_about = "Run and hotswap Claude Code, Codex, Antigravity (AGY), OpenCode, Pi, \
                  and local or API models from one fast Rust terminal interface, with \
                  non-invasive git /undo checkpoints, shared skills and MCP tools, and \
                  deterministic verification.",
    arg_required_else_help = false
)]
pub struct Cli {
    /// Workspace root.
    #[arg(long, global = true, default_value = ".", value_name = "PATH")]
    pub dir: PathBuf,

    /// Ledger tab to read and append. Defaults to a workspace-scoped session
    /// name, so opening Morpheus in a new directory starts a new session.
    #[arg(long, global = true, value_name = "NAME")]
    pub tab: Option<String>,

    /// Emit machine-readable JSON on every subcommand.
    #[arg(long, global = true)]
    pub json: bool,

    /// Disable ANSI styling (also honours NO_COLOR and non-TTY output).
    #[arg(long, global = true)]
    pub no_color: bool,

    /// TUI color theme name (morpheus, tokyo-night, catppuccin-mocha, gruvbox, nord, transparent, or custom TOML).
    #[arg(long, global = true, value_name = "NAME")]
    pub theme: Option<String>,

    /// Tool-authority posture handed to every harness: reject (read-only),
    /// ask (surface approvals), or allow (pre-approve; YOLO).
    #[arg(long, global = true, value_name = "POSTURE")]
    pub permission: Option<PermissionArg>,

    /// Shorthand for `--permission allow`: auto-approve tools and orchestrator
    /// plans (agent ask-questions still surface).
    #[arg(long, global = true, conflicts_with = "permission")]
    pub yolo: bool,

    /// OS-level bash sandbox posture for the built-in loop (`off`, `auto`, or `strict`).
    #[arg(long, global = true, value_name = "off|auto|strict")]
    pub sandbox: Option<SandboxArg>,

    /// Enable LINE#HASH| anchors on built-in `read` and `search` (also honours MORPHEUS_HASHLINES=1|true).
    #[arg(long, global = true)]
    pub hashlines: bool,

    /// Enable opt-in lazy post-edit stdio LSP diagnostics on built-in `write`/`edit` (also honours MORPHEUS_LSP=1|true).
    #[arg(long, global = true)]
    pub lsp: bool,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SandboxArg {
    /// Disable OS-level bash sandboxing.
    Off,
    /// Sandbox `bash` when an OS backend (`bwrap` / `sandbox-exec`) is available.
    Auto,
    /// Require an OS sandbox backend; fail closed if unavailable.
    Strict,
}

impl From<SandboxArg> for morpheus_runtime::SandboxMode {
    fn from(value: SandboxArg) -> Self {
        match value {
            SandboxArg::Off => Self::Off,
            SandboxArg::Auto => Self::Auto,
            SandboxArg::Strict => Self::Strict,
        }
    }
}

/// Resolve the active process-level `--sandbox` flag (falling back to
/// `MORPHEUS_SANDBOX` when the flag was omitted).
pub fn effective_sandbox_mode() -> morpheus_runtime::SandboxMode {
    if let Ok(cli) = Cli::try_parse() {
        if let Some(arg) = cli.sandbox {
            return arg.into();
        }
    }
    std::env::var("MORPHEUS_SANDBOX")
        .ok()
        .and_then(|raw| raw.parse::<morpheus_runtime::SandboxMode>().ok())
        .unwrap_or(morpheus_runtime::SandboxMode::Off)
}

pub(crate) fn effective_hashlines_enabled_with(cli_flag: bool, env_val: Option<&str>) -> bool {
    if cli_flag {
        return true;
    }
    env_val.is_some_and(|raw| {
        let trimmed = raw.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    })
}

/// Resolve whether built-in `read`/`search` default to `LINE#HASH|` anchors:
/// true when `--hashlines` is passed or `MORPHEUS_HASHLINES=1|true`.
pub fn effective_hashlines_enabled(cli_flag: bool) -> bool {
    let env_val = std::env::var("MORPHEUS_HASHLINES").ok();
    effective_hashlines_enabled_with(cli_flag, env_val.as_deref())
}

pub(crate) fn effective_lsp_enabled_with(cli_flag: bool, env_val: Option<&str>) -> bool {
    if cli_flag {
        return true;
    }
    env_val.is_some_and(|raw| {
        let trimmed = raw.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    })
}

/// Resolve whether opt-in lazy post-edit stdio LSP diagnostics are enabled:
/// true when `--lsp` is passed or `MORPHEUS_LSP=1|true` (default `false`).
pub fn effective_lsp_enabled(cli_flag: bool) -> bool {
    let env_val = std::env::var("MORPHEUS_LSP").ok();
    effective_lsp_enabled_with(cli_flag, env_val.as_deref())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum PermissionArg {
    /// Read-only / no-approval work only.
    Reject,
    /// Surface approvals where the harness supports them; fail closed otherwise.
    Ask,
    /// Pre-approve everything the harness exposes.
    Allow,
}

impl From<PermissionArg> for morpheus_runtime::PermissionPosture {
    fn from(value: PermissionArg) -> Self {
        match value {
            PermissionArg::Reject => Self::Reject,
            PermissionArg::Ask => Self::Ask,
            PermissionArg::Allow => Self::Allow,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Initialize workspace profiles (.morpheus/profiles/) and local session store.
    Init,

    /// Show workspace status, installed harnesses, profiles, and verification state.
    Status,

    /// Inspect role profiles.
    Profiles {
        #[command(subcommand)]
        action: Option<ProfilesCmd>,
    },

    /// Inspect discovered harness models and add built-in BYOK models.
    Models {
        #[command(subcommand)]
        action: Option<ModelsCmd>,
    },

    /// Discover, inspect, and manage MCP servers from every harness.
    Mcp {
        #[command(subcommand)]
        action: Option<McpCmd>,
    },

    /// Manage the local provider-key store (0600 secrets.toml).
    Secrets {
        #[command(subcommand)]
        action: SecretsCmd,
    },

    /// Trust or untrust this workspace's repo-scoped plugins, harnesses, and profiles.
    Trust {
        /// Workspace to trust (defaults to --dir).
        #[arg(value_name = "PATH")]
        path: Option<PathBuf>,
        /// Forget the workspace instead of trusting it.
        #[arg(long)]
        revoke: bool,
        /// List trusted workspaces.
        #[arg(long)]
        list: bool,
    },

    /// Run a one-shot prompt (or dry-run preview) through any harness or model.
    Run(RunArgs),

    /// Collect a bounded diff and run a read-only ranked P0-P3 review (or `--dry-run` / `--groups`).
    Review(ReviewArgs),

    /// Inspect and resume durable orchestrator plan runs.
    Plan {
        /// Execute concurrent writer waves in isolated git worktrees (Stage 2).
        #[arg(long = "parallel-writers", global = true)]
        parallel_writers: bool,
        #[command(subcommand)]
        action: Option<PlanCmd>,
    },

    /// List, inspect, and resume durable runs (`--json` for agents).
    Runs {
        /// Execute concurrent writer waves in isolated git worktrees (Stage 2).
        #[arg(long = "parallel-writers", global = true)]
        parallel_writers: bool,
        #[command(subcommand)]
        action: Option<RunsCmd>,
    },

    /// Inspect, follow, and steer delegated workers in this profile.
    Agents {
        #[command(subcommand)]
        action: Option<AgentsCmd>,
    },

    /// List, inspect, and retry plan tasks (`--json` for agents).
    Tasks {
        #[command(subcommand)]
        action: Option<TasksCmd>,
    },

    /// List and inspect stored artifacts: receipt handles, Marks, and step outputs.
    Artifacts {
        #[command(subcommand)]
        action: Option<ArtifactsCmd>,
    },

    /// Build and seal a mid-thread context handoff for switching harnesses.
    Swap(SwapArgs),

    /// Run a deterministic check and record a signed verification receipt.
    Verify {
        #[command(subcommand)]
        action: VerifyCmd,
    },

    /// Save a reusable lesson (`learn <text>`) or promote a verified check (`--mark`).
    Learn(LearnArgs),

    /// Forget a saved lesson by slug or summary text.
    Unlearn(UnlearnArgs),

    /// Inspect, query, consolidate, migrate, compact, export, and import v2 memory.
    Memory {
        #[command(subcommand)]
        action: Option<MemoryCmd>,
    },

    /// Inspect the tamper-evident session audit log.
    Ledger {
        #[command(subcommand)]
        action: Option<LedgerCmd>,
    },

    /// Manage Mark-promoted cards and the disposable FTS5 index.
    #[command(hide = true)]
    Cards {
        #[command(subcommand)]
        action: Option<CardsCmd>,
    },

    /// Inspect elided receipt blobs by SHA-256 handle.
    #[command(hide = true)]
    Handles {
        #[command(subcommand)]
        action: Option<HandlesCmd>,
    },

    /// Search and inspect resumable conversations (`--json` for agents).
    Sessions {
        #[command(subcommand)]
        action: Option<SessionsCmd>,
    },

    /// List, install, remove, and execute skills (`--json` for agents).
    #[command(visible_alias = "skill")]
    Skills {
        #[command(subcommand)]
        action: Option<SkillsCmd>,
    },

    /// List, install, and remove zero-MCP plugins (`--json` for agents).
    #[command(visible_alias = "plugin")]
    Plugins {
        #[command(subcommand)]
        action: Option<PluginsCmd>,
    },

    /// List discovered lifecycle hooks across workspace and user configs (`--json` for agents).
    Hooks,

    /// Self-Improvement Memory (SIM) and Continual Recursive Self-Improvement (`--json` for agents).
    Sim {
        /// Override path to `sim.json` (defaults to `<profile_state_dir>/sim/sim.json`).
        #[arg(long = "sim-file", global = true, value_name = "PATH")]
        sim_file: Option<PathBuf>,
        #[command(subcommand)]
        action: Option<SimCmd>,
    },

    /// Shorthand for `morpheus sim evolve`: run a Continual RSI optimization loop.
    Evolve(SimEvolveArgs),

    /// Durable cross-project intent stash queue (`--json` for scripts and agents).
    Stash {
        #[command(subcommand)]
        action: Option<StashCmd>,
    },

    /// Opt-in local/Tailscale HTTP+SSE phone bridge with the 4D Pentachoron PWA.
    #[command(hide = true)]
    Remote(RemoteArgs),

    /// Inspect typed adapter and harness capabilities (`--json` for agents).
    Capabilities {
        /// Restrict output to one harness (canonical name or alias).
        #[arg(long, value_name = "NAME")]
        harness: Option<String>,
    },

    /// Build a lazy, ranked Repo Atlas (symbols, PageRank + churn, blast-radius impact).
    #[command(visible_aliases = ["map", "genome"])]
    Atlas(AtlasArgs),

    /// Fast read-only inventory of harnesses, rules, skills, MCP servers, and sessions.
    Absorb,

    /// Interactive guided setup, Day-0 readiness check, and portable dotfiles guide.
    #[command(visible_alias = "setup")]
    Onboard(OnboardArgs),

    /// Generate shell tab-completion scripts (bash, zsh, fish).
    Completions(CompletionsArgs),

    /// Benchmark Morpheus startup, absorption, lazy MCP savings, handoff speed, and installed CLIs.
    Bench(BenchArgs),

    /// Diagnose the workspace, configuration and (with --deep / --auth) live integrations.
    Doctor {
        /// Also probe installed harnesses, provider origins, the full ledger
        /// chain and the full session index. Never makes a model call.
        #[arg(long)]
        deep: bool,
        /// Perform bounded authenticated HTTP `GET /models` probes against
        /// configured built-in providers (network I/O, 0 tokens).
        #[arg(long)]
        auth: bool,
    },

    /// Update the installed binary from a GitHub Release or a local build.
    Update(UpdateArgs),

    /// Interactive terminal control pane.
    Pane {
        /// Initial role (defaults to the first loaded profile).
        #[arg(long, value_name = "ROLE")]
        role: Option<String>,

        /// Initial harness (defaults to the role profile's harness).
        #[arg(long, value_name = "NAME")]
        harness: Option<String>,

        /// Initial BYOK provider for the built-in loop.
        #[arg(long, value_name = "NAME")]
        provider: Option<String>,

        /// Initial provider base URL for the built-in loop.
        #[arg(long = "base-url", value_name = "URL")]
        base_url: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum SkillsCmd {
    /// List discovered skills across the workspace and installed harnesses.
    List {
        /// Case-insensitive substring filter over name, description, or source.
        #[arg(long, value_name = "TEXT")]
        query: Option<String>,
        /// Show only compiled DAG skills (`skill.dag.json`).
        #[arg(long)]
        compiled: bool,
    },
    /// Execute a compiled DAG skill deterministically in-process.
    Run {
        /// Skill name as reported by `morpheus skills list`.
        name: String,
        /// Input arguments passed as `KEY=VALUE` (repeatable).
        #[arg(long = "arg", value_name = "KEY=VALUE")]
        args: Vec<String>,
        /// Per-step timeout override in milliseconds (`0` means unbounded).
        #[arg(long = "timeout-ms", default_value_t = 0)]
        timeout_ms: u64,
    },
    /// Mine repeated command workflows from session transcripts into compiled DAG skills.
    Mine {
        /// Minimum repeated occurrences required to propose a workflow.
        #[arg(long = "min-count", default_value_t = 2)]
        min_count: usize,
        /// Write the top mined workflow to `.agents/skills/<NAME>/skill.dag.json`.
        #[arg(long, value_name = "NAME")]
        write: Option<String>,
    },
    /// Install a skill from a local path, `owner/repo` GitHub slug, or git URL.
    Install {
        /// Local directory / `SKILL.md` path, `owner/repo`, or `https://...` git URL.
        source: String,
        /// Override the installed skill directory name.
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Install into `<workspace>/.agents/skills/` instead of `~/.agents/skills/`.
        #[arg(long)]
        local: bool,
    },
    /// Remove an installed skill by name.
    Remove {
        /// Installed skill directory name.
        name: String,
        /// Remove from `<workspace>/.agents/skills/` instead of `~/.agents/skills/`.
        #[arg(long)]
        local: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum PluginsCmd {
    /// List discovered plugins from the workspace and user config.
    List,
    /// Install and validate TOML plugin manifest(s) from a local path, `owner/repo`, or git URL.
    Install {
        /// Local `.toml` / directory path, `owner/repo`, or `https://...` git URL.
        source: String,
        /// Install into `<workspace>/.morpheus/plugins/` instead of `~/.config/morpheus/plugins/`.
        #[arg(long)]
        local: bool,
    },
    /// Remove an installed plugin manifest by name.
    Remove {
        /// Plugin manifest name (with or without `.toml`).
        name: String,
        /// Remove from `<workspace>/.morpheus/plugins/` instead of `~/.config/morpheus/plugins/`.
        #[arg(long)]
        local: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum McpCmd {
    /// List every MCP server discovered across harness configs.
    List,
    /// Show one discovered server, its transport, sources, and config file.
    Show {
        #[arg(value_name = "NAME")]
        name: String,
    },
    /// Connect and list live tools (all enabled servers, or one).
    Tools {
        #[arg(value_name = "SERVER")]
        server: Option<String>,
    },
    /// Call one MCP tool and print its rendered result.
    Call {
        #[arg(value_name = "SERVER")]
        server: String,
        #[arg(value_name = "TOOL")]
        tool: String,
        /// JSON object passed as the tool arguments.
        #[arg(long, default_value = "{}", value_name = "JSON")]
        args: String,
    },
    /// Add or replace a server in Morpheus's own config.
    Add(McpAddArgs),
    /// Remove a server from Morpheus's own config.
    Remove {
        #[arg(value_name = "NAME")]
        name: String,
        /// Edit <workspace>/.morpheus/mcp.toml instead of the user config.
        #[arg(long)]
        workspace: bool,
    },
    /// Copy a discovered server into Morpheus's own config.
    Import {
        #[arg(value_name = "NAME")]
        name: String,
        /// Write <workspace>/.morpheus/mcp.toml instead of the user config.
        #[arg(long)]
        workspace: bool,
    },
    /// Enable a server in Morpheus's own config.
    Enable {
        #[arg(value_name = "NAME")]
        name: String,
        #[arg(long)]
        workspace: bool,
    },
    /// Disable a server without deleting its declaration.
    Disable {
        #[arg(value_name = "NAME")]
        name: String,
        #[arg(long)]
        workspace: bool,
    },
}

#[derive(Debug, clap::Args)]
pub struct McpAddArgs {
    /// Server name as it will appear in `/mcp`.
    #[arg(value_name = "NAME")]
    pub name: String,
    /// Remote endpoint. Implies the http transport unless --transport says otherwise.
    #[arg(long, value_name = "URL")]
    pub url: Option<String>,
    /// Explicit transport.
    #[arg(long, value_enum, value_name = "stdio|http|sse")]
    pub transport: Option<McpTransportArg>,
    /// Environment variable for a stdio server (`KEY=VALUE`, repeatable).
    #[arg(long = "env", value_name = "KEY=VALUE")]
    pub env: Vec<String>,
    /// HTTP header for a remote server (`NAME=VALUE`, repeatable).
    #[arg(long = "header", value_name = "NAME=VALUE")]
    pub header: Vec<String>,
    /// Write <workspace>/.morpheus/mcp.toml instead of the user config.
    #[arg(long)]
    pub workspace: bool,
    /// Command and arguments for a stdio server, after `--`.
    #[arg(last = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum SecretsCmd {
    /// List stored key names (values are never shown).
    List,
    /// Read a key from stdin and store it (never from argv).
    Set {
        #[arg(value_name = "ENV")]
        env: String,
    },
    /// Remove a stored key.
    Remove {
        #[arg(value_name = "ENV")]
        env: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum McpTransportArg {
    Stdio,
    Http,
    Sse,
}

impl From<McpTransportArg> for morpheus_runtime::McpTransport {
    fn from(value: McpTransportArg) -> Self {
        match value {
            McpTransportArg::Stdio => Self::Stdio,
            McpTransportArg::Http => Self::Http,
            McpTransportArg::Sse => Self::Sse,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum ProfilesCmd {
    /// List every role profile.
    List,
    /// Show one role profile and its narrowed grant.
    Show {
        #[arg(value_name = "ROLE")]
        role: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum ModelsCmd {
    /// List discovered models and whether each is usable right now.
    List {
        /// Limit the listing to one harness.
        #[arg(long, value_name = "HARNESS")]
        harness: Option<String>,
        /// Ignore the cached live catalog and ask every harness again.
        #[arg(long)]
        fresh: bool,
    },
    /// Add or override a built-in BYOK model in models.toml.
    Add {
        /// Provider preset (openai, anthropic, deepseek, gemini, ollama, lmstudio, vllm, llamacpp, ...).
        #[arg(value_name = "PROVIDER")]
        provider: String,
        /// Provider model id.
        #[arg(value_name = "MODEL")]
        model: String,
        /// Optional display label.
        #[arg(long, value_name = "LABEL")]
        label: Option<String>,
        /// Optional tier: frontier or lower.
        #[arg(long, value_name = "TIER")]
        tier: Option<String>,
        /// OpenAI-compatible endpoint for this model (e.g. http://127.0.0.1:8888/v1).
        #[arg(long = "base-url", value_name = "URL")]
        base_url: Option<String>,
        /// Environment variable holding this model's API key.
        #[arg(long = "api-key-env", value_name = "ENV")]
        api_key_env: Option<String>,
        /// Write to <workspace>/.morpheus/models.toml instead of the home config.
        #[arg(long)]
        workspace: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum TierArg {
    Lower,
    Frontier,
}

impl From<TierArg> for ModelTier {
    fn from(value: TierArg) -> Self {
        match value {
            TierArg::Lower => ModelTier::Lower,
            TierArg::Frontier => ModelTier::Frontier,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum FreehandArg {
    On,
    Off,
}

impl From<FreehandArg> for FreehandMode {
    fn from(value: FreehandArg) -> Self {
        match value {
            FreehandArg::On => FreehandMode::On,
            FreehandArg::Off => FreehandMode::Off,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ReceiptsArg {
    Full,
    Handle,
}

impl From<ReceiptsArg> for ReceiptsMode {
    fn from(value: ReceiptsArg) -> Self {
        match value {
            ReceiptsArg::Full => ReceiptsMode::Full,
            ReceiptsArg::Handle => ReceiptsMode::Handle,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum EdgArg {
    Off,
    /// `gdr-ccs` is the CLI spelling; `gdr_ccs` is the profile/spec spelling.
    #[value(alias = "gdr_ccs")]
    GdrCcs,
}

impl From<EdgArg> for EdgMode {
    fn from(value: EdgArg) -> Self {
        match value {
            EdgArg::Off => EdgMode::Off,
            EdgArg::GdrCcs => EdgMode::GdrCcs,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum BudgetMeterArg {
    Off,
    Visible,
}

impl From<BudgetMeterArg> for BudgetMeterMode {
    fn from(value: BudgetMeterArg) -> Self {
        match value {
            BudgetMeterArg::Off => BudgetMeterMode::Off,
            BudgetMeterArg::Visible => BudgetMeterMode::Visible,
        }
    }
}

#[derive(Debug, clap::Args)]
pub struct RunArgs {
    /// Role profile to narrow from.
    #[arg(long, default_value = "free", value_name = "ROLE")]
    pub role: String,

    /// Override the profile's harness. `morpheus` (alias `builtin`) runs the
    /// built-in loop.
    #[arg(long, value_name = "NAME")]
    pub harness: Option<String>,

    /// Override the BYOK provider for the built-in loop.
    #[arg(long, value_name = "NAME")]
    pub provider: Option<String>,

    /// Override the provider base URL (custom or proxied routes).
    #[arg(long = "base-url", value_name = "URL")]
    pub base_url: Option<String>,

    /// Override the environment variable holding the provider API key.
    #[arg(long = "api-key-env", value_name = "ENV")]
    pub api_key_env: Option<String>,

    /// Override the profile's model.
    #[arg(long, value_name = "NAME")]
    pub model: Option<String>,

    /// Override the resolved model tier.
    #[arg(long, value_name = "TIER")]
    pub tier: Option<TierArg>,

    /// Override the freehand axis.
    #[arg(long, value_name = "on|off")]
    pub freehand: Option<FreehandArg>,

    /// Override the receipts axis.
    #[arg(long, value_name = "full|handle")]
    pub receipts: Option<ReceiptsArg>,

    /// Override the EDG axis.
    #[arg(long, value_name = "off|gdr_ccs")]
    pub edg: Option<EdgArg>,

    /// Override the budget-meter axis.
    #[arg(long, value_name = "off|visible")]
    pub budget_meter: Option<BudgetMeterArg>,

    /// Override per-turn max output tokens for the built-in loop (default 16384).
    #[arg(long = "max-output-tokens", value_name = "TOKENS")]
    pub max_output_tokens: Option<u64>,

    /// Enforce a read-only turn. Supported by the built-in `morpheus` loop and
    /// by `claude`, `codex`, `opencode` and `reasonix`, which run under their
    /// own native read-only mode (`--permission-mode plan`, `--sandbox
    /// read-only`, `--agent plan`, `--permission-mode read-only`). A harness
    /// with no such mode refuses the flag instead of merely being asked not to
    /// write.
    #[arg(long)]
    pub read_only: bool,

    /// Internal delegated-child posture: resolve the role profile's policy
    /// against the target adapter, dropping axes the adapter has no official
    /// enforcement mechanism for and recording the relaxation. Never set this
    /// on a direct operator run.
    #[arg(long, hide = true)]
    pub relax_unenforced_axes: bool,

    /// Internal dispatch metadata, never forwarded to the harness.
    #[arg(long, hide = true)]
    pub session_lineage: Option<String>,

    /// Gate and preview without spawning a harness.
    #[arg(long)]
    pub dry_run: bool,

    /// The prompt to shape or dispatch.
    #[arg(value_name = "PROMPT", required = true, num_args = 1..)]
    pub prompt: Vec<String>,
}

#[derive(Debug, clap::Args)]
pub struct ReviewArgs {
    /// Review target: `uncommitted` (default), `branch [base]`, or `<rev>`.
    #[arg(value_name = "TARGET")]
    pub target: Vec<String>,

    /// Preview the collected diff bundle and atomic commit groups without calling a model.
    #[arg(long)]
    pub dry_run: bool,

    /// Output deterministic dependency-ordered atomic commit groups for the changed files.
    #[arg(long)]
    pub groups: bool,

    /// Override harness for live read-only review execution.
    #[arg(long, value_name = "NAME")]
    pub harness: Option<String>,

    /// Override model for live read-only review execution.
    #[arg(long, value_name = "NAME")]
    pub model: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct UpdateArgs {
    /// Check the latest release against this build without modifying disk.
    #[arg(long)]
    pub check: bool,

    /// Install a specific release tag instead of the latest release.
    #[arg(long, value_name = "TAG")]
    pub version: Option<String>,

    /// Fast incremental dev update: build the workspace with the `local`
    /// profile, then atomically install the result.
    #[arg(long)]
    pub local: bool,

    /// Install to this binary path instead of the resolved install path.
    #[arg(long, value_name = "PATH")]
    pub dest: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum PlanCmd {
    /// List durable plan runs under this profile.
    List,
    /// Show one plan run and its per-step attempts.
    Show {
        #[arg(value_name = "ID")]
        id: String,
    },
    /// Apply one task graph mutation. Use - to read JSON from stdin.
    Mutate {
        #[arg(value_name = "ID")]
        id: String,
        #[arg(value_name = "JSON")]
        mutation: String,
    },
    /// Resume the newest resumable run, or the one named by ID.
    Resume {
        /// Plan run id. Omit to resume the newest resumable run for this workspace.
        #[arg(value_name = "ID")]
        id: Option<String>,
    },
}

#[derive(Debug, clap::Args)]
pub struct SwapArgs {
    /// Harness currently holding the thread.
    #[arg(long, value_name = "HARNESS")]
    pub from: String,

    /// Harness taking over the thread.
    #[arg(long, value_name = "HARNESS")]
    pub to: String,

    /// Verbatim user intent and rules that must survive the swap.
    #[arg(long, value_name = "TEXT")]
    pub intent: String,

    /// Comma-separated memory/artifact handles to carry over.
    #[arg(long, value_name = "h1,h2")]
    pub handles: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum VerifyCmd {
    /// Run in-process Edelweiss verification of a crate against its lockfile.
    Edelweiss {
        #[arg(value_name = "CRATE_DIR")]
        crate_dir: PathBuf,
        #[arg(long, value_name = "LOCKFILE")]
        lock: PathBuf,
        #[arg(long, value_name = "ID")]
        task: String,
        /// Operator description recorded in the ledger. Cards use the
        /// verifier's own generated summary, never this text.
        #[arg(long, value_name = "TEXT")]
        claim: String,
    },

    /// Run a deterministic command verifier. The artifact is hashed into the
    /// Mark, so a passing command needs an artifact to bind to.
    Cmd {
        #[arg(long, value_name = "ID")]
        task: String,
        /// Operator description recorded in the ledger. Cards use the
        /// verifier's own generated summary, never this text.
        #[arg(long, value_name = "TEXT")]
        claim: String,
        /// File whose SHA-256 the Mark binds.
        #[arg(long, value_name = "PATH")]
        artifact: PathBuf,
        /// The command to run, after `--`.
        #[arg(last = true, required = true, num_args = 1.., value_name = "CMD")]
        command: Vec<String>,
    },

    /// Compare an artifact's SHA-256 against an expected value.
    Hash {
        #[arg(long, value_name = "ID")]
        task: String,
        /// Operator description recorded in the ledger. Cards use the
        /// verifier's own generated summary, never this text.
        #[arg(long, value_name = "TEXT")]
        claim: String,
        #[arg(long, value_name = "PATH")]
        artifact: PathBuf,
        #[arg(long, value_name = "SHA256")]
        expected: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum LedgerCmd {
    /// Show the most recent rows.
    Tail {
        #[arg(short = 'n', long = "lines", default_value_t = 20, value_name = "N")]
        lines: usize,
    },
    /// Verify the SHA-256 hash chain.
    Verify,
    /// Ablation accounting and refusals by reason.
    Stats,
}

#[derive(Debug, Subcommand)]
pub enum CardsCmd {
    /// List every card.
    List,
    /// Search the disposable FTS5 index.
    Search {
        #[arg(value_name = "QUERY")]
        query: String,
    },
    /// Rebuild the disposable FTS5 index from cards/*.md.
    Rebuild,
    /// Promote a hand-written card (operator origin). A real Mark must exist.
    Promote(PromoteArgs),
}

#[derive(Debug, clap::Args)]
pub struct UnlearnArgs {
    /// Card slug, or text from exactly one card summary.
    #[arg(value_name = "SLUG|TEXT", conflicts_with = "last")]
    pub reference: Option<String>,
    /// Forget the most recently created card.
    #[arg(long)]
    pub last: bool,
}

#[derive(Debug, clap::Args)]
pub struct LearnArgs {
    /// Text to remember. Stored verbatim as an operator note; no model, no key.
    /// Omit to learn from a Mark instead.
    #[arg(
        value_name = "TEXT",
        conflicts_with_all = ["mark", "model", "provider", "base_url"]
    )]
    pub text: Vec<String>,
    /// Mark to learn from: row hash, task id, artifact hash or path.
    /// Bare `learn` uses the newest Marked row.
    #[arg(long, value_name = "REF")]
    pub mark: Option<String>,
    /// Write the card with a model: `auto` picks the cheapest available
    /// lower-tier model, a bare id pins one. Omit for the deterministic card.
    #[arg(long, value_name = "AUTO|MODEL")]
    pub model: Option<String>,
    /// BYOK provider for the optional model (e.g. `custom` for a local server).
    #[arg(long, value_name = "NAME")]
    pub provider: Option<String>,
    /// Base URL override for the optional model.
    #[arg(long = "base-url", value_name = "URL")]
    pub base_url: Option<String>,
}

#[derive(Debug, clap::Args)]
pub struct PromoteArgs {
    #[arg(long, value_name = "SLUG")]
    pub slug: String,
    #[arg(long, value_name = "SCOPE")]
    pub scope: String,
    /// A Marked ledger row hash (or its task id / artifact hash).
    #[arg(long = "mark-ref", value_name = "REF")]
    pub mark_ref: String,
    #[arg(long, value_name = "TEXT")]
    pub summary: String,
    #[arg(long, value_name = "TEXT")]
    pub body: String,
}

#[derive(Debug, Subcommand)]
pub enum MemoryCmd {
    /// Show memory store version, compatibility mode, workspace ID, and claim/card counts.
    Status,
    /// Hybrid RRF search across cards, bi-temporal claims, and optional sessions.
    Query {
        /// Search query terms.
        #[arg(value_name = "QUERY")]
        query: Vec<String>,
        /// Maximum number of memory hits to return.
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Include superseded and forgotten claims.
        #[arg(long)]
        history: bool,
        /// Bi-temporal point-in-time query (unix_ms, YYYY-MM-DD, or duration like 7d).
        #[arg(long = "as-of", value_name = "TS")]
        as_of: Option<String>,
        /// Restrict hits to items anchored to or mentioning this workspace-relative file.
        #[arg(long, value_name = "PATH")]
        file: Option<String>,
        /// Also search cross-harness session transcripts (`session://`).
        #[arg(long)]
        sessions: bool,
        /// Include workspace-scoped claims from all workspaces.
        #[arg(long = "scope-all")]
        scope_all: bool,
    },
    /// Run off-hot-path Gear-1/Gear-2 consolidation and recompile peer cards.
    Consolidate {
        /// Optional lower-tier distiller model (`auto` or model ID).
        #[arg(long, value_name = "AUTO|ID")]
        model: Option<String>,
        /// BYOK provider override for consolidation.
        #[arg(long, value_name = "NAME")]
        provider: Option<String>,
        /// Base URL override for consolidation.
        #[arg(long = "base-url", value_name = "URL")]
        base_url: Option<String>,
        /// Force deterministic Gear-1 compilation only (no LLM calls).
        #[arg(long = "no-llm")]
        no_llm: bool,
        /// Also run receipt-chained compaction on the claims log.
        #[arg(long)]
        compact: bool,
    },
    /// Migrate the memory store to the current schema version (with receipt snapshot).
    Migrate,
    /// Run receipt-chained compaction on `memory/claims/events.jsonl`.
    Compact,
    /// Export a portable versioned memory bundle JSON.
    Export {
        /// Output file path (writes to stdout if omitted).
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
    },
    /// Import a portable versioned memory bundle JSON (verifying all SHA-256 handles first).
    Import {
        /// Path to the exported bundle JSON.
        #[arg(value_name = "PATH")]
        path: PathBuf,
    },
    /// Show editable operator or workspace peer card (`operator` | `workspace`).
    Peer {
        /// Target peer card: `operator` or `workspace` (defaults to both).
        #[arg(value_name = "operator|workspace")]
        target: Option<String>,
    },
    /// Show every claim and card anchored to a workspace-relative file.
    File {
        /// Workspace-relative file path.
        #[arg(value_name = "PATH")]
        path: String,
        /// Include RepoAtlas 1-hop dependency neighbors.
        #[arg(long)]
        neighbors: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum HandlesCmd {
    /// List stored receipt blobs.
    List,
    /// Retrieve one blob by handle (optionally sliced by line range or substring pattern).
    Get {
        #[arg(value_name = "HANDLE")]
        handle: String,
        /// Optional 1-based inclusive starting line for text receipts.
        #[arg(long = "start-line", value_name = "LINE")]
        start_line: Option<usize>,
        /// Optional 1-based inclusive ending line for text receipts.
        #[arg(long = "end-line", value_name = "LINE")]
        end_line: Option<usize>,
        /// Optional substring filter applied within the selected line range.
        #[arg(long, value_name = "TEXT")]
        pattern: Option<String>,
        /// Maximum matching lines returned when --pattern is set (default 50, clamped 1..=200).
        #[arg(long = "max-matches", value_name = "N")]
        max_matches: Option<usize>,
    },
}

#[derive(Debug, Subcommand)]
pub enum SessionsCmd {
    /// Search primary conversations (pass --include-children to include sub-agents).
    Search {
        /// Optional substring query matched against title, excerpt, and transcript body.
        #[arg(value_name = "QUERY")]
        query: Option<String>,
        /// Include child/sub-agent sessions in results.
        #[arg(long = "include-children", alias = "agents")]
        include_children: bool,
        /// Filter by harness/source prefix (e.g. morpheus, claude, codex, pi, opencode).
        #[arg(long, value_name = "NAME")]
        harness: Option<String>,
        /// Maximum sessions to return.
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Inspect one session's metadata and bounded recent messages.
    Inspect {
        /// Session id, full label (e.g. morpheus/main), or unique prefix.
        #[arg(value_name = "ID")]
        id: String,
        /// Maximum recent messages to include.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Recall past sessions in this repository (or all repos with --all-repos) using FTS5 BM25.
    Recall {
        /// Optional search query; omit to list compact session summaries for this repo.
        #[arg(value_name = "QUERY")]
        query: Option<String>,
        /// Compact one-line-per-hit output for low-token scanning.
        #[arg(long)]
        oneline: bool,
        /// Broaden beyond the current workspace/repository privacy boundary.
        #[arg(long = "all-repos")]
        all_repos: bool,
        /// Filter by harness/source prefix (e.g. morpheus, agy, claude, codex, omp, pi, reasonix, qwen).
        #[arg(long, value_name = "NAME")]
        harness: Option<String>,
        /// Only include sessions updated since a relative duration (7d, 24h, 2w, 30m) or YYYY-MM-DD date.
        #[arg(long, value_name = "DUR_OR_DATE")]
        since: Option<String>,
        /// Include child/sub-agent sessions in results.
        #[arg(long = "include-children", alias = "agents")]
        include_children: bool,
        /// Maximum hits or summaries to return.
        #[arg(long, default_value_t = 8)]
        limit: usize,
    },
    /// Produce a deterministic timeline sketch of one session under a character budget.
    Sketch {
        /// Session id, full label (e.g. morpheus/main), or unique prefix.
        #[arg(value_name = "ID")]
        id: String,
        /// Allow inspecting sessions outside the current repository.
        #[arg(long = "all-repos")]
        all_repos: bool,
        /// Maximum approximate character budget for the sketch.
        #[arg(long = "max-chars", default_value_t = 4000)]
        max_chars: usize,
    },
    /// Scan inside a single session for literal or regex matches with turn drill-down hints.
    Scan {
        /// Session id, full label (e.g. morpheus/main), or unique prefix.
        #[arg(value_name = "ID")]
        id: String,
        /// Literal substring or regular expression (with --regex) to search for.
        #[arg(value_name = "QUERY")]
        query: String,
        /// Treat QUERY as a regular expression.
        #[arg(long)]
        regex: bool,
        /// Allow scanning sessions outside the current repository.
        #[arg(long = "all-repos")]
        all_repos: bool,
        /// Maximum matches to return.
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
    /// Read a bounded 1-based inclusive range of verbatim turns from a single session.
    Get {
        /// Session id, full label (e.g. morpheus/main), or unique prefix.
        #[arg(value_name = "ID")]
        id: String,
        /// 1-based starting turn index.
        #[arg(long, default_value_t = 1)]
        from: usize,
        /// 1-based inclusive ending turn index (defaults to --from).
        #[arg(long)]
        to: Option<usize>,
        /// Include tool call summaries for each turn.
        #[arg(long)]
        tools: bool,
        /// Include model thought/reasoning text for each turn.
        #[arg(long)]
        thought: bool,
        /// Allow reading sessions outside the current repository.
        #[arg(long = "all-repos")]
        all_repos: bool,
        /// Maximum character budget for the returned turns.
        #[arg(long = "max-chars", default_value_t = 12000)]
        max_chars: usize,
    },
}

#[derive(Debug, Subcommand)]
pub enum RunsCmd {
    /// List durable runs under this profile.
    List,
    /// Inspect one durable run and its step attempts.
    Inspect {
        #[arg(value_name = "ID")]
        id: String,
    },
    /// Resume the newest resumable run, or the one named by ID.
    Resume {
        /// Run id. Omit to resume the newest resumable run for this workspace.
        #[arg(value_name = "ID")]
        id: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AgentMessageKindArg {
    Question,
    Finding,
    Correction,
    #[value(name = "artifact_reference", alias = "artifact-reference")]
    ArtifactReference,
    #[value(name = "dependency_notification", alias = "dependency-notification")]
    DependencyNotification,
    #[value(name = "review_request", alias = "review-request")]
    ReviewRequest,
    #[value(name = "assistance_request", alias = "assistance-request")]
    AssistanceRequest,
}

impl From<AgentMessageKindArg> for morpheus_runtime::AgentMessageKind {
    fn from(value: AgentMessageKindArg) -> Self {
        match value {
            AgentMessageKindArg::Question => Self::Question,
            AgentMessageKindArg::Finding => Self::Finding,
            AgentMessageKindArg::Correction => Self::Correction,
            AgentMessageKindArg::ArtifactReference => Self::ArtifactReference,
            AgentMessageKindArg::DependencyNotification => Self::DependencyNotification,
            AgentMessageKindArg::ReviewRequest => Self::ReviewRequest,
            AgentMessageKindArg::AssistanceRequest => Self::AssistanceRequest,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum AgentsCmd {
    /// List delegated workers, including durable plan steps.
    List,
    /// Inspect a worker by the ID from `agents list`.
    Inspect { id: String },
    /// Replay a worker's events and follow until it finishes.
    Watch {
        id: String,
        /// Emit one AgentEvent per line.
        #[arg(long)]
        jsonl: bool,
        /// Stop at the current end of the recording.
        #[arg(long)]
        no_follow: bool,
    },
    /// Queue an instruction for a running built-in worker.
    Steer { id: String, instruction: String },
    /// Send a structured message to an active or pending agent.
    Send {
        /// Recipient agent ID from `agents list`.
        id: String,
        /// Structured message kind.
        #[arg(long, value_name = "KIND")]
        kind: AgentMessageKindArg,
        /// Short summary of the message.
        #[arg(long, value_name = "TEXT")]
        summary: String,
        /// Optional message body (offloaded to a sha256 receipt when over 2048 bytes).
        #[arg(long, value_name = "TEXT")]
        body: Option<String>,
        /// Sender agent ID (defaults to MORPHEUS_AGENT_ID if set, otherwise "operator").
        #[arg(long, value_name = "AGENT_ID")]
        from: Option<String>,
        /// Optional artifact or receipt reference (repeatable).
        #[arg(long = "artifact", value_name = "REF")]
        artifacts: Vec<String>,
        /// Optional message ID this message replies to.
        #[arg(long = "reply-to", value_name = "MSG_ID")]
        reply_to: Option<String>,
    },
    /// List structured messages sent to an agent.
    Messages {
        /// Agent ID from `agents list`.
        id: String,
        /// Show only undelivered messages.
        #[arg(long)]
        unread: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum TasksCmd {
    /// Apply add_step, decompose, add_dependency, report_blocker or request_verification.
    Mutate {
        #[arg(long, value_name = "RUN_ID")]
        run: String,
        /// One JSON object with a "type" field, or - for stdin.
        #[arg(value_name = "JSON")]
        mutation: String,
    },
    /// List tasks across durable runs (or for a single `--run`).
    List {
        /// Restrict listing to one durable run id.
        #[arg(long, value_name = "RUN_ID")]
        run: Option<String>,
    },
    /// Inspect one task's definition, attempts, and completed output.
    Inspect {
        /// Task id (`<step_id>` or `<run_id>:<step_id>`).
        #[arg(value_name = "ID")]
        id: String,
        /// Durable run id when `<step_id>` is not qualified.
        #[arg(long, value_name = "RUN_ID")]
        run: Option<String>,
    },
    /// Reset a task (and its transitive dependents) and resume its run.
    Retry {
        /// Task id (`<step_id>` or `<run_id>:<step_id>`).
        #[arg(value_name = "ID")]
        id: String,
        /// Durable run id when `<step_id>` is not qualified.
        #[arg(long, value_name = "RUN_ID")]
        run: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ArtifactsCmd {
    /// List durable artifacts (receipt handles, verified Marks, step outputs).
    List {
        /// Filter by kind: handle, mark, or step_output.
        #[arg(long, value_name = "KIND")]
        kind: Option<String>,
    },
    /// Inspect one artifact by handle, mark hash, or `<run_id>:<step_id>`.
    Inspect {
        /// Artifact id.
        #[arg(value_name = "ID")]
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum StashCmd {
    /// Enqueue a prompt or intent durably into `stash.db`.
    Add {
        /// Prompt text to stash.
        #[arg(value_name = "PROMPT")]
        prompt: String,
        /// Target repository path (defaults to --dir).
        #[arg(long, value_name = "PATH")]
        repo: Option<PathBuf>,
        /// Target a fresh isolated Git worktree instead of the active session.
        #[arg(long = "new-worktree", value_name = "NAME")]
        new_worktree: Option<String>,
        /// Optional harness override (e.g. codex, claude, morpheus).
        #[arg(long, value_name = "NAME")]
        harness: Option<String>,
        /// Immediately spawn a headless `morpheus run` (in an isolated worktree if requested)
        /// for trusted workspaces instead of waiting for an open pane.
        #[arg(long)]
        spawn: bool,
    },
    /// List stashed items.
    List {
        /// Show items across all repositories instead of only --dir.
        #[arg(long)]
        all: bool,
        /// Include completed, failed, and canceled items.
        #[arg(long = "include-done")]
        include_done: bool,
    },
    /// Drain queued stashes for the current workspace (or --all trusted workspaces).
    Drain {
        /// Drain at most one item and exit.
        #[arg(long)]
        once: bool,
        /// Drain across all trusted workspaces with pending items.
        #[arg(long)]
        all: bool,
    },
    /// Resume a paused/failed item (or all paused items in --dir when omitted).
    Resume {
        #[arg(value_name = "ID")]
        id: Option<String>,
    },
    /// Cancel a queued or paused item.
    Cancel {
        #[arg(value_name = "ID")]
        id: String,
    },
    /// Move a queued item to the front of the stash.
    Promote {
        #[arg(value_name = "ID")]
        id: String,
    },
}

#[derive(Debug, clap::Args)]
pub struct BenchArgs {
    /// Emit a copy-pasteable GitHub/HN/blog Markdown scoreboard table.
    #[arg(long)]
    pub markdown: bool,

    /// Number of cold-start `--version` timing runs per CLI (default 5, clamped 1..=50).
    #[arg(long, default_value_t = 5, value_name = "N")]
    pub runs: usize,
}

#[derive(Debug, clap::Args)]
pub struct RemoteArgs {
    /// Bind address (defaults to 127.0.0.1:7742; loopback-only by default for safety).
    #[arg(long, default_value = "127.0.0.1:7742", value_name = "ADDR")]
    pub bind: String,
    /// Optional port override (default 7742).
    #[arg(long, value_name = "PORT")]
    pub port: Option<u16>,
    /// Bind 0.0.0.0:<port> and advertise the primary LAN IPv4 address for same-Wi-Fi phones.
    #[arg(long, conflicts_with_all = ["tailscale", "tailscale_serve"])]
    pub lan: bool,
    /// Auto-detect Tailscale IPv4 (`tailscale ip -4`) and bind directly to it.
    #[arg(long, conflicts_with_all = ["lan", "tailscale_serve"])]
    pub tailscale: bool,
    /// Bind 127.0.0.1:<port> and expose over HTTPS via `tailscale serve --bg` (full iOS/Android mic support).
    #[arg(long = "tailscale-serve", conflicts_with_all = ["lan", "tailscale"])]
    pub tailscale_serve: bool,
    /// Suppress terminal QR code output.
    #[arg(long = "no-qr")]
    pub no_qr: bool,
    /// Optional explicit bearer token (otherwise a random 192-bit token is generated).
    #[arg(long, value_name = "TOKEN")]
    pub token: Option<String>,
    /// Also drain trusted stash items for closed projects in the background while serving.
    #[arg(long)]
    pub drain: bool,
}

#[derive(Debug, Subcommand)]
pub enum SimCmd {
    /// Show SIM summary, problem count, unresolved predictions, and SHA-256.
    Status,
    /// List problem entries grouped by root-cause hypothesis.
    List {
        /// Filter by domain substring.
        #[arg(long, value_name = "DOMAIN")]
        domain: Option<String>,
        /// Filter by policy model/harness substring.
        #[arg(long, value_name = "POLICY")]
        policy: Option<String>,
        /// Only list entries with unresolved (`missed`) task predictions.
        #[arg(long)]
        unresolved: bool,
    },
    /// Inspect one SIM problem entry (`P1` or root-cause substring) and all attempts.
    Show {
        #[arg(value_name = "ID_OR_QUERY")]
        query: String,
    },
    /// Record or backfill a harness modification attempt into SIM.
    Record(SimRecordArgs),
    /// Render the optimizer-facing SIM prompt block under a transfer condition.
    Render {
        /// Memory condition (`full`, `problem-only`, `harness-transfer`, `cold-start`).
        #[arg(long, default_value = "full", value_name = "CONDITION")]
        condition: String,
    },
    /// Export the current SIM document to a standalone JSON file.
    Export {
        #[arg(value_name = "PATH")]
        path: PathBuf,
    },
    /// Import and deterministically merge (or `--replace`) a SIM JSON file.
    Import {
        #[arg(value_name = "PATH")]
        path: PathBuf,
        /// Replace existing SIM instead of merging entries by root-cause diagnosis.
        #[arg(long)]
        replace: bool,
    },
    /// Clear the active SIM file (saving a lossless `sha256:` backup receipt first).
    Clear,
    /// Run a fuel-bounded Continual Recursive Self-Improvement (`R x K`) loop.
    Evolve(SimEvolveArgs),
}

#[derive(Debug, clap::Args)]
pub struct SimRecordArgs {
    /// Root-cause harness problem diagnosis `c`.
    #[arg(long, value_name = "DIAGNOSIS")]
    pub problem: String,
    /// Concise description of the harness modification `m_j`.
    #[arg(long, value_name = "MODIFICATION")]
    pub what: String,
    /// Optional explicit rationale `rho_j`.
    #[arg(long, value_name = "WHY")]
    pub rationale: Option<String>,
    /// Optional existing problem ID (`P1`, `P2`, ...) to append to.
    #[arg(long = "cited-id", value_name = "ID")]
    pub cited_id: Option<String>,
    /// Modified workspace-relative harness file path (repeatable).
    #[arg(long = "file", value_name = "PATH")]
    pub files: Vec<String>,
    /// Task ID predicted to be fixed before evaluation (repeatable).
    #[arg(long = "predicted", value_name = "TASK_ID")]
    pub predicted: Vec<String>,
    /// Predicted task ID observed fixed after evaluation (repeatable).
    #[arg(long = "fixed", value_name = "TASK_ID")]
    pub fixed: Vec<String>,
    /// Explicit missed task ID when `predicted` was omitted (repeatable).
    #[arg(long = "missed", value_name = "TASK_ID")]
    pub missed: Vec<String>,
    /// Successful evolve-split trials.
    #[arg(long, default_value_t = 0)]
    pub passed: u64,
    /// Total evolve-split trials.
    #[arg(long, default_value_t = 0)]
    pub total: u64,
    /// Domain / setting identifier.
    #[arg(long, default_value = "coding")]
    pub domain: String,
    /// Benchmark identifier.
    #[arg(long)]
    pub benchmark: Option<String>,
    /// Policy model/harness identifier.
    #[arg(long)]
    pub policy: Option<String>,
    /// Optimization stage (`source`, `target`, `interactive`).
    #[arg(long, default_value = "target")]
    pub stage: String,
    /// Round number (defaults to monotonic attempt index).
    #[arg(long)]
    pub round: Option<u64>,
    /// Candidate sample index within the round (1-based).
    #[arg(long, default_value_t = 1)]
    pub sample: u64,
    /// Mark this entry as backfilled rather than selected live in a round.
    #[arg(long)]
    pub backfilled: bool,
    /// Optional file containing unified diff text to store behind a `sha256:` receipt.
    #[arg(long = "diff-file", value_name = "PATH")]
    pub diff_file: Option<PathBuf>,
}

#[derive(Debug, clap::Args)]
pub struct SimEvolveArgs {
    /// Path to the JSON `CrsiSuiteManifest` defining `evolve` / `held_out` tasks.
    #[arg(long, value_name = "PATH")]
    pub suite: PathBuf,
    /// Optional path to `sim.json` (defaults to `<profile_state_dir>/sim/sim.json`).
    #[arg(long = "sim-file", value_name = "PATH")]
    pub sim_file: Option<PathBuf>,
    /// Memory transfer condition (`full`, `problem-only`, `harness-transfer`, `cold-start`).
    #[arg(long, default_value = "full", value_name = "CONDITION")]
    pub condition: String,
    /// Optimization rounds budget `R` (1..=64, paper default 10).
    #[arg(long, default_value_t = 10)]
    pub rounds: u64,
    /// Candidate proposals per round `K` (1..=32, paper default 3).
    #[arg(long, default_value_t = 3)]
    pub candidates: u64,
    /// Task-solving policy label recorded in SIM provenance.
    #[arg(long, default_value = "morpheus")]
    pub policy: String,
    /// Stage label (`source` or `target`).
    #[arg(long, default_value = "target")]
    pub stage: String,
    /// Optional seed harness directory restored before round 1 under `--condition cold-start`.
    #[arg(long = "seed-dir", value_name = "PATH")]
    pub seed_dir: Option<PathBuf>,
    /// Optional policy executable invoked before each task's `verify_argv`.
    #[arg(long = "policy-cmd", value_name = "PROG")]
    pub policy_cmd: Option<String>,
    /// Arguments forwarded to `--policy-cmd` (repeatable).
    #[arg(long = "policy-arg", value_name = "ARG")]
    pub policy_args: Vec<String>,
    /// Built-in BYOK or local LLM provider for Proposer & Selector.
    #[arg(long, value_name = "NAME")]
    pub provider: Option<String>,
    /// Model ID for Proposer & Selector.
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,
    /// Custom base URL for Proposer & Selector provider.
    #[arg(long = "base-url", value_name = "URL")]
    pub base_url: Option<String>,
    /// Optional external executable optimizer (receives JSON propose/select requests on stdin).
    #[arg(long = "optimizer-cmd", value_name = "PROG")]
    pub optimizer_cmd: Option<String>,
    /// Arguments forwarded to `--optimizer-cmd` (repeatable).
    #[arg(long = "optimizer-arg", value_name = "ARG")]
    pub optimizer_args: Vec<String>,
    /// Also record per-round diagnostic held-out scores (traces remain firewalled).
    #[arg(long = "round-curve")]
    pub round_curve: bool,
}

#[derive(Debug, Clone, Default, clap::Args)]
pub struct OnboardArgs {
    /// Print non-interactive Day-0 readiness report instead of launching the TUI wizard.
    #[arg(long)]
    pub check: bool,

    /// Trust this workspace during setup so repo-scoped rules, MCP, hooks, and profiles load.
    #[arg(long)]
    pub trust: bool,

    /// Probe local loopback LLM servers (Ollama, LM Studio, vLLM, llama.cpp).
    #[arg(long = "probe-local")]
    pub probe_local: bool,

    /// Print the multi-machine portable `~/.config/morpheus/` dotfiles inventory & `.gitignore`.
    #[arg(long = "export-dotfiles")]
    pub export_dotfiles: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ShellArg {
    Bash,
    Zsh,
    Fish,
}

#[derive(Debug, Clone, clap::Args)]
pub struct CompletionsArgs {
    /// Target shell (`bash`, `zsh`, or `fish`).
    #[arg(value_name = "SHELL")]
    pub shell: ShellArg,
}

#[derive(Debug, Clone, Default, clap::Args)]
pub struct AtlasArgs {
    /// Show blast-radius / reverse dependency graph for a file path or symbol name.
    #[arg(long, value_name = "TARGET", conflicts_with_all = ["file", "symbol"])]
    pub impact: Option<String>,
    /// Show a single file's symbol outline, imports, and reverse dependents.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["impact", "symbol"])]
    pub file: Option<String>,
    /// Search extracted symbols across the repository.
    #[arg(long, value_name = "QUERY", conflicts_with_all = ["impact", "file"])]
    pub symbol: Option<String>,
    /// Character budget for the ranked overview (default 7200).
    #[arg(long, value_name = "CHARS")]
    pub budget: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_hashlines_enabled_respects_cli_flag_and_env() {
        assert!(!effective_hashlines_enabled_with(false, None));
        assert!(!effective_hashlines_enabled_with(false, Some("")));
        assert!(!effective_hashlines_enabled_with(false, Some("0")));
        assert!(!effective_hashlines_enabled_with(false, Some("false")));
        assert!(effective_hashlines_enabled_with(false, Some("1")));
        assert!(effective_hashlines_enabled_with(false, Some("true")));
        assert!(effective_hashlines_enabled_with(false, Some(" TRUE ")));
        assert!(effective_hashlines_enabled_with(true, None));
        assert!(effective_hashlines_enabled_with(true, Some("0")));
    }

    #[test]
    fn cli_parses_global_hashlines_flag() {
        let cli = Cli::try_parse_from(["morpheus", "--hashlines", "status"]).unwrap();
        assert!(cli.hashlines);
        let default_cli = Cli::try_parse_from(["morpheus", "status"]).unwrap();
        assert!(!default_cli.hashlines);
    }

    #[test]
    fn effective_lsp_enabled_respects_cli_flag_and_env() {
        assert!(!effective_lsp_enabled_with(false, None));
        assert!(!effective_lsp_enabled_with(false, Some("")));
        assert!(!effective_lsp_enabled_with(false, Some("0")));
        assert!(!effective_lsp_enabled_with(false, Some("false")));
        assert!(effective_lsp_enabled_with(false, Some("1")));
        assert!(effective_lsp_enabled_with(false, Some("true")));
        assert!(effective_lsp_enabled_with(false, Some(" TRUE ")));
        assert!(effective_lsp_enabled_with(true, None));
        assert!(effective_lsp_enabled_with(true, Some("0")));
    }

    #[test]
    fn cli_parses_global_lsp_flag() {
        let cli = Cli::try_parse_from(["morpheus", "--lsp", "status"]).unwrap();
        assert!(cli.lsp);
        let default_cli = Cli::try_parse_from(["morpheus", "status"]).unwrap();
        assert!(!default_cli.lsp);
    }

    #[test]
    fn atlas_args_reject_conflicting_modes() {
        assert!(
            Cli::try_parse_from(["morpheus", "atlas", "--impact", "a", "--file", "b"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["morpheus", "atlas", "--file", "a", "--symbol", "b"]).is_err()
        );
        assert!(
            Cli::try_parse_from(["morpheus", "atlas", "--impact", "a", "--symbol", "b"]).is_err()
        );
        assert!(Cli::try_parse_from(["morpheus", "atlas", "--impact", "a"]).is_ok());
        assert!(Cli::try_parse_from(["morpheus", "atlas", "--file", "a"]).is_ok());
        assert!(Cli::try_parse_from(["morpheus", "atlas", "--symbol", "a"]).is_ok());
    }
}
