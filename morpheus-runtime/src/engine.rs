//! The runtime facade: workspace, ledger, memory, profiles, marks, hotswap
//! packets and adapter dispatch, exposed as one clean API for `morpheus-cli`.

use crate::adapters::{
    adapter_for, CallContext, HarnessSpec, NativeCli, NativeCliPreview, NativeCliResult,
    ObservedResponse, ShapedRequest, WireOverlay,
};
use crate::barricade;
use crate::error::{Result, RuntimeError};
use crate::handoff::{HandoffMessage, HandoffPacket};
use crate::ledger::{ElidedRef, LedgerRow, MarkRow, PolicySnapshot, ShapeAccounting, SightLedger};
use crate::mark::{self, Mark, VerificationReport};
use crate::mcp::{McpManager, McpRegistry};
use crate::memory::{Card, CardDraft, CardSearchHit, MemoryStore, ReceiptHandle};
use crate::plugins::{discover_plugins_for_profile, notify_hooks, PluginKind, PluginManifest};
use crate::profiles::{self, RoleProfile};
use crate::sim::SimStore;
use crate::skills::SkillRegistry;
use morpheus_core::{
    DefaultGrantPolicy, DefaultSightPolicy, Grant, GrantPolicy, MarkState, ModelTier,
    RefusalReason, ShapedMetrics, SightDecision, SightPolicy,
};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

type InstructionsCache = Arc<Mutex<Option<(bool, Option<PathBuf>, Option<String>)>>>;

/// Marker file created by [`MorpheusEngine::write_default_profiles`] inside
/// `<workspace>/.morpheus/profiles/` so `open_inner` distinguishes an
/// initialized workspace profile set (authoritative, replacing defaults) from
/// ad-hoc overlay files (which augment built-in defaults).
pub const PROFILES_INITIALIZED_MARKER: &str = ".initialized";

/// One Morpheus workspace. Layout:
///
/// ```text
/// <workspace>/logs/<host>-<tab>.jsonl
/// <workspace>/handles/<sha256>.blob
/// <workspace>/cards/<slug>.md
/// <workspace>/profiles/*.toml        (optional; defaults are built in)
/// <workspace>/.morpheus/index.sqlite
/// ```
#[derive(Debug, Clone)]
pub struct MorpheusEngine {
    workspace: PathBuf,
    state_dir: PathBuf,
    profile_name: Option<String>,
    host: String,
    tab: String,
    policy_epoch: u64,
    ledger: SightLedger,
    memory: MemoryStore,
    profiles: Vec<RoleProfile>,
    profile_warnings: Vec<String>,
    /// Discovered lazily on first access so `MorpheusEngine::open` does not
    /// scan ambient plugin directories when a command never uses plugins.
    plugins: Arc<OnceLock<Vec<PluginManifest>>>,
    /// Built on first use: discovering every harness's MCP configs is not
    /// free, and most commands never ask for a server.
    mcp: OnceLock<McpManager>,
    skills_cache: Arc<RwLock<Option<(u64, SkillRegistry)>>>,
    instructions_cache: InstructionsCache,
}

impl MorpheusEngine {
    /// Open a workspace whose memory-profile state lives inside the workspace
    /// itself. Identical to
    /// [`Self::open_with_state_dir`] with `state_dir == workspace`.
    pub fn open(
        workspace: impl AsRef<Path>,
        host: impl Into<String>,
        tab: impl Into<String>,
    ) -> Result<Self> {
        let workspace = workspace.as_ref();
        Self::open_with_state_dir(workspace, workspace, host, tab)
    }

    /// Open a workspace with an isolated memory-profile state root.
    ///
    /// `workspace` is the project/repo working directory: it becomes
    /// [`Self::workspace`], supplies `<workspace>/profiles/*.toml`, and is the
    /// root tools execute in. `state_dir` holds the ledger
    /// (`<state_dir>/logs`), receipts (`<state_dir>/handles`) and cards
    /// (`<state_dir>/cards`), and is created when missing. This keeps role
    /// state (for example per-role memory) out of the user's repository.
    pub fn open_with_state_dir(
        workspace: impl AsRef<Path>,
        state_dir: impl AsRef<Path>,
        host: impl Into<String>,
        tab: impl Into<String>,
    ) -> Result<Self> {
        Self::open_inner(
            workspace.as_ref(),
            state_dir.as_ref(),
            None,
            host.into(),
            tab.into(),
        )
    }

    /// Open a workspace with an isolated memory-profile state root and active
    /// `/profile` name (so profile-scoped plugins activate deterministically).
    pub fn open_with_profile(
        workspace: impl AsRef<Path>,
        state_dir: impl AsRef<Path>,
        profile_name: impl Into<String>,
        host: impl Into<String>,
        tab: impl Into<String>,
    ) -> Result<Self> {
        Self::open_inner(
            workspace.as_ref(),
            state_dir.as_ref(),
            Some(profile_name.into()),
            host.into(),
            tab.into(),
        )
    }

    fn open_inner(
        workspace: &Path,
        state_dir: &Path,
        profile_name: Option<String>,
        host: String,
        tab: String,
    ) -> Result<Self> {
        let workspace = workspace.to_path_buf();
        let state_dir = state_dir.to_path_buf();
        std::fs::create_dir_all(&workspace)?;
        std::fs::create_dir_all(&state_dir)?;
        let ledger = SightLedger::open(state_dir.join("logs"), host, tab)?;
        let memory = MemoryStore::open(&state_dir)?;
        // Repo-authored profiles choose a role's toolsets, workspaces, and
        // freehand authority, so they are honored only after the operator
        // trusts this workspace.
        let workspace_trusted = crate::trust::is_workspace_trusted(&workspace);
        let dot_profiles_dir = workspace.join(".morpheus").join("profiles");
        let dot_profiles_authoritative =
            dot_profiles_dir.join(PROFILES_INITIALIZED_MARKER).is_file();
        let legacy_profiles_dir = workspace.join("profiles");
        let mut profile_warnings = Vec::new();
        let mut profiles = if workspace_trusted && dot_profiles_authoritative {
            let (loaded, warnings) = profiles::load_profiles_lenient(&dot_profiles_dir)?;
            for warning in warnings {
                eprintln!("morpheus: warning: {warning}");
                profile_warnings.push(warning);
            }
            if loaded.is_empty() {
                profiles::default_profiles()
            } else {
                loaded
            }
        } else if workspace_trusted && legacy_profiles_dir.is_dir() {
            let (loaded, warnings) = profiles::load_profiles_lenient(&legacy_profiles_dir)?;
            for warning in warnings {
                eprintln!("morpheus: warning: {warning}");
                profile_warnings.push(warning);
            }
            if loaded.is_empty() {
                profiles::default_profiles()
            } else {
                loaded
            }
        } else {
            profiles::default_profiles()
        };
        // Overlay role profiles from `<workspace>/.morpheus/profiles/*.toml`
        // (when not already loaded authoritatively via `.initialized`) and
        // `<state_dir>/.morpheus/profiles/*.toml` without replacing the
        // built-in roles. This lets projects define a dedicated role (such as
        // a plugin-only role without bash/read clutter) right alongside
        // `.morpheus/plugins/`.
        let mut overlay_dirs = Vec::new();
        if workspace_trusted && !dot_profiles_authoritative {
            overlay_dirs.push(dot_profiles_dir);
        }
        if state_dir != workspace {
            let state_root =
                std::fs::canonicalize(&state_dir).unwrap_or_else(|_| state_dir.clone());
            let workspace_root =
                std::fs::canonicalize(&workspace).unwrap_or_else(|_| workspace.clone());
            if workspace_trusted || !state_root.starts_with(&workspace_root) {
                overlay_dirs.push(state_dir.join(".morpheus").join("profiles"));
            }
        }
        for overlay_dir in overlay_dirs {
            if overlay_dir.is_dir() {
                let (extras, warnings) = profiles::load_profiles_lenient(&overlay_dir)?;
                for warning in warnings {
                    eprintln!("morpheus: warning: {warning}");
                    profile_warnings.push(warning);
                }
                for extra in extras {
                    if let Some(existing) = profiles.iter_mut().find(|p| p.role == extra.role) {
                        *existing = extra;
                    } else {
                        profiles.push(extra);
                    }
                }
            }
        }
        Ok(Self {
            workspace,
            state_dir,
            profile_name,
            host: ledger.host().to_string(),
            tab: ledger.tab().to_string(),
            policy_epoch: 0,
            ledger,
            memory,
            profiles,
            profile_warnings,
            plugins: Arc::new(OnceLock::new()),
            mcp: OnceLock::new(),
            skills_cache: Arc::new(RwLock::new(None)),
            instructions_cache: Arc::new(Mutex::new(None)),
        })
    }

    pub fn set_profile_name(&mut self, name: impl Into<String>) {
        self.profile_name = Some(name.into());
        self.plugins = Arc::new(OnceLock::new());
    }

    /// Access the profile-scoped Self-Improvement Memory (SIM) store
    /// (`<state_dir>/sim/sim.json`) with zero eager disk I/O.
    pub fn sim(&self) -> SimStore {
        SimStore::new(&self.state_dir)
    }

    /// Fork a lightweight child engine on a separate ledger tab while reusing
    /// this engine's cached profiles, plugins, memory store, and live MCP pool.
    pub fn fork_tab(&self, child_tab: impl Into<String>) -> Result<Self> {
        let tab = child_tab.into();
        let ledger =
            SightLedger::open(self.state_dir.join("logs"), self.host.clone(), tab.clone())?;
        Ok(Self {
            workspace: self.workspace.clone(),
            state_dir: self.state_dir.clone(),
            profile_name: self.profile_name.clone(),
            host: self.host.clone(),
            tab,
            policy_epoch: self.policy_epoch,
            ledger,
            memory: self.memory.clone(),
            profiles: self.profiles.clone(),
            profile_warnings: self.profile_warnings.clone(),
            plugins: Arc::clone(&self.plugins),
            mcp: self.mcp.clone(),
            skills_cache: Arc::clone(&self.skills_cache),
            instructions_cache: Arc::clone(&self.instructions_cache),
        })
    }

    /// Cached cross-harness skill registry for this workspace, validated
    /// against a fast directory mtime/entry fingerprint so on-disk edits and
    /// `/reload` immediately take effect without re-parsing unchanged skills.
    pub fn skills(&self) -> SkillRegistry {
        let fp = SkillRegistry::fingerprint(Some(&self.workspace));
        if let Ok(guard) = self.skills_cache.read() {
            if let Some((cached_fp, ref registry)) = *guard {
                if cached_fp == fp {
                    return registry.clone();
                }
            }
        }
        self.reload_skills()
    }

    /// Force-refresh the cached cross-harness skill registry from disk and
    /// return the updated registry. Used by `/reload` and `/skills reload`.
    pub fn reload_skills(&self) -> SkillRegistry {
        let fp = SkillRegistry::fingerprint(Some(&self.workspace));
        let registry = SkillRegistry::discover_for(Some(&self.workspace));
        let mut guard = self.skills_cache.write().unwrap_or_else(|e| e.into_inner());
        *guard = Some((fp, registry.clone()));
        registry
    }

    /// Cached workspace + global user instructions block, keyed by trust
    /// posture and `HOME` so trusting/untrusting a workspace immediately takes
    /// effect while avoiding per-turn disk reads and SHA-256 hashing.
    /// Global user rules stay active in both untrusted and trusted workspaces;
    /// repository rules are only loaded when the workspace is trusted.
    pub fn project_instructions_block(&self) -> Option<String> {
        let trusted = crate::trust::is_workspace_trusted(&self.workspace);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let mut guard = self
            .instructions_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((cached_trusted, ref cached_home, ref block)) = *guard {
            if cached_trusted == trusted && *cached_home == home {
                return block.clone();
            }
        }
        let block = crate::instructions::render_all_instructions_block(
            Some(&self.workspace),
            home.as_deref(),
            trusted,
            &[],
        );
        *guard = Some((trusted, home, block.clone()));
        block
    }

    /// Compiled Time-Traveling Stream Rules (TTSR) active for this workspace.
    /// Respects workspace trust: untrusted repos never activate workspace TTSR
    /// rules, while global user rules remain active.
    pub fn ttsr_rules(&self) -> Vec<crate::instructions::CompiledTtsrRule> {
        let trusted = crate::trust::is_workspace_trusted(&self.workspace);
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let rules = crate::instructions::discover_all_instructions(
            Some(&self.workspace),
            home.as_deref(),
            trusted,
        );
        crate::instructions::compile_ttsr_rules(&rules)
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn profile_name(&self) -> Option<&str> {
        self.profile_name.as_deref()
    }

    /// Discovered plugins active for this workspace, state dir, and profile.
    /// Populated lazily on first access.
    pub fn plugins(&self) -> &[PluginManifest] {
        self.plugins
            .get_or_init(|| {
                discover_plugins_for_profile(
                    &self.workspace,
                    &self.state_dir,
                    self.profile_name.as_deref(),
                )
            })
            .as_slice()
    }

    #[cfg(test)]
    pub(crate) fn mcp_initialized(&self) -> bool {
        self.mcp.get().is_some()
    }

    #[cfg(test)]
    pub(crate) fn skills_initialized(&self) -> bool {
        self.skills_cache
            .read()
            .ok()
            .is_some_and(|guard| guard.is_some())
    }

    #[cfg(test)]
    pub(crate) fn plugins_initialized(&self) -> bool {
        self.plugins.get().is_some()
    }

    /// MCP servers discovered from every harness for this workspace. Discovery
    /// is lazy: a command that never touches MCP pays nothing for it.
    pub fn mcp(&self) -> &McpManager {
        self.mcp.get_or_init(|| {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            let trusted = crate::trust::is_workspace_trusted(&self.workspace);
            McpManager::new(McpRegistry::discover(
                Some(&self.workspace),
                home.as_deref(),
                trusted,
            ))
        })
    }

    fn append_and_notify(&self, row: LedgerRow) -> Result<LedgerRow> {
        let sealed = self.ledger.append(row)?;
        let plugins = self.plugins();
        if plugins
            .iter()
            .any(|manifest| manifest.kind == PluginKind::Hook)
        {
            let _ = notify_hooks(plugins, &sealed, &self.workspace);
        }
        Ok(sealed)
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn tab(&self) -> &str {
        &self.tab
    }

    pub fn policy_epoch(&self) -> u64 {
        self.policy_epoch
    }

    pub fn set_policy_epoch(&mut self, epoch: u64) {
        self.policy_epoch = epoch;
    }

    pub fn ledger(&self) -> &SightLedger {
        &self.ledger
    }

    pub fn memory(&self) -> &MemoryStore {
        &self.memory
    }

    pub fn profiles(&self) -> &[RoleProfile] {
        &self.profiles
    }

    /// Warnings recorded while skipping malformed `.morpheus/profiles/*.toml`
    /// files during engine startup.
    pub fn profile_warnings(&self) -> &[String] {
        &self.profile_warnings
    }

    pub fn profile(&self, role: &str) -> Result<&RoleProfile> {
        profiles::find_profile(&self.profiles, role)
            .ok_or_else(|| RuntimeError::UnknownProfile(role.to_string()))
    }

    pub fn write_default_profiles(&self) -> Result<Vec<PathBuf>> {
        let dir = self.workspace.join(".morpheus").join("profiles");
        let written = profiles::write_default_profiles(&dir)?;
        std::fs::write(dir.join(PROFILES_INITIALIZED_MARKER), b"")?;
        Ok(written)
    }

    /// Form a role's grant through the verified narrowing rule.
    pub fn grant_for_role(
        &self,
        parent: Grant,
        role: &str,
        tier: ModelTier,
        workspace_mask: u64,
    ) -> Result<Grant> {
        let declaration = self.profile(role)?.declaration_grant(self.policy_epoch)?;
        Ok(DefaultGrantPolicy::narrow_grant(
            parent,
            declaration,
            tier,
            workspace_mask,
        ))
    }

    /// Build a call context from a role profile.
    pub fn context_for_role(
        &self,
        request_id: impl Into<String>,
        role: &str,
    ) -> Result<CallContext> {
        let profile = self.profile(role)?;
        let mut ctx = CallContext::new(
            request_id,
            &profile.harness,
            &profile.provider,
            &profile.model,
            profile.model_tier(),
            profile.policy_axes()?,
        );
        ctx.policy_epoch = self.policy_epoch;
        // The planner is a reader. Only the orchestrator role, and only when
        // its profile can neither write the repo nor run shell, gets the
        // harness's native read-only mode; every other role keeps the normal
        // permission posture.
        let may_write = profile
            .workspaces
            .iter()
            .any(|workspace| workspace == "repo_write");
        let can_run_shell = profile
            .effective_toolset_names()
            .iter()
            .any(|tool| tool == "terminal");
        ctx.read_only_planner = role == "orchestrator" && !may_write && !can_run_shell;
        Ok(ctx)
    }

    pub fn adapter(&self, harness: &str) -> Result<&'static HarnessSpec> {
        adapter_for(harness)
    }

    /// The operator's root authority in this workspace. Every child grant is
    /// narrowed from this, never from anything wider.
    pub fn operator_grant(&self) -> Grant {
        Grant {
            toolsets: u64::MAX,
            prompt_sections: u64::MAX,
            workspaces: u64::MAX,
            allow_freehand: true,
            allow_handle_receipts: true,
            allow_edg: true,
            allow_budget_meter: true,
            policy_epoch: self.policy_epoch,
        }
    }

    /// Record a refusal that happened outside the adapter helpers (for example
    /// at the artifact barricade). The reason must already be typed by core.
    pub fn record_refusal(
        &self,
        request_id: impl Into<String>,
        harness: impl Into<String>,
        reason: RefusalReason,
        detail: impl Into<String>,
    ) -> Result<()> {
        self.append_and_notify(LedgerRow::delivery_refused(
            request_id, harness, reason, detail,
        ))?;
        Ok(())
    }

    /// The most recent Mark state recorded on this tab, or `Pending` when no
    /// verification has happened yet.
    pub fn latest_mark_state(&self) -> Result<MarkState> {
        match self.ledger.latest_mark_kind()? {
            Some(crate::ledger::RowKind::MarkRecorded) => Ok(MarkState::Marked),
            Some(crate::ledger::RowKind::VerificationFailed) => Ok(MarkState::VerificationFailed),
            _ => Ok(MarkState::Pending),
        }
    }

    /// Deterministic wire shaping via a `wire_overlay` adapter.
    pub fn shape(
        &self,
        ctx: &CallContext,
        grant: Grant,
        harness: &str,
        request_json: Value,
    ) -> Result<ShapedRequest> {
        let spec = adapter_for(harness)?;
        WireOverlay::new(&self.ledger, &self.memory).shape(
            ctx,
            grant,
            spec,
            request_json,
            self.policy_epoch,
        )
    }

    pub fn observe(
        &self,
        shaped: &ShapedRequest,
        response_json: Value,
    ) -> Result<ObservedResponse> {
        WireOverlay::new(&self.ledger, &self.memory).observe(shaped, response_json)
    }

    /// Gate one already-shaped turn through the verified sight policy and
    /// record the decision. This is the door the built-in loop uses: it never
    /// bypasses `WireOverlay`; it performs the same gate and records the same
    /// `RequestShaped` / `DeliveryRefused` rows.
    pub fn gate_sight(
        &self,
        ctx: &CallContext,
        grant: Grant,
        harness: &str,
        shape: ShapeAccounting,
        elided: Vec<ElidedRef>,
    ) -> Result<ShapedMetrics> {
        let spec = adapter_for(harness)?;
        let current_epoch = self.policy_epoch;
        match DefaultSightPolicy::evaluate_sight(
            ctx.sight_request(spec),
            grant,
            spec.capabilities,
            current_epoch,
        ) {
            SightDecision::Allowed(metrics) => {
                let mut row = LedgerRow::request_shaped(
                    ctx.request_id.clone(),
                    spec.name,
                    ctx.route(),
                    PolicySnapshot::from_axes(&ctx.policy),
                    shape,
                )
                .with_relaxed_axes(ctx.relaxed_axes.clone());
                row.elided = elided;
                self.append_and_notify(row)?;
                Ok(metrics)
            }
            SightDecision::Refused(reason) => {
                let turn_kind = if spec.name == "morpheus" {
                    "built-in turn"
                } else if spec.name == "codex" {
                    "Codex turn"
                } else if spec
                    .cli
                    .is_some_and(|cli| cli.prompt_mode == crate::adapters::CliPrompt::Acp)
                {
                    "ACP turn"
                } else {
                    "turn"
                };
                let detail = format!(
                    "{reason:?} while shaping {turn_kind} {} on {}",
                    ctx.request_id, spec.name
                );
                self.append_and_notify(LedgerRow::delivery_refused(
                    ctx.request_id.clone(),
                    spec.name,
                    reason,
                    detail.clone(),
                ))?;
                Err(RuntimeError::refusal(reason, detail))
            }
        }
    }

    /// Record that a provider answered the shaped turn. The row is linked to
    /// the request by `request_id`, exactly like an external adapter.
    pub fn record_response_observed(
        &self,
        request_id: &str,
        harness: &str,
        turn_count: u64,
    ) -> Result<()> {
        let spec = adapter_for(harness)?;
        self.append_and_notify(LedgerRow::response_observed(
            request_id, spec.name, turn_count,
        ))?;
        Ok(())
    }

    /// Prepend relevant verified cards when the target harness has no system
    /// prompt channel. A native CLI only receives text, so recall travels with
    /// the prompt instead of being silently dropped on that transport.
    ///
    /// Returns the prompt plus the slugs the block actually carries. Rendering
    /// is not delivery: the caller commits those slugs only once the transport
    /// has started, so a refused or failed run never spends a one-shot note.
    fn prepare_prompt(&self, grant: Grant, prompt: &str) -> (String, Vec<String>, Vec<u64>) {
        if !crate::profiles::prompt_section_granted(grant.prompt_sections, "memory") {
            return (prompt.to_string(), Vec::new(), Vec::new());
        }
        match self
            .memory
            .render_prompt_memory(self.workspace(), prompt, 5, 1_400)
        {
            Ok(blocks) => {
                let mut prefix = String::new();
                if !blocks.stable_peer_block.is_empty() {
                    prefix.push_str(&blocks.stable_peer_block);
                }
                if !blocks.dynamic_recall_block.is_empty() {
                    if !prefix.is_empty() {
                        prefix.push_str("\n\n");
                    }
                    prefix.push_str(&blocks.dynamic_recall_block);
                }
                if prefix.is_empty() {
                    (prompt.to_string(), Vec::new(), Vec::new())
                } else {
                    (
                        format!("{prefix}\n\n{prompt}"),
                        blocks.delivered_card_slugs,
                        blocks.delivered_claim_ids,
                    )
                }
            }
            _ => (prompt.to_string(), Vec::new(), Vec::new()),
        }
    }

    /// Gate and run an official native CLI interface.
    ///
    /// ACP harnesses (`agy acp`) are dispatched through the JSON-RPC client in
    /// [`crate::acp::run_acp_prompt`] inside [`NativeCli::run`]; the sight gate
    /// and `RequestShaped` / `ResponseObserved` rows are the same as any other
    /// native CLI.
    #[allow(clippy::too_many_arguments)]
    pub fn run_native_cli(
        &self,
        ctx: &CallContext,
        grant: Grant,
        harness: &str,
        prompt: &str,
        allowed_tools: &[String],
        cwd: impl AsRef<Path>,
    ) -> Result<NativeCliResult> {
        let spec = adapter_for(harness)?;
        let (prompt, cards, claims) = self.prepare_prompt(grant, prompt);
        let commit = || {
            self.memory.commit_delivery(&cards);
            self.memory.commit_claim_delivery(&claims);
        };
        let has_delivery = !cards.is_empty() || !claims.is_empty();
        NativeCli::new(&self.ledger).run_with_hook(
            ctx,
            grant,
            spec,
            &prompt,
            allowed_tools,
            cwd.as_ref(),
            self.policy_epoch,
            has_delivery.then_some(&commit as &dyn Fn()),
        )
    }

    /// Gate and run an official native CLI while streaming each stdout line to
    /// `on_stdout_line` as it arrives.
    ///
    /// `session_id` continues a documented external CLI session through the
    /// harness's own resume flag; pass `None` for a fresh run. Ledger rows and
    /// the sight gate are identical to [`Self::run_native_cli`].
    #[allow(clippy::too_many_arguments)]
    pub fn run_native_cli_streaming<F>(
        &self,
        ctx: &CallContext,
        grant: Grant,
        harness: &str,
        prompt: &str,
        allowed_tools: &[String],
        cwd: impl AsRef<Path>,
        session_id: Option<&str>,
        on_stdout_line: F,
    ) -> Result<NativeCliResult>
    where
        F: FnMut(&str),
    {
        let spec = adapter_for(harness)?;
        let (prompt, cards, claims) = self.prepare_prompt(grant, prompt);
        let commit = || {
            self.memory.commit_delivery(&cards);
            self.memory.commit_claim_delivery(&claims);
        };
        let has_delivery = !cards.is_empty() || !claims.is_empty();
        NativeCli::new(&self.ledger).run_streaming_with_hook(
            ctx,
            grant,
            spec,
            &prompt,
            allowed_tools,
            cwd.as_ref(),
            self.policy_epoch,
            session_id,
            on_stdout_line,
            has_delivery.then_some(&commit as &dyn Fn()),
        )
    }

    /// Gate and run an official native CLI while streaming each stdout line to
    /// `on_stdout_line`, killing and reaping the child process group promptly if
    /// `cancel` becomes `true`.
    #[allow(clippy::too_many_arguments)]
    pub fn run_native_cli_streaming_cancellable<F>(
        &self,
        ctx: &CallContext,
        grant: Grant,
        harness: &str,
        prompt: &str,
        allowed_tools: &[String],
        cwd: impl AsRef<Path>,
        session_id: Option<&str>,
        cancel: &AtomicBool,
        on_stdout_line: F,
    ) -> Result<NativeCliResult>
    where
        F: FnMut(&str),
    {
        let spec = adapter_for(harness)?;
        let (prompt, cards, claims) = self.prepare_prompt(grant, prompt);
        let commit = || {
            self.memory.commit_delivery(&cards);
            self.memory.commit_claim_delivery(&claims);
        };
        let has_delivery = !cards.is_empty() || !claims.is_empty();
        NativeCli::new(&self.ledger).run_streaming_with_hook_and_cancel(
            ctx,
            grant,
            spec,
            &prompt,
            allowed_tools,
            cwd.as_ref(),
            self.policy_epoch,
            session_id,
            on_stdout_line,
            has_delivery.then_some(&commit as &dyn Fn()),
            Some(cancel),
        )
    }

    /// Gate and run a resumable native CLI inside a monitored agent, recording
    /// its native session ID and servicing queued interrupt/resume steers with
    /// explicit `SteeringState` receipts (`KI-4` / `STEER-CLI-001`).
    #[allow(clippy::too_many_arguments)]
    pub fn run_native_cli_streaming_steerable<F>(
        &self,
        ctx: &CallContext,
        grant: Grant,
        harness: &str,
        prompt: &str,
        allowed_tools: &[String],
        cwd: impl AsRef<Path>,
        session_id: Option<&str>,
        agent_store: &crate::agents::AgentStore,
        agent_id: &str,
        on_stdout_line: F,
    ) -> Result<NativeCliResult>
    where
        F: FnMut(&str),
    {
        let spec = adapter_for(harness)?;
        let (prompt, cards, claims) = self.prepare_prompt(grant, prompt);
        let commit = || {
            self.memory.commit_delivery(&cards);
            self.memory.commit_claim_delivery(&claims);
        };
        let has_delivery = !cards.is_empty() || !claims.is_empty();
        NativeCli::new(&self.ledger).run_streaming_steerable(
            ctx,
            grant,
            spec,
            &prompt,
            allowed_tools,
            cwd.as_ref(),
            self.policy_epoch,
            session_id,
            agent_store,
            agent_id,
            on_stdout_line,
            has_delivery.then_some(&commit as &dyn Fn()),
        )
    }

    /// Gate and build the official native CLI command without spawning it.
    #[allow(clippy::too_many_arguments)]
    pub fn preview_native_cli(
        &self,
        ctx: &CallContext,
        grant: Grant,
        harness: &str,
        prompt: &str,
        allowed_tools: &[String],
        cwd: impl AsRef<Path>,
    ) -> Result<NativeCliPreview> {
        let spec = adapter_for(harness)?;
        // A preview must show the block without spending the one-shot echo.
        let (prompt, _cards, _claims) = self.prepare_prompt(grant, prompt);
        NativeCli::new(&self.ledger).prepare(
            ctx,
            grant,
            spec,
            &prompt,
            allowed_tools,
            cwd.as_ref(),
            self.policy_epoch,
        )
    }

    pub fn put_receipt(&self, bytes: &[u8]) -> Result<ReceiptHandle> {
        self.memory.put_receipt(bytes)
    }

    pub fn read_handle(&self, handle: &str) -> Result<Vec<u8>> {
        self.memory.read_handle(handle)
    }

    pub fn promote_card(&self, draft: CardDraft) -> Result<Card> {
        self.promote_card_with_origin(draft, "verified")
    }

    /// Promote a card whose prose was written by `origin` (`verified`,
    /// `distilled`, or `operator`). The Mark gate is identical.
    pub fn promote_card_with_origin(&self, draft: CardDraft, origin: &str) -> Result<Card> {
        let reference = draft.mark_ref.trim().to_string();
        if reference.is_empty() {
            return Err(RuntimeError::Memory(
                "card promotion needs a mark reference from a Marked ledger row".into(),
            ));
        }
        let rows = self.ledger.rows()?;
        let marked = rows
            .iter()
            .rev()
            .any(|row| marked_row_matches(row, &reference));
        if !marked {
            return Err(RuntimeError::Memory(format!(
                "no Marked ledger row matches {reference:?}; run `morpheus verify` first"
            )));
        }
        self.memory
            .promote_card_with_origin(draft, MarkState::Marked, origin)
    }

    /// The newest row that carries a real Mark, if any.
    pub fn latest_marked_row(&self) -> Result<Option<LedgerRow>> {
        let rows = self.ledger.rows()?;
        Ok(rows
            .into_iter()
            .rev()
            .find(|row| crate::learn::marked_row(row).is_some()))
    }

    /// Resolve a mark reference: the row hash, the task id, the artifact hash
    /// or the artifact path. Only Marked rows are eligible.
    pub fn find_marked_row(&self, reference: &str) -> Result<Option<LedgerRow>> {
        let reference = reference.trim();
        if reference.is_empty() {
            return Ok(None);
        }
        let rows = self.ledger.rows()?;
        Ok(rows
            .into_iter()
            .rev()
            .find(|row| marked_row_matches(row, reference)))
    }

    /// Remember something the operator typed. No Mark and no model: the human
    /// is the source, so the card is labelled `operator` and is delivered to
    /// the next turn even when the prompt shares no keyword with it.
    pub fn learn_note(&self, text: &str) -> Result<Card> {
        let text = text.trim();
        if text.is_empty() {
            return Err(RuntimeError::Memory(
                "learn needs some text to remember, or --mark REF".into(),
            ));
        }
        let summary = text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or(text);
        self.memory
            .write_note(self.workspace(), summary, text, "operator")
    }

    /// Turn one Marked ledger row into a card. `distilled` is optional model
    /// prose; the deterministic evidence footer is always appended, and the
    /// card is re-checked against the ledger before it is written.
    ///
    /// The slug matches the card `verify` already created for this task, so
    /// learning upgrades that card in place instead of duplicating it. Usage
    /// counters survive the rewrite.
    pub fn learn_card(
        &self,
        row: &LedgerRow,
        distilled: Option<&crate::learn::DistilledCard>,
    ) -> Result<Card> {
        let mark = crate::learn::marked_row(row).ok_or_else(|| {
            RuntimeError::Memory(format!(
                "ledger row #{} is not a Marked row; nothing to learn",
                row.seq
            ))
        })?;
        let detail = row.detail.as_deref().unwrap_or("");
        let (summary, body) = crate::learn::card_text(mark, detail, distilled);
        let receipt = self.memory.put_receipt(body.as_bytes())?;
        let task = if mark.task_id.trim().is_empty() {
            row.seq.to_string()
        } else {
            mark.task_id.clone()
        };
        let origin = if distilled.is_some() {
            "distilled"
        } else {
            "verified"
        };
        self.promote_card_with_origin(
            CardDraft {
                slug: Some(format!("verified-{task}")),
                handle: receipt.handle,
                scope: "verified".into(),
                summary,
                mark_ref: row.row_sha256.clone(),
                body,
            },
            origin,
        )
    }

    pub fn read_card(&self, slug: &str) -> Result<Card> {
        self.memory.read_card(slug)
    }

    /// Cards matching a slug or summary text. Exact slugs win; the caller must
    /// refuse to delete when this returns more than one.
    pub fn find_cards(&self, reference: &str) -> Result<Vec<Card>> {
        self.memory.find_cards(reference)
    }

    /// The most recently created card.
    pub fn newest_card(&self) -> Result<Option<Card>> {
        self.memory.newest_card()
    }

    /// Forget one card by slug. Marks and receipt blobs stay in place.
    pub fn forget_card(&self, slug: &str) -> Result<Card> {
        self.memory.remove_card(slug)
    }

    pub fn rebuild_index(&self) -> Result<usize> {
        self.memory.rebuild_index()
    }

    pub fn search_cards(&self, query: &str, limit: usize) -> Result<Vec<CardSearchHit>> {
        self.memory.search_cards(query, limit)
    }

    pub fn verify_edelweiss(
        &self,
        crate_dir: impl AsRef<Path>,
        lockfile: impl AsRef<Path>,
    ) -> Result<VerificationReport> {
        mark::verify_edelweiss(crate_dir, lockfile)
    }

    /// Verify and record the attempt: a passing deterministic check becomes a
    /// `MarkRecorded` row, anything else a `VerificationFailed` row.
    pub fn verify_and_record_edelweiss(
        &self,
        request_id: &str,
        task_id: &str,
        claim: &str,
        crate_dir: impl AsRef<Path>,
        lockfile: impl AsRef<Path>,
    ) -> Result<VerificationReport> {
        let report = mark::verify_edelweiss(crate_dir, lockfile)?;
        self.record_verification(request_id, task_id, claim, &report)?;
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn verify_and_record_command<S: AsRef<str>>(
        &self,
        request_id: &str,
        task_id: &str,
        claim: &str,
        cmd: &str,
        args: &[S],
        cwd: impl AsRef<Path>,
        artifact_path: impl AsRef<Path>,
    ) -> Result<VerificationReport> {
        let report = mark::verify_command(cmd, args, cwd, artifact_path)?;
        self.record_verification(request_id, task_id, claim, &report)?;
        Ok(report)
    }

    pub fn verify_and_record_file_hash(
        &self,
        request_id: &str,
        task_id: &str,
        claim: &str,
        artifact_path: impl AsRef<Path>,
        expected_sha256: &str,
    ) -> Result<VerificationReport> {
        let report = mark::verify_file_hash(artifact_path, expected_sha256)?;
        self.record_verification(request_id, task_id, claim, &report)?;
        Ok(report)
    }

    pub fn record_verification(
        &self,
        request_id: &str,
        task_id: &str,
        claim: &str,
        report: &VerificationReport,
    ) -> Result<()> {
        if let Some(mark) = report.mark_if_passed(task_id, claim) {
            let sealed = self
                .ledger
                .append(LedgerRow::mark_recorded(request_id, mark_row(&mark)))?;
            // A deterministic Mark is evidence. Turn it into recallable memory
            // immediately, so nobody has to remember to promote a card by hand.
            let _ = self.learn_card(&sealed, None);
        } else {
            self.ledger.append(LedgerRow::verification_failed(
                request_id,
                &report.verifier,
                &report.detail,
            ))?;
        }
        Ok(())
    }

    /// Validate an artifact at the artifact edge for a role.
    pub fn check_artifact(&self, role: &str, raw: &str) -> Result<Value> {
        let profile = self.profile(role)?;
        barricade::require_structured(raw, profile.artifact_schema.as_deref(), profile.barricade)
    }

    fn attach_sim_if_present(&self, packet: &mut HandoffPacket) {
        if packet.sim_summary.is_none() && packet.sim_receipt.is_none() && self.sim().exists() {
            match self.sim().load() {
                Ok(doc) => {
                    if let Some(summary) = crate::sim::render_sim_handoff_summary(
                        &doc,
                        &packet.source_harness,
                        &packet.target_harness,
                    ) {
                        let receipt = match serde_json::to_vec_pretty(&doc) {
                            Ok(bytes) => match self.memory().put_receipt(&bytes) {
                                Ok(r) => Some(r.handle),
                                Err(err) => {
                                    crate::diagnostics::record_runtime_error(Some("sim"), &err);
                                    None
                                }
                            },
                            Err(err) => {
                                crate::diagnostics::record_error(
                                    "sim",
                                    Some("handoff"),
                                    format!("failed to serialize SIM receipt: {err}"),
                                );
                                None
                            }
                        };
                        packet.set_sim_context(summary, receipt);
                    }
                }
                Err(err) => {
                    crate::diagnostics::record_runtime_error(Some("sim"), &err);
                }
            }
        }
    }

    pub fn handoff(
        &self,
        verbatim_user_intent_and_rules: impl Into<String>,
        memory_and_artifact_handles: Vec<String>,
        latest_mark_state: MarkState,
        source_harness: impl Into<String>,
        target_harness: impl Into<String>,
    ) -> HandoffPacket {
        let mut packet = HandoffPacket::new(
            verbatim_user_intent_and_rules,
            memory_and_artifact_handles,
            latest_mark_state,
            source_harness,
            target_harness,
        );
        packet.set_handles_dir(self.memory().handles_dir());
        self.attach_sim_if_present(&mut packet);
        packet
    }

    /// Seal a handoff packet that also carries the conversation, so the target
    /// agent can continue without replaying the whole transcript. The newest
    /// turns travel on the wire within a bounded budget; older turns stay in
    /// the reference document behind the packet receipt.
    pub fn handoff_with_conversation(
        &self,
        verbatim_user_intent_and_rules: impl Into<String>,
        memory_and_artifact_handles: Vec<String>,
        latest_mark_state: MarkState,
        source_harness: impl Into<String>,
        target_harness: impl Into<String>,
        messages: Vec<HandoffMessage>,
    ) -> HandoffPacket {
        let mut packet = HandoffPacket::new(
            verbatim_user_intent_and_rules,
            memory_and_artifact_handles,
            latest_mark_state,
            source_harness,
            target_harness,
        )
        .with_conversation(messages);
        packet.set_handles_dir(self.memory().handles_dir());
        self.attach_sim_if_present(&mut packet);
        packet
    }

    /// Persist the packet's reference document as a receipt and record the
    /// resolvable handle on the packet. The reference document is a plain-text
    /// copy of what the receiving agent may want to retrieve later.
    pub fn seal_handoff_reference(&self, packet: &mut HandoffPacket) -> Result<()> {
        if packet
            .handles_dir
            .as_deref()
            .is_none_or(|dir| dir.trim().is_empty())
        {
            packet.set_handles_dir(self.memory().handles_dir());
        }
        self.attach_sim_if_present(packet);
        if packet.packet_receipt.is_some() {
            return Ok(());
        }
        let document = packet.render_reference_document();
        let receipt = self.memory().put_receipt(document.as_bytes())?;
        packet.set_packet_receipt(receipt.handle);
        Ok(())
    }
}

/// Does this ledger row satisfy a promotion/learn reference?
///
/// A reference is the sealed row hash, the task id, the artifact hash or the
/// artifact path. Only a Marked row qualifies, so a failed verification can
/// never back a card.
fn marked_row_matches(row: &LedgerRow, reference: &str) -> bool {
    let Some(mark) = crate::learn::marked_row(row) else {
        return false;
    };
    row.row_sha256 == reference
        || mark.task_id == reference
        || mark.artifact_sha256 == reference
        || mark.artifact_ref == reference
}

fn mark_row(mark: &Mark) -> MarkRow {
    MarkRow {
        task_id: mark.task_id.clone(),
        claim: mark.claim.clone(),
        verifier: mark.verifier.clone(),
        verifier_params: mark.verifier_params.clone(),
        artifact_ref: mark.artifact_ref.clone(),
        artifact_sha256: mark.artifact_sha256.clone(),
        mark_state: mark.mark_state_str().into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_with_state_dir_isolates_state_and_preserves_workspace() {
        let workspace = crate::test_support::temp_dir("engine-workspace");
        let state = crate::test_support::temp_dir("engine-state");
        let engine =
            MorpheusEngine::open_with_state_dir(&workspace, &state, "host-a", "tab-1").unwrap();

        // The workspace is the repo root the tools and prompts see.
        assert_eq!(engine.workspace(), workspace.as_path());
        assert_eq!(engine.host(), "host-a");
        assert_eq!(engine.tab(), "tab-1");
        assert_eq!(engine.memory().root(), state.as_path());
        assert!(!engine.profiles().is_empty());

        // The ledger lives under the state root, never the workspace.
        engine
            .record_refusal(
                "req-1",
                "morpheus",
                RefusalReason::StalePolicy,
                "stale epoch",
            )
            .unwrap();
        assert!(state.join("logs").join("host-a-tab-1.jsonl").is_file());
        assert!(!workspace.join("logs").exists());

        // Receipts and cards are isolated to the state root too.
        let receipt = engine.put_receipt(b"artifact bytes").unwrap();
        assert!(state
            .join("handles")
            .join(format!("{}.blob", receipt.sha256))
            .is_file());
        assert!(!workspace.join("handles").exists());

        let card = engine
            .memory()
            .promote_card(
                CardDraft {
                    slug: Some("isolated-card".into()),
                    handle: receipt.handle.clone(),
                    scope: "morpheus/runtime".into(),
                    summary: "Isolated card".into(),
                    mark_ref: "mark_1".into(),
                    body: "body".into(),
                },
                MarkState::Marked,
            )
            .unwrap();
        assert!(state.join("cards").join("isolated-card.md").is_file());
        assert!(!workspace.join("cards").exists());
        assert_eq!(engine.read_card(&card.slug).unwrap().handle, receipt.handle);

        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn dot_morpheus_profiles_overlay_adds_dedicated_plugin_only_role() {
        use crate::tools::active_tools_with_plugins;
        use morpheus_core::ModelTier;

        let workspace = crate::test_support::temp_dir("engine-overlay-ws");
        let state = crate::test_support::temp_dir("engine-overlay-state");
        crate::trust::trust_workspace_for_test(&workspace);
        let prof_dir = workspace.join(".morpheus").join("profiles");
        let plug_dir = workspace.join(".morpheus").join("plugins");
        std::fs::create_dir_all(&prof_dir).unwrap();
        std::fs::create_dir_all(&plug_dir).unwrap();

        std::fs::write(
            prof_dir.join("hashmal.toml"),
            r#"
role = "hashmal"
harness = "morpheus"
adapter_tier = "wire_overlay"
provider = "deepseek"
model = "deepseek-flash"
model_tier = "frontier"
toolsets = ["mcp", "memory"]
prompt_sections = ["identity", "tool_contract", "safety", "memory"]
workspaces = ["repo_read", "repo_write"]
allow_freehand = false
allow_handle_receipts = true
allow_edg = false
allow_budget_meter = true
max_output_tokens = 24576
barricade = false

[policy]
freehand = "off"
receipts = "handle"
edg = "off"
budget_meter = "visible"
"#,
        )
        .unwrap();

        std::fs::write(
            plug_dir.join("assert_node.toml"),
            r#"
name = "assert_node"
kind = "tool"
command = "true"
toolset = "mcp"
description = "Assert a node in the SLD graph"
profiles = ["hashmal"]

[parameters]
type = "object"
required = ["node_id", "kind"]
additionalProperties = false

[parameters.properties.node_id]
type = "string"

[parameters.properties.kind]
type = "string"
enum = ["bus", "transformer", "breaker"]
"#,
        )
        .unwrap();

        let engine =
            MorpheusEngine::open_with_profile(&workspace, &state, "hashmal", "host", "tab")
                .unwrap();
        // Default roles remain intact alongside the overlaid role.
        assert!(engine.profile("implementer").is_ok());
        let hashmal = engine.profile("hashmal").unwrap();
        assert_eq!(hashmal.max_output_tokens, Some(24_576));

        let ctx = engine.context_for_role("req_h", "hashmal").unwrap();
        let grant = engine
            .grant_for_role(
                engine.operator_grant(),
                "hashmal",
                ModelTier::Frontier,
                0b111,
            )
            .unwrap();
        let tools = active_tools_with_plugins(grant, ctx.policy, engine.plugins());
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
        assert!(
            names.contains(&"assert_node"),
            "expected plugin tool: {names:?}"
        );
        assert!(
            names.contains(&"read_handle"),
            "expected read_handle: {names:?}"
        );
        assert!(
            !names.contains(&"bash"),
            "hashmal role must not expose bash: {names:?}"
        );
        assert!(
            !names.contains(&"read"),
            "hashmal role must not expose read: {names:?}"
        );
        assert!(
            !names.contains(&"write"),
            "hashmal role must not expose write: {names:?}"
        );
        assert!(
            !names.contains(&"edit"),
            "hashmal role must not expose edit: {names:?}"
        );

        let assert_node = tools.iter().find(|t| t.name == "assert_node").unwrap();
        let oa = assert_node.to_openai();
        assert_eq!(
            oa["function"]["parameters"]["required"],
            serde_json::json!(["node_id", "kind"])
        );
        assert_eq!(
            oa["function"]["parameters"]["properties"]["kind"]["enum"],
            serde_json::json!(["bus", "transformer", "breaker"])
        );

        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn engine_handoff_and_seal_populate_handles_dir_and_verify() {
        let workspace = crate::test_support::temp_dir("engine-handoff-ws");
        let state = crate::test_support::temp_dir("engine-handoff-state");
        let engine =
            MorpheusEngine::open_with_state_dir(&workspace, &state, "host-a", "tab-1").unwrap();
        let expected_dir = engine.memory().handles_dir().display().to_string();

        let p1 = engine.handoff(
            "keep rules",
            Vec::new(),
            MarkState::Pending,
            "morpheus",
            "claude",
        );
        assert_eq!(p1.handles_dir.as_deref(), Some(expected_dir.as_str()));
        p1.verify().unwrap();

        let p2 = engine.handoff_with_conversation(
            "keep rules",
            Vec::new(),
            MarkState::Pending,
            "morpheus",
            "opencode",
            vec![HandoffMessage::new("user", "hello")],
        );
        assert_eq!(p2.handles_dir.as_deref(), Some(expected_dir.as_str()));
        p2.verify().unwrap();

        // A raw packet without handles_dir gets handles_dir populated on seal_handoff_reference,
        // even if packet_receipt was already set.
        let mut p3 =
            HandoffPacket::new("keep rules", Vec::new(), MarkState::Pending, "pi", "codex");
        engine.seal_handoff_reference(&mut p3).unwrap();
        assert_eq!(p3.handles_dir.as_deref(), Some(expected_dir.as_str()));
        p3.verify().unwrap();

        let receipt_handle = p3.packet_receipt.as_deref().unwrap();
        let blob_path = p3.receipt_blob_path(receipt_handle).unwrap();
        assert!(blob_path.is_file());
        let block = p3.render_prompt_block(None);
        assert!(!block.contains("read_handle"));
        assert!(block.contains(&blob_path.display().to_string()));

        let mut p4 = HandoffPacket::new("keep rules", Vec::new(), MarkState::Pending, "pi", "agy");
        p4.set_packet_receipt(receipt_handle);
        assert!(p4.handles_dir.is_none());
        engine.seal_handoff_reference(&mut p4).unwrap();
        assert_eq!(p4.handles_dir.as_deref(), Some(expected_dir.as_str()));
        p4.verify().unwrap();

        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn open_does_not_eagerly_scan_mcp_skills_or_plugins() {
        let workspace = crate::test_support::temp_dir("engine-lazy-ws");
        let state = crate::test_support::temp_dir("engine-lazy-state");
        let engine =
            MorpheusEngine::open_with_state_dir(&workspace, &state, "host-a", "tab-lazy").unwrap();
        assert!(
            !engine.mcp_initialized(),
            "MorpheusEngine::open must not eagerly scan MCP servers"
        );
        assert!(
            !engine.skills_initialized(),
            "MorpheusEngine::open must not eagerly scan skills"
        );
        assert!(
            !engine.plugins_initialized(),
            "MorpheusEngine::open must not eagerly scan plugins"
        );
        let _ = engine.plugins();
        assert!(engine.plugins_initialized());
        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn write_default_profiles_uses_dot_morpheus_profiles_and_supports_legacy() {
        let workspace = crate::test_support::temp_dir("engine-init-profiles");
        let state = crate::test_support::temp_dir("engine-init-state");
        crate::trust::trust_workspace_for_test(&workspace);
        let engine =
            MorpheusEngine::open_with_state_dir(&workspace, &state, "host-a", "tab-init").unwrap();

        let written = engine.write_default_profiles().unwrap();
        assert_eq!(written.len(), 5);
        assert!(
            !workspace.join("profiles").exists(),
            "init must not pollute repo root with profiles/"
        );
        let dot_dir = workspace.join(".morpheus").join("profiles");
        assert!(dot_dir.join(PROFILES_INITIALIZED_MARKER).is_file());
        assert!(dot_dir.join("implementer.toml").is_file());

        // Removing a profile from an initialized `.morpheus/profiles/` removes
        // that role authoritatively on reload.
        std::fs::remove_file(dot_dir.join("implementer.toml")).unwrap();
        let reloaded =
            MorpheusEngine::open_with_state_dir(&workspace, &state, "host-a", "tab-init").unwrap();
        assert!(reloaded.profile("implementer").is_err());
        assert!(reloaded.profile("orchestrator").is_ok());

        // Legacy `<workspace>/profiles/` still loads when `.morpheus/profiles/.initialized`
        // is absent.
        let legacy_ws = crate::test_support::temp_dir("engine-legacy-profiles");
        let legacy_state = crate::test_support::temp_dir("engine-legacy-state");
        crate::trust::trust_workspace_for_test(&legacy_ws);
        crate::profiles::write_default_profiles(legacy_ws.join("profiles")).unwrap();
        std::fs::remove_file(legacy_ws.join("profiles").join("reviewer.toml")).unwrap();
        let legacy_engine =
            MorpheusEngine::open_with_state_dir(&legacy_ws, &legacy_state, "host-a", "tab-legacy")
                .unwrap();
        assert!(legacy_engine.profile("reviewer").is_err());
        assert!(legacy_engine.profile("implementer").is_ok());

        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&state);
        let _ = std::fs::remove_dir_all(&legacy_ws);
        let _ = std::fs::remove_dir_all(&legacy_state);
    }

    #[test]
    fn bug_12c_malformed_profile_toml_warns_and_skips_without_bricking_engine() {
        // 1) Overlay `.morpheus/profiles/broken.toml` alongside a valid custom role.
        let workspace = crate::test_support::temp_dir("engine-corrupt-profile-ws");
        let state = crate::test_support::temp_dir("engine-corrupt-profile-state");
        crate::trust::trust_workspace_for_test(&workspace);
        let prof_dir = workspace.join(".morpheus").join("profiles");
        std::fs::create_dir_all(&prof_dir).unwrap();
        std::fs::write(prof_dir.join("broken.toml"), "role = [not valid toml").unwrap();

        let mut custom = crate::profiles::default_profiles()
            .into_iter()
            .next()
            .unwrap();
        custom.role = "custom_valid".into();
        std::fs::write(
            prof_dir.join("custom_valid.toml"),
            toml::to_string_pretty(&custom).unwrap(),
        )
        .unwrap();

        let engine =
            MorpheusEngine::open_with_state_dir(&workspace, &state, "host-a", "tab-1").unwrap();
        assert!(engine.profile("implementer").is_ok());
        assert!(engine.profile("custom_valid").is_ok());
        assert!(
            engine
                .profile_warnings()
                .iter()
                .any(|w| w.contains("broken.toml")),
            "expected warning naming broken.toml, got {:?}",
            engine.profile_warnings()
        );

        // `MorpheusEngine::open` (same workspace/state) also succeeds and warns.
        let direct = MorpheusEngine::open(&workspace, "host-a", "tab-2").unwrap();
        assert!(direct.profile("custom_valid").is_ok());
        assert!(direct
            .profile_warnings()
            .iter()
            .any(|w| w.contains("broken.toml")));

        // 2) Authoritative `.morpheus/profiles/.initialized` with only a broken TOML
        //    falls back to default profiles without bricking startup.
        let auth_ws = crate::test_support::temp_dir("engine-corrupt-auth-ws");
        let auth_state = crate::test_support::temp_dir("engine-corrupt-auth-state");
        crate::trust::trust_workspace_for_test(&auth_ws);
        let auth_prof_dir = auth_ws.join(".morpheus").join("profiles");
        std::fs::create_dir_all(&auth_prof_dir).unwrap();
        std::fs::write(auth_prof_dir.join(PROFILES_INITIALIZED_MARKER), b"").unwrap();
        std::fs::write(auth_prof_dir.join("broken.toml"), "invalid = = toml").unwrap();

        let auth_engine =
            MorpheusEngine::open_with_state_dir(&auth_ws, &auth_state, "host-a", "tab-1").unwrap();
        assert!(auth_engine.profile("implementer").is_ok());
        assert!(auth_engine
            .profile_warnings()
            .iter()
            .any(|w| w.contains("broken.toml")));

        let _ = std::fs::remove_dir_all(&workspace);
        let _ = std::fs::remove_dir_all(&state);
        let _ = std::fs::remove_dir_all(&auth_ws);
        let _ = std::fs::remove_dir_all(&auth_state);
    }
}
