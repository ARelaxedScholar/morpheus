//! Diffable orchestrator roster.
//!
//! One source of truth, two views. The roster lives in TOML so a change to the
//! team is a reviewable diff:
//!
//! - `<workspace>/.morpheus/team.toml` — project policy, wins on conflict.
//! - `~/.config/morpheus/team.toml` — personal defaults, fills empty slots.
//!
//! The TUI may edit either file, but it never keeps a second copy of the roster
//! in `prefs.json`; profiles remain the fallback for slots left empty.
//!
//! Workspace configs can name an executable, so they are trusted only after the
//! workspace itself is trusted. An untrusted workspace file is ignored (not
//! parsed) and reported through [`TeamLoad::workspace_ignored_untrusted`] so the
//! TUI can explain why the roster it sees is not the one on disk.

use crate::adapters::adapter_for;
use crate::error::{Result, RuntimeError};
use crate::trust::is_workspace_trusted;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// File name used in both the user config dir and `<workspace>/.morpheus/`.
pub const TEAM_FILE_NAME: &str = "team.toml";

/// One bound slot: which harness/model should run that role.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamMember {
    pub harness: String,
    pub model: String,
    /// `lower` or `frontier`; optional because it is derived from the model
    /// when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_tier: Option<String>,
    /// BYOK provider for the built-in loop; ignored by external harnesses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Optional OpenAI-compatible endpoint URL override for the built-in loop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Optional API key env var override for the built-in loop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
}

impl TeamMember {
    pub fn label(&self) -> String {
        format!("{}/{}", self.harness, self.model)
    }

    /// Trimmed non-empty `base_url` override, if configured.
    pub fn trimmed_base_url(&self) -> Option<&str> {
        self.base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Trimmed non-empty `api_key_env` override, if configured.
    pub fn trimmed_api_key_env(&self) -> Option<&str> {
        self.api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Return `(provider, base_url, api_key_env)` trimmed non-empty overrides
    /// so callers can build provider configs for `[smol]` / `[slow]` / `[advisor]`.
    pub fn provider_overrides(&self) -> (Option<&str>, Option<&str>, Option<&str>) {
        (
            self.provider
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            self.trimmed_base_url(),
            self.trimmed_api_key_env(),
        )
    }
}

/// Wire representation of `team.toml`, storing both core orchestrator slots
/// (`supervisor`, `implementer`, `reviewer`) and optional intent roles
/// (`smol`, `slow`, `commit`, `advisor`) in a single file while still rejecting
/// unknown top-level keys.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TeamFileWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    supervisor: Option<TeamMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    implementer: Option<TeamMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reviewer: Option<TeamMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    smol: Option<TeamMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    slow: Option<TeamMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    commit: Option<TeamMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    advisor: Option<TeamMember>,
}

impl TeamFileWire {
    fn from_parts(team: &TeamConfig, roles: &IntentRolesConfig) -> Self {
        Self {
            supervisor: team.supervisor.clone(),
            implementer: team.implementer.clone(),
            reviewer: team.reviewer.clone(),
            smol: roles.smol.clone(),
            slow: roles.slow.clone(),
            commit: roles.commit.clone(),
            advisor: roles.advisor.clone(),
        }
    }

    fn into_parts(self) -> (TeamConfig, IntentRolesConfig) {
        (
            TeamConfig {
                supervisor: self.supervisor,
                implementer: self.implementer,
                reviewer: self.reviewer,
            },
            IntentRolesConfig {
                smol: self.smol,
                slow: self.slow,
                commit: self.commit,
                advisor: self.advisor,
            },
        )
    }

    fn from_toml(text: &str) -> Result<Self> {
        toml::from_str(text).map_err(|e| RuntimeError::InvalidProfile(format!("team config: {e}")))
    }

    fn to_toml(&self) -> Result<String> {
        toml::to_string_pretty(self)
            .map_err(|e| RuntimeError::InvalidProfile(format!("serialize team config: {e}")))
    }
}

fn validate_member(slot_name: &str, member: &TeamMember, warnings: &mut Vec<String>) {
    if member.harness.trim().is_empty() {
        warnings.push(format!("{slot_name}: harness is empty"));
    } else if adapter_for(&member.harness).is_err() {
        warnings.push(format!("{slot_name}: unknown harness {:?}", member.harness));
    }
    if member.model.trim().is_empty() {
        warnings.push(format!("{slot_name}: model is empty"));
    }
    if let Some(tier) = member.model_tier.as_deref() {
        if tier != "lower" && tier != "frontier" {
            warnings.push(format!(
                "{slot_name}: model_tier must be 'lower' or 'frontier', got {tier:?}"
            ));
        }
    }
}

/// The roster. Fixed slots for now; an ordered list is a later change once a
/// consumer (the wrapper pipeline) actually needs more than one reviewer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TeamConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor: Option<TeamMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub implementer: Option<TeamMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<TeamMember>,
}

/// Which slot a caller refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamSlot {
    Supervisor,
    Implementer,
    Reviewer,
}

impl TeamSlot {
    pub const ALL: [TeamSlot; 3] = [
        TeamSlot::Supervisor,
        TeamSlot::Implementer,
        TeamSlot::Reviewer,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            TeamSlot::Supervisor => "supervisor",
            TeamSlot::Implementer => "implementer",
            TeamSlot::Reviewer => "reviewer",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "supervisor" | "orchestrator" => Some(TeamSlot::Supervisor),
            "implementer" => Some(TeamSlot::Implementer),
            "reviewer" => Some(TeamSlot::Reviewer),
            _ => None,
        }
    }
}

impl TeamConfig {
    pub fn member(&self, slot: TeamSlot) -> Option<&TeamMember> {
        match slot {
            TeamSlot::Supervisor => self.supervisor.as_ref(),
            TeamSlot::Implementer => self.implementer.as_ref(),
            TeamSlot::Reviewer => self.reviewer.as_ref(),
        }
    }

    pub fn set_member(&mut self, slot: TeamSlot, member: Option<TeamMember>) {
        match slot {
            TeamSlot::Supervisor => self.supervisor = member,
            TeamSlot::Implementer => self.implementer = member,
            TeamSlot::Reviewer => self.reviewer = member,
        }
    }

    pub fn configured_count(&self) -> usize {
        TeamSlot::ALL
            .iter()
            .filter(|slot| self.member(**slot).is_some())
            .count()
    }

    pub fn is_empty(&self) -> bool {
        self.configured_count() == 0
    }

    /// Delegation needs both workers; the supervisor slot only says which model
    /// synthesizes.
    pub fn delegation_active(&self) -> bool {
        self.implementer.is_some() && self.reviewer.is_some()
    }

    /// Fill empty slots from `fallback` (usually the user layer or profiles).
    /// Existing values win; nothing is overwritten.
    pub fn fill_missing_from(&mut self, fallback: &TeamConfig) {
        for slot in TeamSlot::ALL {
            if self.member(slot).is_none() {
                self.set_member(slot, fallback.member(slot).cloned());
            }
        }
    }

    pub fn to_toml(&self) -> Result<String> {
        toml::to_string_pretty(self)
            .map_err(|e| RuntimeError::InvalidProfile(format!("serialize team config: {e}")))
    }

    pub fn from_toml(text: &str) -> Result<Self> {
        Ok(TeamFileWire::from_toml(text)?.into_parts().0)
    }

    /// Non-fatal problems a TUI should show inline instead of discovering at
    /// dispatch time.
    pub fn validate(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        for slot in TeamSlot::ALL {
            let Some(member) = self.member(slot) else {
                continue;
            };
            validate_member(slot.as_str(), member, &mut warnings);
        }
        warnings
    }
}

/// Optional intent model roles stored alongside core slots in `team.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentRolesConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smol: Option<TeamMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slow: Option<TeamMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<TeamMember>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advisor: Option<TeamMember>,
}

/// Which intent role a caller refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntentRole {
    Smol,
    Slow,
    Commit,
    Advisor,
}

impl IntentRole {
    pub const ALL: [IntentRole; 4] = [
        IntentRole::Smol,
        IntentRole::Slow,
        IntentRole::Commit,
        IntentRole::Advisor,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            IntentRole::Smol => "smol",
            IntentRole::Slow => "slow",
            IntentRole::Commit => "commit",
            IntentRole::Advisor => "advisor",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "smol" => Some(IntentRole::Smol),
            "slow" => Some(IntentRole::Slow),
            "commit" => Some(IntentRole::Commit),
            "advisor" => Some(IntentRole::Advisor),
            _ => None,
        }
    }
}

impl IntentRolesConfig {
    pub fn member(&self, role: IntentRole) -> Option<&TeamMember> {
        match role {
            IntentRole::Smol => self.smol.as_ref(),
            IntentRole::Slow => self.slow.as_ref(),
            IntentRole::Commit => self.commit.as_ref(),
            IntentRole::Advisor => self.advisor.as_ref(),
        }
    }

    pub fn set_member(&mut self, role: IntentRole, member: Option<TeamMember>) {
        match role {
            IntentRole::Smol => self.smol = member,
            IntentRole::Slow => self.slow = member,
            IntentRole::Commit => self.commit = member,
            IntentRole::Advisor => self.advisor = member,
        }
    }

    pub fn configured_count(&self) -> usize {
        IntentRole::ALL
            .iter()
            .filter(|role| self.member(**role).is_some())
            .count()
    }

    pub fn is_empty(&self) -> bool {
        self.configured_count() == 0
    }

    /// Fill empty intent roles from `fallback` (usually the user layer).
    /// Existing values win; nothing is overwritten.
    pub fn fill_missing_from(&mut self, fallback: &IntentRolesConfig) {
        for role in IntentRole::ALL {
            if self.member(role).is_none() {
                self.set_member(role, fallback.member(role).cloned());
            }
        }
    }

    /// Non-fatal problems a TUI should show inline instead of discovering at
    /// dispatch time.
    pub fn validate(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        for role in IntentRole::ALL {
            let Some(member) = self.member(role) else {
                continue;
            };
            validate_member(role.as_str(), member, &mut warnings);
        }
        warnings
    }

    /// Resolve an intent role binding for a magic thinking-effort keyword:
    /// `"high"` (e.g. `ultrathink`) -> `slow`, `"low"` (e.g. `chillax`) -> `smol`.
    pub fn resolve_for_magic(&self, effort: &str) -> Option<&TeamMember> {
        match effort.trim().to_ascii_lowercase().as_str() {
            "high" => self.slow.as_ref(),
            "low" => self.smol.as_ref(),
            _ => None,
        }
    }

    /// Return the matched intent-role [`TeamMember`] for a 1-turn magic
    /// thinking-effort override when the slot targets the same canonical harness
    /// and a compatible provider.
    pub fn resolve_magic_override(
        &self,
        effort: &str,
        harness: &str,
        provider: Option<&str>,
    ) -> Option<&TeamMember> {
        let member = self.resolve_for_magic(effort)?;
        if canonical_harness_name(&member.harness) != canonical_harness_name(harness) {
            return None;
        }
        let model = member.model.trim();
        if model.is_empty() {
            return None;
        }
        let member_provider = member
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let active_provider = provider.map(str::trim).filter(|s| !s.is_empty());
        if let Some(active) = active_provider {
            let canon_active = canonical_provider_name(active);
            if let Some(mp) = member_provider {
                let canon_member = canonical_provider_name(mp);
                if canon_member != canon_active {
                    return None;
                }
                if is_single_vendor_provider(&canon_member) {
                    if let Some(required_family) = infer_model_provider_family(model) {
                        if required_family != canon_member {
                            return None;
                        }
                    }
                }
            } else if is_single_vendor_provider(&canon_active) {
                if let Some(required_family) = infer_model_provider_family(model) {
                    if required_family != canon_active {
                        return None;
                    }
                }
            }
        } else if let Some(mp) = member_provider {
            let canon_member = canonical_provider_name(mp);
            if is_single_vendor_provider(&canon_member) {
                if let Some(required_family) = infer_model_provider_family(model) {
                    if required_family != canon_member {
                        return None;
                    }
                }
            }
        }
        Some(member)
    }

    /// Return a 1-turn model override from an intent role (`slow` / `smol`) when
    /// the operator bound that slot to the same harness (and provider, when set).
    pub fn resolve_magic_model_override(
        &self,
        effort: &str,
        harness: &str,
        provider: Option<&str>,
    ) -> Option<&str> {
        self.resolve_magic_override(effort, harness, provider)
            .map(|member| member.model.trim())
            .filter(|model| !model.is_empty())
    }

    /// Return the `[advisor]` intent-role [`TeamMember`] when it targets the
    /// same canonical harness (or leaves `harness` empty) and its model is
    /// compatible with the effective provider (explicit `member.provider` or
    /// `active_provider` when `member.provider` is omitted).
    pub fn resolve_advisor_override(
        &self,
        active_harness: &str,
        active_provider: &str,
    ) -> Option<&TeamMember> {
        let member = self.advisor.as_ref()?;
        let member_harness = member.harness.trim();
        if !member_harness.is_empty()
            && canonical_harness_name(member_harness) != canonical_harness_name(active_harness)
        {
            return None;
        }
        let model = member.model.trim();
        if model.is_empty() {
            return None;
        }
        let canon_provider = member
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(canonical_provider_name)
            .or_else(|| {
                let active = active_provider.trim();
                (!active.is_empty()).then(|| canonical_provider_name(active))
            });
        if let Some(canon_provider) = canon_provider {
            if is_single_vendor_provider(&canon_provider) {
                if let Some(required_family) = infer_model_provider_family(model) {
                    if required_family != canon_provider {
                        return None;
                    }
                }
            }
        }
        Some(member)
    }

    pub fn to_toml(&self) -> Result<String> {
        toml::to_string_pretty(self)
            .map_err(|e| RuntimeError::InvalidProfile(format!("serialize intent roles: {e}")))
    }

    pub fn from_toml(text: &str) -> Result<Self> {
        Ok(TeamFileWire::from_toml(text)?.into_parts().1)
    }
}

fn canonical_harness_name(raw: &str) -> String {
    let trimmed = raw.trim();
    adapter_for(trimmed)
        .map(|spec| spec.name.to_string())
        .unwrap_or_else(|_| trimmed.to_ascii_lowercase())
}

pub fn canonical_provider_name(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "google" | "gemini" | "gemini-openai" => return "gemini-openai".to_string(),
        "claude" | "anthropic" => return "anthropic".to_string(),
        "grok" | "xai" => return "xai".to_string(),
        _ => {}
    }
    crate::providers::ProviderConfig::resolve(&lower, None)
        .map(|cfg| cfg.name)
        .unwrap_or(lower)
}

fn is_single_vendor_provider(canon_provider: &str) -> bool {
    matches!(
        canon_provider,
        "anthropic" | "openai" | "gemini-openai" | "deepseek" | "xai" | "mistral"
    )
}

fn infer_model_provider_family(model: &str) -> Option<&'static str> {
    let lower = model.trim().to_ascii_lowercase();
    if lower.starts_with("anthropic/") {
        return Some("anthropic");
    }
    if lower.starts_with("openai/") {
        return Some("openai");
    }
    if lower.starts_with("google/") || lower.starts_with("gemini/") {
        return Some("gemini-openai");
    }
    if lower.starts_with("deepseek/") {
        return Some("deepseek");
    }
    if lower.starts_with("xai/") || lower.starts_with("x-ai/") {
        return Some("xai");
    }
    if lower.starts_with("mistral/") || lower.starts_with("mistralai/") {
        return Some("mistral");
    }
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if base.starts_with("claude") {
        Some("anthropic")
    } else if base.starts_with("gpt-")
        || base.starts_with("o1")
        || base.starts_with("o3")
        || base.starts_with("o4")
        || base.starts_with("chatgpt-")
    {
        Some("openai")
    } else if base.starts_with("gemini") {
        Some("gemini-openai")
    } else if base.starts_with("deepseek") {
        Some("deepseek")
    } else if base.starts_with("grok") {
        Some("xai")
    } else if base.starts_with("mistral")
        || base.starts_with("codestral")
        || base.starts_with("pixtral")
        || base.starts_with("ministral")
        || base.starts_with("magistral")
    {
        Some("mistral")
    } else {
        None
    }
}

/// Derive the effective [`morpheus_core::ModelTier`] for a magic-effort intent
/// role override (`[slow]` / `[smol]`).
pub fn resolve_magic_tier(member: &TeamMember, effort: &str) -> morpheus_core::ModelTier {
    if let Some(raw) = member
        .model_tier
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if raw.eq_ignore_ascii_case("lower") {
            return morpheus_core::ModelTier::Lower;
        }
        if raw.eq_ignore_ascii_case("frontier") {
            return morpheus_core::ModelTier::Frontier;
        }
    }
    let inferred = crate::models::infer_model_tier(member.model.trim());
    if inferred == morpheus_core::ModelTier::Lower {
        return morpheus_core::ModelTier::Lower;
    }
    if effort.trim().eq_ignore_ascii_case("low") {
        morpheus_core::ModelTier::Lower
    } else {
        inferred
    }
}

/// Outcome of [`load`], including why a workspace file may have been ignored.
#[derive(Debug, Clone, Default)]
pub struct TeamLoad {
    pub config: TeamConfig,
    /// A `<workspace>/.morpheus/team.toml` exists but the workspace is not
    /// trusted, so it was not read. The TUI should say so instead of silently
    /// showing the user layer.
    pub workspace_ignored_untrusted: bool,
}

/// Outcome of [`load_intent_roles`], including why a workspace file may have
/// been ignored.
#[derive(Debug, Clone, Default)]
pub struct IntentRolesLoad {
    pub roles: IntentRolesConfig,
    pub workspace_ignored_untrusted: bool,
}

/// `~/.config/morpheus/team.toml` (honours `XDG_CONFIG_HOME`).
pub fn user_team_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("morpheus").join(TEAM_FILE_NAME));
        }
    }
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".config")
                .join("morpheus")
                .join(TEAM_FILE_NAME)
        })
}

/// `<workspace>/.morpheus/team.toml`.
pub fn workspace_team_path(workspace: impl AsRef<Path>) -> PathBuf {
    workspace.as_ref().join(".morpheus").join(TEAM_FILE_NAME)
}

/// Load the effective roster: user defaults, then trusted workspace overrides.
pub fn load(workspace: impl AsRef<Path>) -> Result<TeamLoad> {
    let workspace = workspace.as_ref();
    let ws_path = workspace_team_path(workspace);
    let trusted = if ws_path.is_file() {
        is_workspace_trusted(workspace)
    } else {
        false
    };
    load_from_paths(user_team_path().as_deref(), Some(&ws_path), trusted)
}

/// Load the effective intent roles: user defaults, then trusted workspace
/// overrides, from the same `team.toml` files as [`load`].
pub fn load_intent_roles(workspace: impl AsRef<Path>) -> Result<IntentRolesLoad> {
    let workspace = workspace.as_ref();
    let ws_path = workspace_team_path(workspace);
    let trusted = if ws_path.is_file() {
        is_workspace_trusted(workspace)
    } else {
        false
    };
    load_intent_roles_from_paths(user_team_path().as_deref(), Some(&ws_path), trusted)
}

/// Testable core of [`load`]. A relative or missing path is treated as absent.
fn load_from_paths(
    user_path: Option<&Path>,
    workspace_path: Option<&Path>,
    workspace_trusted: bool,
) -> Result<TeamLoad> {
    let user = read_config(user_path)?;
    let mut load = TeamLoad {
        config: user,
        workspace_ignored_untrusted: false,
    };
    let Some(ws_path) = workspace_path else {
        return Ok(load);
    };
    if !ws_path.is_file() {
        return Ok(load);
    }
    if !workspace_trusted {
        load.workspace_ignored_untrusted = true;
        return Ok(load);
    }
    let workspace = read_config(Some(ws_path))?;
    // Workspace is project policy: it wins slot-by-slot, and the user layer
    // only fills slots the project left empty.
    let mut config = workspace;
    config.fill_missing_from(&load.config);
    load.config = config;
    Ok(load)
}

/// Testable core of [`load_intent_roles`].
fn load_intent_roles_from_paths(
    user_path: Option<&Path>,
    workspace_path: Option<&Path>,
    workspace_trusted: bool,
) -> Result<IntentRolesLoad> {
    let user = read_intent_roles(user_path)?;
    let mut load = IntentRolesLoad {
        roles: user,
        workspace_ignored_untrusted: false,
    };
    let Some(ws_path) = workspace_path else {
        return Ok(load);
    };
    if !ws_path.is_file() {
        return Ok(load);
    }
    if !workspace_trusted {
        load.workspace_ignored_untrusted = true;
        return Ok(load);
    }
    let workspace = read_intent_roles(Some(ws_path))?;
    let mut roles = workspace;
    roles.fill_missing_from(&load.roles);
    load.roles = roles;
    Ok(load)
}

fn read_wire(path: Option<&Path>) -> Result<TeamFileWire> {
    let Some(path) = path.filter(|path| path.is_file()) else {
        return Ok(TeamFileWire::default());
    };
    let text = std::fs::read_to_string(path)?;
    TeamFileWire::from_toml(&text).map_err(|error| match error {
        RuntimeError::InvalidProfile(message) => {
            RuntimeError::InvalidProfile(format!("{}: {message}", path.display()))
        }
        other => other,
    })
}

fn read_config(path: Option<&Path>) -> Result<TeamConfig> {
    Ok(read_wire(path)?.into_parts().0)
}

fn read_intent_roles(path: Option<&Path>) -> Result<IntentRolesConfig> {
    Ok(read_wire(path)?.into_parts().1)
}

fn read_existing_parts(path: &Path) -> (TeamConfig, IntentRolesConfig) {
    if !path.is_file() {
        return (TeamConfig::default(), IntentRolesConfig::default());
    }
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| TeamFileWire::from_toml(&text).ok())
        .map(TeamFileWire::into_parts)
        .unwrap_or_default()
}

/// Write both core roster slots and intent roles to `path` atomically.
pub fn save_with_intent(path: &Path, team: &TeamConfig, roles: &IntentRolesConfig) -> Result<()> {
    let wire = TeamFileWire::from_parts(team, roles);
    atomic_write(path, wire.to_toml()?.as_bytes())
}

/// Write intent roles to `path` atomically while preserving any existing core
/// roster slots (`supervisor`, `implementer`, `reviewer`) in `path`.
pub fn save_intent_roles(path: &Path, roles: &IntentRolesConfig) -> Result<()> {
    let (existing_team, _) = read_existing_parts(path);
    save_with_intent(path, &existing_team, roles)
}

/// Write the workspace roster (creating `<workspace>/.morpheus/`), preserving
/// any existing intent roles in that file.
pub fn save_workspace(workspace: impl AsRef<Path>, config: &TeamConfig) -> Result<PathBuf> {
    let path = workspace_team_path(workspace);
    let (_, existing_roles) = read_existing_parts(&path);
    save_with_intent(&path, config, &existing_roles)?;
    Ok(path)
}

/// Write the user roster (creating `~/.config/morpheus/`), preserving any
/// existing intent roles in that file.
pub fn save_user(config: &TeamConfig) -> Result<PathBuf> {
    let path = user_team_path().ok_or_else(|| {
        RuntimeError::InvalidProfile(
            "cannot locate a config dir: set XDG_CONFIG_HOME or HOME".into(),
        )
    })?;
    let (_, existing_roles) = read_existing_parts(&path);
    save_with_intent(&path, config, &existing_roles)?;
    Ok(path)
}

/// Where a TUI edit should land: an existing trusted workspace file if present,
/// otherwise the user file. Creating workspace config silently is a side effect
/// the user did not ask for, so it only happens on an explicit promote.
pub fn save_target(workspace: impl AsRef<Path>) -> Result<PathBuf> {
    let workspace = workspace.as_ref();
    let ws_path = workspace_team_path(workspace);
    if ws_path.is_file() && is_workspace_trusted(workspace) {
        return Ok(ws_path);
    }
    user_team_path().ok_or_else(|| {
        RuntimeError::InvalidProfile(
            "cannot locate a config dir: set XDG_CONFIG_HOME or HOME".into(),
        )
    })
}

/// Copy the user roster (including any configured intent roles) into the
/// workspace so it becomes diffable. The caller is responsible for confirming
/// the workspace is trusted before invoking this.
pub fn promote_to_workspace(workspace: impl AsRef<Path>) -> Result<Option<PathBuf>> {
    promote_to_workspace_from(user_team_path().as_deref(), workspace.as_ref())
}

fn promote_to_workspace_from(
    user_path: Option<&Path>,
    workspace: &Path,
) -> Result<Option<PathBuf>> {
    let (user_team, user_roles) = read_wire(user_path)?.into_parts();
    if user_team.is_empty() && user_roles.is_empty() {
        return Ok(None);
    }
    let path = workspace_team_path(workspace);
    save_with_intent(&path, &user_team, &user_roles)?;
    Ok(Some(path))
}

/// Save an edit to the file that owns the roster: an existing trusted workspace
/// file, otherwise the user file. Never creates workspace config implicitly.
/// Preserves any existing intent roles (`smol`, `slow`, `commit`, `advisor`).
pub fn save(workspace: impl AsRef<Path>, config: &TeamConfig) -> Result<PathBuf> {
    let workspace = workspace.as_ref();
    let ws_path = workspace_team_path(workspace);
    if ws_path.is_file() && is_workspace_trusted(workspace) {
        save_workspace(workspace, config)
    } else {
        save_user(config)
    }
}

fn atomic_write(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("team.toml");
    let tmp = parent.join(format!(".{name}.tmp.{pid}.{seq}"));
    std::fs::write(&tmp, bytes)?;
    if let Err(error) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morpheus-team-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn member(harness: &str, model: &str) -> TeamMember {
        TeamMember {
            harness: harness.into(),
            model: model.into(),
            model_tier: None,
            provider: None,
            base_url: None,
            api_key_env: None,
        }
    }

    #[test]
    fn workspace_layer_wins_and_user_layer_fills_gaps() {
        let dir = temp_dir("precedence");
        let user_path = dir.join("user.toml");
        let ws_path = dir.join("workspace.toml");
        let user = TeamConfig {
            supervisor: None,
            implementer: Some(member("reasonix", "user-model")),
            reviewer: Some(member("pi", "user-reviewer")),
        };
        std::fs::write(&user_path, user.to_toml().unwrap()).unwrap();
        let ws = TeamConfig {
            supervisor: None,
            implementer: Some(member("morpheus", "ws-model")),
            reviewer: None,
        };
        std::fs::write(&ws_path, ws.to_toml().unwrap()).unwrap();

        let load = load_from_paths(Some(&user_path), Some(&ws_path), true).unwrap();
        assert_eq!(
            load.config.implementer.as_ref().unwrap().harness,
            "morpheus"
        );
        assert_eq!(
            load.config.reviewer.as_ref().unwrap().harness,
            "pi",
            "empty workspace slots fall back to the user layer"
        );
        assert!(!load.workspace_ignored_untrusted);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn untrusted_workspace_file_is_not_parsed() {
        let dir = temp_dir("untrusted");
        let ws_path = dir.join("team.toml");
        // Deliberately malformed: parsing it would be an error if it were read.
        std::fs::write(&ws_path, "this is not toml =").unwrap();
        let load = load_from_paths(None, Some(&ws_path), false).unwrap();
        assert!(load.config.is_empty());
        assert!(load.workspace_ignored_untrusted);
        let intent_load = load_intent_roles_from_paths(None, Some(&ws_path), false).unwrap();
        assert!(intent_load.roles.is_empty());
        assert!(intent_load.workspace_ignored_untrusted);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let error = TeamConfig::from_toml("[team]\nimplementor = 1\n").unwrap_err();
        assert!(matches!(error, RuntimeError::InvalidProfile(_)));
        let error =
            TeamConfig::from_toml("[implementer]\nharness = \"pi\"\nmodel = \"m\"\nslot = \"x\"\n")
                .unwrap_err();
        assert!(matches!(error, RuntimeError::InvalidProfile(_)));
        let error = IntentRolesConfig::from_toml("[team]\nsmol = 1\n").unwrap_err();
        assert!(matches!(error, RuntimeError::InvalidProfile(_)));
    }

    #[test]
    fn save_workspace_round_trips_and_creates_dot_morpheus() {
        let dir = temp_dir("roundtrip");
        let config = TeamConfig {
            supervisor: None,
            implementer: None,
            reviewer: Some(TeamMember {
                harness: "pi".into(),
                model: "deepseek-v4-flash".into(),
                model_tier: Some("lower".into()),
                provider: Some("deepseek".into()),
                base_url: None,
                api_key_env: None,
            }),
        };
        let path = save_workspace(&dir, &config).unwrap();
        assert_eq!(path, workspace_team_path(&dir));
        assert!(path.starts_with(dir.join(".morpheus")));
        let loaded = read_config(Some(&path)).unwrap();
        assert_eq!(loaded, config);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn validate_flags_unknown_harness_and_bad_tier() {
        let config = TeamConfig {
            supervisor: None,
            implementer: Some(TeamMember {
                harness: "definitely-not-a-harness".into(),
                model: "m".into(),
                model_tier: Some("middle".into()),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            reviewer: None,
        };
        let warnings = config.validate();
        assert!(warnings.iter().any(|w| w.contains("unknown harness")));
        assert!(warnings.iter().any(|w| w.contains("model_tier")));
    }

    #[test]
    fn delegation_needs_both_workers() {
        let mut config = TeamConfig {
            supervisor: None,
            implementer: Some(member("reasonix", "m")),
            reviewer: None,
        };
        assert!(!config.delegation_active());
        config.reviewer = Some(member("pi", "m"));
        assert!(config.delegation_active());
    }

    #[test]
    fn team_member_round_trips_base_url_and_api_key_env() {
        let config = TeamConfig {
            supervisor: None,
            implementer: Some(TeamMember {
                harness: "morpheus".into(),
                model: "qwen2.5-coder:32b".into(),
                model_tier: Some("frontier".into()),
                provider: Some("ollama".into()),
                base_url: Some("http://192.168.1.20:11434/v1".into()),
                api_key_env: Some("CUSTOM_LOCAL_KEY".into()),
            }),
            reviewer: None,
        };
        let encoded = config.to_toml().unwrap();
        assert!(encoded.contains("base_url = \"http://192.168.1.20:11434/v1\""));
        assert!(encoded.contains("api_key_env = \"CUSTOM_LOCAL_KEY\""));
        let decoded = TeamConfig::from_toml(&encoded).unwrap();
        assert_eq!(decoded, config);
    }

    #[test]
    fn intent_roles_toml_roundtrip_validation_and_fill_missing() {
        let mut ws = IntentRolesConfig {
            slow: Some(member("morpheus", "claude-opus-4-6")),
            commit: Some(member("morpheus", "claude-haiku-4-5")),
            ..IntentRolesConfig::default()
        };
        let user = IntentRolesConfig {
            smol: Some(member("morpheus", "gpt-5-mini")),
            slow: Some(member("morpheus", "user-slow-ignored")),
            advisor: Some(member("claude", "claude-opus-4-6")),
            ..IntentRolesConfig::default()
        };
        ws.fill_missing_from(&user);
        assert_eq!(ws.slow.as_ref().unwrap().model, "claude-opus-4-6");
        assert_eq!(ws.smol.as_ref().unwrap().model, "gpt-5-mini");
        assert_eq!(ws.commit.as_ref().unwrap().model, "claude-haiku-4-5");
        assert_eq!(ws.advisor.as_ref().unwrap().harness, "claude");
        assert_eq!(ws.configured_count(), 4);

        let encoded = ws.to_toml().unwrap();
        let decoded = IntentRolesConfig::from_toml(&encoded).unwrap();
        assert_eq!(decoded, ws);
        assert!(decoded.validate().is_empty());

        // Core TeamConfig::from_toml tolerates intent role sections in the same file.
        let core_from_intent_toml = TeamConfig::from_toml(&encoded).unwrap();
        assert!(core_from_intent_toml.is_empty());
        assert!(!core_from_intent_toml.delegation_active());

        let bad = IntentRolesConfig {
            smol: Some(TeamMember {
                harness: "no-such-harness".into(),
                model: "".into(),
                model_tier: Some("invalid".into()),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            ..IntentRolesConfig::default()
        };
        let warnings = bad.validate();
        assert!(warnings.iter().any(|w| w.contains("smol: unknown harness")));
        assert!(warnings.iter().any(|w| w.contains("smol: model is empty")));
        assert!(warnings.iter().any(|w| w.contains("smol: model_tier")));
    }

    #[test]
    fn shared_team_file_preserves_both_core_and_intent_sections() {
        let dir = temp_dir("shared-file");
        let team = TeamConfig {
            supervisor: Some(member("morpheus", "claude-sonnet-4-5")),
            implementer: Some(member("reasonix", "deepseek-v4")),
            reviewer: None,
        };
        let roles = IntentRolesConfig {
            smol: Some(member("morpheus", "gpt-5-mini")),
            slow: Some(member("morpheus", "o3")),
            commit: None,
            advisor: None,
        };
        let ws_path = workspace_team_path(&dir);
        save_with_intent(&ws_path, &team, &roles).unwrap();

        // Updating core slots via save_workspace preserves existing intent roles.
        let updated_team = TeamConfig {
            reviewer: Some(member("pi", "gpt-5")),
            ..team.clone()
        };
        save_workspace(&dir, &updated_team).unwrap();
        assert_eq!(read_config(Some(&ws_path)).unwrap(), updated_team);
        assert_eq!(read_intent_roles(Some(&ws_path)).unwrap(), roles);

        // Updating intent roles via save_intent_roles preserves existing core slots.
        let updated_roles = IntentRolesConfig {
            commit: Some(member("morpheus", "claude-haiku-4-5")),
            ..roles.clone()
        };
        save_intent_roles(&ws_path, &updated_roles).unwrap();
        assert_eq!(read_config(Some(&ws_path)).unwrap(), updated_team);
        assert_eq!(read_intent_roles(Some(&ws_path)).unwrap(), updated_roles);

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn team_slot_and_intent_role_parse() {
        assert_eq!(TeamSlot::ALL.len(), 3);
        assert_eq!(TeamSlot::parse("supervisor"), Some(TeamSlot::Supervisor));
        assert_eq!(TeamSlot::parse("ORCHESTRATOR"), Some(TeamSlot::Supervisor));
        assert_eq!(TeamSlot::parse("implementer"), Some(TeamSlot::Implementer));
        assert_eq!(TeamSlot::parse("reviewer"), Some(TeamSlot::Reviewer));
        assert_eq!(TeamSlot::parse("smol"), None);
        assert_eq!(TeamSlot::parse("unknown"), None);

        assert_eq!(IntentRole::ALL.len(), 4);
        assert_eq!(IntentRole::parse("smol"), Some(IntentRole::Smol));
        assert_eq!(IntentRole::parse("SLOW"), Some(IntentRole::Slow));
        assert_eq!(IntentRole::parse("commit"), Some(IntentRole::Commit));
        assert_eq!(IntentRole::parse("advisor"), Some(IntentRole::Advisor));
        assert_eq!(IntentRole::parse("supervisor"), None);
        assert_eq!(IntentRole::parse("unknown"), None);
    }

    #[test]
    fn resolve_for_magic_and_model_override() {
        let roles = IntentRolesConfig {
            smol: Some(TeamMember {
                harness: "morpheus".into(),
                model: "gpt-5-mini".into(),
                model_tier: Some("lower".into()),
                provider: Some("openai".into()),
                base_url: None,
                api_key_env: None,
            }),
            slow: Some(TeamMember {
                harness: "morpheus".into(),
                model: "o3".into(),
                model_tier: Some("frontier".into()),
                provider: Some("openai".into()),
                base_url: None,
                api_key_env: None,
            }),
            ..IntentRolesConfig::default()
        };
        assert_eq!(
            roles.resolve_for_magic("high").map(|m| m.model.as_str()),
            Some("o3")
        );
        assert_eq!(
            roles.resolve_for_magic("low").map(|m| m.model.as_str()),
            Some("gpt-5-mini")
        );
        assert_eq!(roles.resolve_for_magic("medium"), None);
        assert_eq!(
            roles.resolve_magic_model_override("high", "morpheus", Some("openai")),
            Some("o3")
        );
        assert_eq!(
            roles.resolve_magic_model_override("low", "morpheus", Some("openai")),
            Some("gpt-5-mini")
        );
        assert_eq!(
            roles.resolve_magic_model_override("high", "claude", Some("openai")),
            None,
            "mismatched harness must not override"
        );
        assert_eq!(
            roles.resolve_magic_model_override("high", "morpheus", Some("anthropic")),
            None,
            "mismatched provider must not override"
        );
    }

    #[test]
    fn resolve_magic_override_canonicalizes_harness_and_blocks_cross_provider_model() {
        let roles = IntentRolesConfig {
            slow: Some(TeamMember {
                harness: "builtin".into(),
                model: "claude-opus-4-6".into(),
                model_tier: Some("frontier".into()),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            smol: Some(TeamMember {
                harness: "builtin".into(),
                model: "custom-tiny-v1".into(),
                model_tier: None,
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            ..IntentRolesConfig::default()
        };

        // Harness alias "builtin" must match canonical "morpheus".
        let slow = roles
            .resolve_magic_override("high", "morpheus", Some("anthropic"))
            .expect("builtin alias should match morpheus on anthropic");
        assert_eq!(slow.model, "claude-opus-4-6");
        assert_eq!(
            resolve_magic_tier(slow, "high"),
            morpheus_core::ModelTier::Frontier
        );

        // Omitted provider with claude-* model must be rejected when active provider is openai.
        assert!(
            roles
                .resolve_magic_override("high", "morpheus", Some("openai"))
                .is_none(),
            "claude-opus-4-6 with omitted provider must not override an openai session"
        );
        assert!(roles
            .resolve_magic_model_override("high", "morpheus", Some("openai"))
            .is_none());

        // Unknown model in [smol] without explicit model_tier defaults to Lower for low effort.
        let smol = roles
            .resolve_magic_override("low", "morpheus", Some("openai"))
            .expect("unknown model without provider mismatch should match");
        assert_eq!(
            resolve_magic_tier(smol, "low"),
            morpheus_core::ModelTier::Lower
        );
    }

    #[test]
    fn resolve_magic_override_canonicalizes_providers_and_all_single_vendor_families() {
        for foreign_model in ["deepseek-reasoner", "grok-3", "mistral-large-latest"] {
            let roles = IntentRolesConfig {
                slow: Some(TeamMember {
                    harness: "morpheus".into(),
                    model: foreign_model.into(),
                    model_tier: None,
                    provider: None,
                    base_url: None,
                    api_key_env: None,
                }),
                ..IntentRolesConfig::default()
            };
            assert!(
                roles
                    .resolve_magic_override("high", "morpheus", Some("anthropic"))
                    .is_none(),
                "{foreign_model} must be rejected when active provider is anthropic"
            );
        }

        // gemini-4-neon with provider: None and provider: Some("gemini") accepted on Some("gemini-openai").
        let gemini_none = IntentRolesConfig {
            slow: Some(TeamMember {
                harness: "morpheus".into(),
                model: "gemini-4-neon".into(),
                model_tier: Some("frontier".into()),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            ..IntentRolesConfig::default()
        };
        assert_eq!(
            gemini_none.resolve_magic_model_override("high", "morpheus", Some("gemini-openai")),
            Some("gemini-4-neon")
        );

        let gemini_alias = IntentRolesConfig {
            slow: Some(TeamMember {
                harness: "morpheus".into(),
                model: "gemini-4-neon".into(),
                model_tier: Some("frontier".into()),
                provider: Some("gemini".into()),
                base_url: None,
                api_key_env: None,
            }),
            ..IntentRolesConfig::default()
        };
        assert_eq!(
            gemini_alias.resolve_magic_model_override("high", "morpheus", Some("gemini-openai")),
            Some("gemini-4-neon")
        );
        assert_eq!(
            gemini_alias.resolve_magic_model_override("high", "morpheus", Some("google")),
            Some("gemini-4-neon")
        );
    }

    #[test]
    fn resolve_advisor_override_canonicalizes_harness_and_blocks_cross_provider_mismatch() {
        // 1. Cross-provider mismatch with omitted provider must be rejected:
        //    `[advisor] harness = "morpheus", model = "gpt-5"` must NOT be sent to `anthropic`.
        let mismatched = IntentRolesConfig {
            advisor: Some(TeamMember {
                harness: "morpheus".into(),
                model: "gpt-5".into(),
                model_tier: None,
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            ..IntentRolesConfig::default()
        };
        assert!(
            mismatched
                .resolve_advisor_override("morpheus", "anthropic")
                .is_none(),
            "gpt-5 without provider must not be routed to anthropic"
        );
        assert_eq!(
            mismatched
                .resolve_advisor_override("morpheus", "openai")
                .map(|m| m.model.as_str()),
            Some("gpt-5")
        );

        // 2. Harness alias "builtin" must canonicalize to "morpheus" and be accepted.
        let builtin_alias = IntentRolesConfig {
            advisor: Some(TeamMember {
                harness: "builtin".into(),
                model: "claude-haiku-4-5".into(),
                model_tier: None,
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            ..IntentRolesConfig::default()
        };
        assert_eq!(
            builtin_alias
                .resolve_advisor_override("morpheus", "anthropic")
                .map(|m| m.model.as_str()),
            Some("claude-haiku-4-5")
        );
        assert!(builtin_alias
            .resolve_advisor_override("morpheus", "openai")
            .is_none());

        // 3. Explicit cross-provider advisor (e.g. openai/gpt-5-mini while active is anthropic)
        //    is allowed because the advisor builds its own provider client, while an internal
        //    mismatch (provider = "anthropic", model = "gpt-5") is rejected.
        let explicit_openai = IntentRolesConfig {
            advisor: Some(TeamMember {
                harness: "builtin".into(),
                model: "gpt-5-mini".into(),
                model_tier: None,
                provider: Some("openai".into()),
                base_url: None,
                api_key_env: None,
            }),
            ..IntentRolesConfig::default()
        };
        assert_eq!(
            explicit_openai
                .resolve_advisor_override("morpheus", "anthropic")
                .map(|m| m.model.as_str()),
            Some("gpt-5-mini")
        );

        let external_harness = IntentRolesConfig {
            advisor: Some(TeamMember {
                harness: "claude".into(),
                model: "claude-opus-4-6".into(),
                model_tier: None,
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            ..IntentRolesConfig::default()
        };
        assert!(
            external_harness
                .resolve_advisor_override("morpheus", "anthropic")
                .is_none(),
            "external harness advisor slot must not match morpheus"
        );
    }

    #[test]
    fn resolve_magic_override_rejects_explicit_provider_model_mismatch_and_canonicalizes_advisor() {
        // 1. Explicit provider="anthropic" + model="gpt-5" must be rejected even
        //    when active provider is also "anthropic" or omitted.
        let mismatched = IntentRolesConfig {
            slow: Some(TeamMember {
                harness: "morpheus".into(),
                model: "gpt-5".into(),
                model_tier: None,
                provider: Some("anthropic".into()),
                base_url: Some(" https://proxy.example/v1 ".into()),
                api_key_env: Some(" CUSTOM_KEY ".into()),
            }),
            ..IntentRolesConfig::default()
        };
        assert!(
            mismatched
                .resolve_magic_override("high", "morpheus", Some("anthropic"))
                .is_none(),
            "explicit provider=anthropic with model=gpt-5 must be rejected"
        );
        assert!(
            mismatched
                .resolve_magic_override("high", "morpheus", None)
                .is_none(),
            "explicit provider=anthropic with model=gpt-5 must be rejected even without active provider"
        );
        let member = mismatched.slow.as_ref().unwrap();
        assert_eq!(
            member.provider_overrides(),
            (
                Some("anthropic"),
                Some("https://proxy.example/v1"),
                Some("CUSTOM_KEY")
            )
        );

        // 2. Advisor provider alias canonicalization ("claude" -> "anthropic", "google" -> "gemini-openai").
        let alias_advisor = IntentRolesConfig {
            advisor: Some(TeamMember {
                harness: "morpheus".into(),
                model: "claude-haiku-4-5".into(),
                model_tier: None,
                provider: Some("claude".into()),
                base_url: None,
                api_key_env: None,
            }),
            ..IntentRolesConfig::default()
        };
        assert_eq!(
            alias_advisor
                .resolve_advisor_override("morpheus", "openai")
                .map(|m| m.model.as_str()),
            Some("claude-haiku-4-5")
        );
        let alias_mismatch = IntentRolesConfig {
            advisor: Some(TeamMember {
                harness: "morpheus".into(),
                model: "gpt-5-mini".into(),
                model_tier: None,
                provider: Some("claude".into()),
                base_url: None,
                api_key_env: None,
            }),
            ..IntentRolesConfig::default()
        };
        assert!(alias_mismatch
            .resolve_advisor_override("morpheus", "openai")
            .is_none());
    }

    #[test]
    fn promote_to_workspace_preserves_intent_roles_config() {
        let dir = crate::test_support::temp_dir("team-promote-intent");
        let user_path = dir.join("user").join(TEAM_FILE_NAME);
        let ws = dir.join("ws");
        std::fs::create_dir_all(&ws).unwrap();

        let team = TeamConfig {
            implementer: Some(TeamMember {
                harness: "morpheus".into(),
                model: "claude-sonnet-4-6".into(),
                ..TeamMember::default()
            }),
            ..TeamConfig::default()
        };
        let roles = IntentRolesConfig {
            smol: Some(TeamMember {
                harness: "morpheus".into(),
                model: "claude-haiku-4-5".into(),
                provider: Some("anthropic".into()),
                ..TeamMember::default()
            }),
            slow: Some(TeamMember {
                harness: "morpheus".into(),
                model: "claude-opus-4-6".into(),
                provider: Some("anthropic".into()),
                ..TeamMember::default()
            }),
            ..IntentRolesConfig::default()
        };
        save_with_intent(&user_path, &team, &roles).unwrap();

        let promoted = promote_to_workspace_from(Some(&user_path), &ws)
            .unwrap()
            .expect("promoted path");
        let (ws_team, ws_roles) = read_wire(Some(&promoted)).unwrap().into_parts();
        assert_eq!(ws_team, team);
        assert_eq!(ws_roles, roles);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
