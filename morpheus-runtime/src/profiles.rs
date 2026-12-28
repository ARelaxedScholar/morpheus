//! Declarative role profiles (`profiles/*.toml`).
//!
//! A role maps deterministically to `(harness, model, grant, policy_axes)`.
//! Named toolsets and prompt sections are mapped onto the core `u64` masks by a
//! fixed catalogue order, so the same TOML always produces the same bits.

use crate::error::{Result, RuntimeError};
use morpheus_core::{
    AdapterTier, BudgetMeterMode, EdgMode, FreehandMode, Grant, ModelTier, PolicyAxes, ReceiptsMode,
};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Fixed toolset catalogue. Bit `i` is the `i`-th entry.
pub const TOOLSETS: &[&str] = &[
    "terminal", "file", "web", "search", "memory", "marks", "dispatch", "mcp", "skills",
];

/// Fixed prompt-section catalogue. Bit `i` is the `i`-th entry.
pub const PROMPT_SECTIONS: &[&str] = &[
    "identity",
    "tool_contract",
    "safety",
    "workspace",
    "budget",
    "edg",
    "memory",
    "artifacts",
];

/// Fixed workspace catalogue. Bit `i` is the `i`-th entry.
pub const WORKSPACES: &[&str] = &[
    "repo_read",
    "repo_write",
    "tests",
    "docs",
    "artifacts",
    "remote",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileModelTier {
    Lower,
    Frontier,
}

impl From<ProfileModelTier> for ModelTier {
    fn from(tier: ProfileModelTier) -> Self {
        match tier {
            ProfileModelTier::Lower => ModelTier::Lower,
            ProfileModelTier::Frontier => ModelTier::Frontier,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileAdapterTier {
    WireOverlay,
    NativeCli,
}

impl From<ProfileAdapterTier> for AdapterTier {
    fn from(tier: ProfileAdapterTier) -> Self {
        match tier {
            ProfileAdapterTier::WireOverlay => AdapterTier::WireOverlay,
            ProfileAdapterTier::NativeCli => AdapterTier::NativeCli,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FreehandCfg {
    #[default]
    Off,
    On,
}

impl From<FreehandCfg> for FreehandMode {
    fn from(mode: FreehandCfg) -> Self {
        match mode {
            FreehandCfg::Off => FreehandMode::Off,
            FreehandCfg::On => FreehandMode::On,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptsCfg {
    #[default]
    Full,
    Handle,
}

impl From<ReceiptsCfg> for ReceiptsMode {
    fn from(mode: ReceiptsCfg) -> Self {
        match mode {
            ReceiptsCfg::Full => ReceiptsMode::Full,
            ReceiptsCfg::Handle => ReceiptsMode::Handle,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EdgCfg {
    #[default]
    Off,
    GdrCcs,
}

impl From<EdgCfg> for EdgMode {
    fn from(mode: EdgCfg) -> Self {
        match mode {
            EdgCfg::Off => EdgMode::Off,
            EdgCfg::GdrCcs => EdgMode::GdrCcs,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BudgetMeterCfg {
    #[default]
    Off,
    Visible,
}

impl From<BudgetMeterCfg> for BudgetMeterMode {
    fn from(mode: BudgetMeterCfg) -> Self {
        match mode {
            BudgetMeterCfg::Off => BudgetMeterMode::Off,
            BudgetMeterCfg::Visible => BudgetMeterMode::Visible,
        }
    }
}

/// Policy axes as written in a profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PolicyConfig {
    #[serde(default)]
    pub freehand: FreehandCfg,
    /// Empty means "use the role's top-level `toolsets`".
    #[serde(default)]
    pub toolsets: Vec<String>,
    /// Empty means "use the role's top-level `prompt_sections`".
    #[serde(default)]
    pub prompt_sections: Vec<String>,
    #[serde(default)]
    pub receipts: ReceiptsCfg,
    #[serde(default)]
    pub edg: EdgCfg,
    #[serde(default)]
    pub budget_meter: BudgetMeterCfg,
}

/// Declarative role profile (`profiles/<role>.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleProfile {
    pub role: String,
    pub harness: String,
    pub adapter_tier: ProfileAdapterTier,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    pub model: String,
    pub model_tier: ProfileModelTier,
    #[serde(default)]
    pub toolsets: Vec<String>,
    #[serde(default)]
    pub prompt_sections: Vec<String>,
    #[serde(default)]
    pub workspaces: Vec<String>,
    #[serde(default)]
    pub allow_freehand: bool,
    #[serde(default)]
    pub allow_handle_receipts: bool,
    #[serde(default)]
    pub allow_edg: bool,
    #[serde(default)]
    pub allow_budget_meter: bool,
    /// Optional per-turn output token cap override for the built-in loop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(default)]
    pub policy: PolicyConfig,
    #[serde(default)]
    pub barricade: bool,
    #[serde(default)]
    pub artifact_schema: Option<String>,
}

fn mask_from_names(kind: &'static str, catalogue: &[&str], names: &[String]) -> Result<u64> {
    let mut mask = 0u64;
    for name in names {
        let idx = catalogue
            .iter()
            .position(|candidate| *candidate == name)
            .ok_or_else(|| RuntimeError::UnknownName {
                kind,
                name: name.clone(),
            })?;
        mask |= 1u64 << idx;
    }
    Ok(mask)
}

fn names_from_mask(catalogue: &[&str], mask: u64) -> Vec<String> {
    catalogue
        .iter()
        .enumerate()
        .filter(|(idx, _)| (mask & (1u64 << idx)) != 0)
        .map(|(_, name)| (*name).to_string())
        .collect()
}

pub fn toolset_mask(names: &[String]) -> Result<u64> {
    mask_from_names("toolset", TOOLSETS, names)
}

pub fn prompt_section_mask(names: &[String]) -> Result<u64> {
    mask_from_names("prompt section", PROMPT_SECTIONS, names)
}

pub fn workspace_mask(names: &[String]) -> Result<u64> {
    mask_from_names("workspace", WORKSPACES, names)
}

pub fn toolset_names(mask: u64) -> Vec<String> {
    names_from_mask(TOOLSETS, mask)
}

pub fn prompt_section_names(mask: u64) -> Vec<String> {
    names_from_mask(PROMPT_SECTIONS, mask)
}

/// Whether one named prompt section is granted by `mask`. Allocation-free, so
/// the hot path can ask per section without building a Vec.
pub fn prompt_section_granted(mask: u64, name: &str) -> bool {
    PROMPT_SECTIONS
        .iter()
        .position(|candidate| *candidate == name)
        .map(|idx| (mask & (1u64 << idx)) != 0)
        .unwrap_or(false)
}

pub fn workspace_names(mask: u64) -> Vec<String> {
    names_from_mask(WORKSPACES, mask)
}

impl RoleProfile {
    /// A copy that can only read: `file`, `skills`, `memory`, and `marks`
    /// remain, every other toolset is dropped, and the only workspace is
    /// `repo_read` when the original profile had it. Freehand is disabled
    /// because that axis is the bash collapse. The caller still narrows the
    /// resulting declaration against the operator grant; this method only
    /// removes authority.
    pub fn read_only(&self) -> Self {
        const READ_TOOLSETS: &[&str] = &["file", "search", "skills", "memory", "marks"];
        let mut profile = self.clone();
        let toolsets: Vec<String> = self
            .effective_toolset_names()
            .iter()
            .filter(|toolset| READ_TOOLSETS.contains(&toolset.as_str()))
            .cloned()
            .collect();
        profile.toolsets = toolsets.clone();
        profile.policy.toolsets = toolsets;
        profile.workspaces = if self
            .workspaces
            .iter()
            .any(|workspace| workspace == "repo_read")
        {
            vec!["repo_read".to_string()]
        } else {
            Vec::new()
        };
        profile.policy.freehand = FreehandCfg::Off;
        profile.allow_freehand = false;
        profile
    }

    /// The effective toolset names: policy-level list wins when non-empty.
    pub fn effective_toolset_names(&self) -> &[String] {
        if self.policy.toolsets.is_empty() {
            &self.toolsets
        } else {
            &self.policy.toolsets
        }
    }

    /// The effective prompt-section names: policy-level list wins when non-empty.
    pub fn effective_prompt_section_names(&self) -> &[String] {
        if self.policy.prompt_sections.is_empty() {
            &self.prompt_sections
        } else {
            &self.policy.prompt_sections
        }
    }

    /// Deterministic core policy axes for this role.
    pub fn policy_axes(&self) -> Result<PolicyAxes> {
        Ok(PolicyAxes {
            freehand: self.policy.freehand.into(),
            toolsets: toolset_mask(self.effective_toolset_names())?,
            prompt_sections: prompt_section_mask(self.effective_prompt_section_names())?,
            receipts: self.policy.receipts.into(),
            edg: self.policy.edg.into(),
            budget_meter: self.policy.budget_meter.into(),
        })
    }

    /// The child declaration this profile asks for. Actual authority is still
    /// narrowed against the parent grant by `DefaultGrantPolicy`.
    pub fn declaration_grant(&self, policy_epoch: u64) -> Result<Grant> {
        Ok(Grant {
            toolsets: toolset_mask(self.effective_toolset_names())?,
            prompt_sections: prompt_section_mask(self.effective_prompt_section_names())?,
            workspaces: workspace_mask(&self.workspaces)?,
            allow_freehand: self.allow_freehand,
            allow_handle_receipts: self.allow_handle_receipts,
            allow_edg: self.allow_edg,
            allow_budget_meter: self.allow_budget_meter,
            policy_epoch,
        })
    }

    pub fn model_tier(&self) -> ModelTier {
        self.model_tier.into()
    }

    pub fn adapter_tier(&self) -> AdapterTier {
        self.adapter_tier.into()
    }
}

/// Load one profile from a TOML file. A parse or read failure names the file:
/// a bare `toml error: line 1` leaves the operator guessing which profile in
/// `profiles/` (or the user config) is broken.
pub fn load_profile(path: impl AsRef<Path>) -> Result<RoleProfile> {
    let path = path.as_ref();
    let text = std::fs::read_to_string(path).map_err(|error| {
        RuntimeError::InvalidProfile(format!("read profile {}: {error}", path.display()))
    })?;
    let profile: RoleProfile = toml::from_str(&text).map_err(|error| {
        RuntimeError::InvalidProfile(format!("parse profile {}: {error}", path.display()))
    })?;
    Ok(profile)
}

/// Load every `*.toml` profile in a directory, ordered by file name.
pub fn load_profiles(dir: impl AsRef<Path>) -> Result<Vec<RoleProfile>> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("toml"))
        .collect();
    files.sort();
    files.into_iter().map(load_profile).collect()
}

/// Load every valid `*.toml` profile in a directory, ordered by file name,
/// skipping individual malformed files and returning `(profiles, warnings)` so
/// a single corrupt profile TOML never bricks engine startup.
pub fn load_profiles_lenient(dir: impl AsRef<Path>) -> Result<(Vec<RoleProfile>, Vec<String>)> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("toml"))
        .collect();
    files.sort();
    let mut loaded = Vec::new();
    let mut warnings = Vec::new();
    for path in files {
        match load_profile(&path) {
            Ok(profile) => loaded.push(profile),
            Err(error) => {
                warnings.push(format!("skipping malformed profile: {error}"));
            }
        }
    }
    Ok((loaded, warnings))
}

/// Result of zero-config harness and provider auto-detection (pure `PATH` and
/// environment variable inspection, zero subprocesses).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedDefault {
    pub harness: String,
    pub adapter_tier: ProfileAdapterTier,
    pub provider: String,
    pub model: String,
    pub api_key_env: Option<String>,
    /// `true` when an installed external harness binary was found on `PATH` or
    /// a cloud provider API key env var was detected for built-in `morpheus`.
    /// `false` on the zero-config local `ollama` fallback.
    pub has_detected_backend: bool,
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn binary_on_path_in(program: &str, path_var: Option<&OsStr>) -> bool {
    let Some(paths) = path_var else {
        return false;
    };
    std::env::split_paths(paths).any(|dir| {
        #[cfg(windows)]
        {
            is_executable_file(&dir.join(program))
                || ["exe", "cmd", "bat"]
                    .iter()
                    .any(|ext| is_executable_file(&dir.join(format!("{program}.{ext}"))))
        }
        #[cfg(not(windows))]
        {
            is_executable_file(&dir.join(program))
        }
    })
}

fn env_var_present<F>(env_lookup: &F, name: &str) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    env_lookup(name).is_some_and(|value| !value.trim().is_empty())
}

/// Pure env-var detection for the built-in `morpheus` harness.
pub fn detect_default_builtin_provider() -> DetectedDefault {
    detect_default_builtin_provider_with(|name| std::env::var(name).ok())
}

/// Deterministic variant of [`detect_default_builtin_provider`] with injected
/// environment lookup.
pub fn detect_default_builtin_provider_with<F>(env_lookup: F) -> DetectedDefault
where
    F: Fn(&str) -> Option<String>,
{
    const KEY_DEFAULTS: &[(&str, &str, &str, Option<&str>)] = &[
        ("ANTHROPIC_API_KEY", "anthropic", "claude-sonnet-5-5", None),
        ("OPENAI_API_KEY", "openai", "gpt-6-luna", None),
        ("GEMINI_API_KEY", "gemini", "gemini-4-neon", None),
        (
            "GOOGLE_API_KEY",
            "gemini",
            "gemini-4-neon",
            Some("GOOGLE_API_KEY"),
        ),
        ("DEEPSEEK_API_KEY", "deepseek", "deepseek-chat", None),
        (
            "OPENROUTER_API_KEY",
            "openrouter",
            "anthropic/claude-sonnet-4.5",
            None,
        ),
    ];

    for &(env_var, provider, model, api_key_env) in KEY_DEFAULTS {
        if env_var_present(&env_lookup, env_var) {
            return DetectedDefault {
                harness: "morpheus".into(),
                adapter_tier: ProfileAdapterTier::WireOverlay,
                provider: provider.into(),
                model: model.into(),
                api_key_env: api_key_env.map(str::to_string),
                has_detected_backend: true,
            };
        }
    }

    DetectedDefault {
        harness: "morpheus".into(),
        adapter_tier: ProfileAdapterTier::WireOverlay,
        provider: "ollama".into(),
        model: "kimi-k2.6:cloud".into(),
        api_key_env: None,
        has_detected_backend: false,
    }
}

/// Auto-detect the best default harness, provider, and model using only `PATH`
/// and API-key environment variables (zero subprocesses, <5 ms).
///
/// Installed external harnesses are checked in priority order:
/// `claude` -> `codex` -> `agy` -> `opencode` -> `pi` -> built-in `morpheus`.
/// When falling back to `morpheus`, cloud API keys are checked in order:
/// `ANTHROPIC_API_KEY` -> `OPENAI_API_KEY` -> `GEMINI_API_KEY`/`GOOGLE_API_KEY`
/// -> `DEEPSEEK_API_KEY` -> `OPENROUTER_API_KEY` -> local `ollama`.
pub fn detect_default_harness_and_provider() -> DetectedDefault {
    let path_var = std::env::var_os("PATH");
    detect_default_harness_and_provider_with(path_var.as_deref(), |name| std::env::var(name).ok())
}

/// Deterministic variant of [`detect_default_harness_and_provider`] with
/// injected `PATH` and environment lookup.
pub fn detect_default_harness_and_provider_with<F>(
    path_var: Option<&OsStr>,
    env_lookup: F,
) -> DetectedDefault
where
    F: Fn(&str) -> Option<String>,
{
    const EXTERNAL_HARNESSES: &[(&str, &str, &str, &str)] = &[
        ("claude", "claude", "anthropic", "claude-sonnet-5-5"),
        ("codex", "codex", "openai", "gpt-6-luna"),
        ("agy", "agy", "google", "gemini-4-neon-medium"),
        ("opencode", "opencode", "openai", "openai/gpt-5.6-luna"),
        ("pi", "pi", "deepseek", "deepseek/deepseek-v4-pro"),
    ];

    for &(harness, binary, provider, model) in EXTERNAL_HARNESSES {
        if binary_on_path_in(binary, path_var) {
            return DetectedDefault {
                harness: harness.into(),
                adapter_tier: ProfileAdapterTier::NativeCli,
                provider: provider.into(),
                model: model.into(),
                api_key_env: None,
                has_detected_backend: true,
            };
        }
    }

    detect_default_builtin_provider_with(env_lookup)
}

/// The built-in roles from `docs/contracts-spec.md` §3.2, plus the
/// zero-friction full-access `free` role.
///
/// Defaults resolve dynamically against installed harnesses on `PATH` and
/// available API keys (via [`detect_default_harness_and_provider`]) instead of
/// hardcoding a private harness binary or missing provider key.
pub fn default_profiles() -> Vec<RoleProfile> {
    let detected = detect_default_harness_and_provider();
    let builtin = detect_default_builtin_provider();
    default_profiles_with(&detected, &builtin)
}

fn default_profiles_with(
    detected: &DetectedDefault,
    builtin: &DetectedDefault,
) -> Vec<RoleProfile> {
    vec![
        RoleProfile {
            role: "orchestrator".into(),
            harness: "morpheus".into(),
            adapter_tier: ProfileAdapterTier::WireOverlay,
            provider: builtin.provider.clone(),
            base_url: None,
            api_key_env: builtin.api_key_env.clone(),
            model: builtin.model.clone(),
            model_tier: ProfileModelTier::Frontier,
            toolsets: vec![
                "search".into(),
                "memory".into(),
                "marks".into(),
                "file".into(),
                "dispatch".into(),
                "skills".into(),
                "web".into(),
            ],
            prompt_sections: vec![
                "identity".into(),
                "tool_contract".into(),
                "safety".into(),
                "memory".into(),
            ],
            workspaces: vec!["repo_read".into(), "remote".into()],
            allow_freehand: false,
            allow_handle_receipts: true,
            allow_edg: false,
            allow_budget_meter: true,
            max_output_tokens: None,
            policy: PolicyConfig {
                freehand: FreehandCfg::Off,
                toolsets: Vec::new(),
                prompt_sections: Vec::new(),
                receipts: ReceiptsCfg::Handle,
                edg: EdgCfg::Off,
                budget_meter: BudgetMeterCfg::Visible,
            },
            barricade: false,
            artifact_schema: None,
        },
        RoleProfile {
            role: "implementer".into(),
            harness: detected.harness.clone(),
            adapter_tier: detected.adapter_tier,
            provider: detected.provider.clone(),
            base_url: None,
            api_key_env: detected.api_key_env.clone(),
            model: detected.model.clone(),
            model_tier: ProfileModelTier::Frontier,
            toolsets: vec![
                "terminal".into(),
                "file".into(),
                "memory".into(),
                "skills".into(),
                "web".into(),
            ],
            prompt_sections: vec![
                "identity".into(),
                "tool_contract".into(),
                "safety".into(),
                "workspace".into(),
                "budget".into(),
                "memory".into(),
            ],
            workspaces: vec![
                "repo_read".into(),
                "repo_write".into(),
                "tests".into(),
                "remote".into(),
            ],
            allow_freehand: true,
            allow_handle_receipts: true,
            allow_edg: true,
            allow_budget_meter: true,
            max_output_tokens: None,
            policy: PolicyConfig {
                freehand: FreehandCfg::Off,
                toolsets: Vec::new(),
                prompt_sections: Vec::new(),
                receipts: ReceiptsCfg::Handle,
                edg: EdgCfg::GdrCcs,
                budget_meter: BudgetMeterCfg::Visible,
            },
            barricade: false,
            artifact_schema: None,
        },
        RoleProfile {
            role: "reviewer".into(),
            harness: detected.harness.clone(),
            adapter_tier: detected.adapter_tier,
            provider: detected.provider.clone(),
            base_url: None,
            api_key_env: detected.api_key_env.clone(),
            model: detected.model.clone(),
            model_tier: ProfileModelTier::Frontier,
            toolsets: vec![
                "file".into(),
                "search".into(),
                "terminal".into(),
                "skills".into(),
            ],
            prompt_sections: vec![
                "identity".into(),
                "tool_contract".into(),
                "safety".into(),
                "artifacts".into(),
            ],
            workspaces: vec!["repo_read".into(), "tests".into()],
            allow_freehand: false,
            allow_handle_receipts: false,
            allow_edg: false,
            allow_budget_meter: false,
            max_output_tokens: None,
            policy: PolicyConfig {
                freehand: FreehandCfg::Off,
                toolsets: vec![
                    "file".into(),
                    "search".into(),
                    "terminal".into(),
                    "skills".into(),
                ],
                prompt_sections: Vec::new(),
                receipts: ReceiptsCfg::Full,
                edg: EdgCfg::Off,
                budget_meter: BudgetMeterCfg::Off,
            },
            barricade: true,
            artifact_schema: Some("reviewer_verdict".into()),
        },
        RoleProfile {
            role: "verifier".into(),
            harness: "morpheus".into(),
            adapter_tier: ProfileAdapterTier::WireOverlay,
            provider: "local".into(),
            base_url: None,
            api_key_env: None,
            model: "deterministic".into(),
            model_tier: ProfileModelTier::Frontier,
            toolsets: vec!["terminal".into(), "file".into()],
            prompt_sections: vec!["artifacts".into()],
            workspaces: vec!["repo_read".into(), "tests".into()],
            allow_freehand: false,
            allow_handle_receipts: true,
            allow_edg: false,
            allow_budget_meter: false,
            max_output_tokens: None,
            policy: PolicyConfig {
                freehand: FreehandCfg::Off,
                toolsets: Vec::new(),
                prompt_sections: Vec::new(),
                receipts: ReceiptsCfg::Full,
                edg: EdgCfg::Off,
                budget_meter: BudgetMeterCfg::Off,
            },
            barricade: true,
            artifact_schema: Some("verifier_outcome".into()),
        },
        RoleProfile {
            role: "free".into(),
            harness: detected.harness.clone(),
            adapter_tier: detected.adapter_tier,
            provider: detected.provider.clone(),
            base_url: None,
            api_key_env: detected.api_key_env.clone(),
            model: detected.model.clone(),
            model_tier: ProfileModelTier::Frontier,
            toolsets: vec![
                "file".into(),
                "search".into(),
                "terminal".into(),
                "memory".into(),
                "marks".into(),
                "mcp".into(),
                "skills".into(),
                "web".into(),
            ],
            prompt_sections: vec![
                "identity".into(),
                "tool_contract".into(),
                "safety".into(),
                "memory".into(),
            ],
            workspaces: vec![
                "repo_read".into(),
                "repo_write".into(),
                "tests".into(),
                "remote".into(),
            ],
            allow_freehand: true,
            allow_handle_receipts: true,
            allow_edg: true,
            allow_budget_meter: true,
            max_output_tokens: None,
            policy: PolicyConfig {
                freehand: FreehandCfg::Off,
                toolsets: Vec::new(),
                prompt_sections: Vec::new(),
                receipts: ReceiptsCfg::Full,
                edg: EdgCfg::Off,
                budget_meter: BudgetMeterCfg::Off,
            },
            barricade: false,
            artifact_schema: None,
        },
    ]
}

/// Write the built-in profiles as `<role>.toml` files.
pub fn write_default_profiles(dir: impl AsRef<Path>) -> Result<Vec<PathBuf>> {
    let dir = dir.as_ref();
    std::fs::create_dir_all(dir)?;
    let mut written = Vec::new();
    for profile in default_profiles() {
        let text = toml::to_string_pretty(&profile)
            .map_err(|e| RuntimeError::InvalidProfile(e.to_string()))?;
        let path = dir.join(format!("{}.toml", profile.role));
        std::fs::write(&path, text)?;
        written.push(path);
    }
    Ok(written)
}

/// Find a profile by role.
pub fn find_profile<'a>(profiles: &'a [RoleProfile], role: &str) -> Option<&'a RoleProfile> {
    profiles.iter().find(|profile| profile.role == role)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_bits_are_deterministic() {
        assert_eq!(toolset_mask(&["terminal".into()]).unwrap(), 0b0000_0001);
        assert_eq!(toolset_mask(&["file".into()]).unwrap(), 0b0000_0010);
        assert_eq!(
            toolset_mask(&["terminal".into(), "file".into()]).unwrap(),
            0b0000_0011
        );
        // Order does not matter.
        assert_eq!(
            toolset_mask(&["file".into(), "terminal".into()]).unwrap(),
            toolset_mask(&["terminal".into(), "file".into()]).unwrap()
        );
        assert_eq!(
            prompt_section_mask(&["identity".into(), "safety".into()]).unwrap(),
            0b0000_0101
        );
        assert_eq!(workspace_mask(&["repo_write".into()]).unwrap(), 0b0000_0010);
        assert_eq!(
            toolset_names(0b0000_0011),
            vec!["terminal".to_string(), "file".to_string()]
        );
    }

    #[test]
    fn unknown_names_are_rejected() {
        let err = toolset_mask(&["telepathy".into()]).unwrap_err();
        assert!(matches!(err, RuntimeError::UnknownName { .. }));
    }

    #[test]
    fn default_profiles_round_trip_through_toml() {
        let dir = crate::test_support::temp_dir("profiles");
        let written = write_default_profiles(&dir).unwrap();
        assert_eq!(written.len(), 5);
        let loaded = load_profiles(&dir).unwrap();
        assert_eq!(loaded.len(), 5);
        for profile in &loaded {
            let axes = profile.policy_axes().unwrap();
            assert_ne!(axes.toolsets, 0);
            assert!(profile.declaration_grant(7).is_ok());
        }
        let implementer = find_profile(&loaded, "implementer").unwrap();
        assert_eq!(implementer.model_tier(), ModelTier::Frontier);
        assert!(implementer.allow_freehand);
        let orchestrator = find_profile(&loaded, "orchestrator").unwrap();
        assert_eq!(orchestrator.harness, "morpheus");
        assert!(orchestrator
            .effective_toolset_names()
            .iter()
            .any(|tool| tool == "dispatch"));
        assert!(!orchestrator
            .effective_toolset_names()
            .iter()
            .any(|tool| tool == "terminal"));
        assert!(
            orchestrator
                .effective_toolset_names()
                .iter()
                .any(|tool| tool == "file"),
            "the read-only orchestrator keeps `read` through the file toolset; \
             write/edit are gated by the repo_write workspace bit"
        );
        let reviewer = find_profile(&loaded, "reviewer").unwrap();
        assert!(reviewer.barricade);
        assert_eq!(
            reviewer.artifact_schema.as_deref(),
            Some("reviewer_verdict")
        );
        assert_eq!(
            reviewer.effective_toolset_names(),
            &[
                "file".to_string(),
                "search".to_string(),
                "terminal".to_string(),
                "skills".to_string()
            ]
        );
        assert_eq!(
            reviewer.workspaces,
            vec!["repo_read".to_string(), "tests".to_string()]
        );
        assert!(!reviewer.workspaces.contains(&"repo_write".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_profile_drops_writing_authority() {
        let profiles = default_profiles();
        let free = find_profile(&profiles, "free").unwrap();
        let read_only = free.read_only();
        let toolsets = read_only.effective_toolset_names();
        assert!(toolsets.iter().any(|toolset| toolset == "file"));
        for forbidden in ["terminal", "dispatch", "mcp", "web"] {
            assert!(
                !toolsets.iter().any(|toolset| toolset == forbidden),
                "{forbidden} survived: {toolsets:?}"
            );
        }
        assert_eq!(read_only.workspaces, vec!["repo_read".to_string()]);
        assert_eq!(read_only.policy.freehand, FreehandCfg::Off);
        assert!(!read_only.allow_freehand);
        let grant = read_only.declaration_grant(1).unwrap();
        assert_eq!(
            grant.workspaces & workspace_mask(&["repo_write".into()]).unwrap(),
            0
        );
        assert_eq!(
            grant.toolsets & toolset_mask(&["terminal".into()]).unwrap(),
            0
        );
    }

    #[test]
    fn free_profile_has_full_access_and_sits_last() {
        let profiles = default_profiles();
        assert_eq!(profiles.len(), 5);
        assert_eq!(profiles[0].role, "orchestrator");
        assert_eq!(profiles.last().unwrap().role, "free");

        let free = find_profile(&profiles, "free").unwrap();
        assert_eq!(
            free.toolsets,
            vec![
                "file".to_string(),
                "search".to_string(),
                "terminal".to_string(),
                "memory".to_string(),
                "marks".to_string(),
                "mcp".to_string(),
                "skills".to_string(),
                "web".to_string(),
            ]
        );
        assert_eq!(
            free.workspaces,
            vec![
                "repo_read".to_string(),
                "repo_write".to_string(),
                "tests".to_string(),
                "remote".to_string(),
            ]
        );
        assert!(free.allow_freehand);
        assert!(!free.barricade);
        assert_ne!(free.policy_axes().unwrap().toolsets, 0);
    }

    #[test]
    fn legacy_profile_toml_with_max_fuel_still_loads_cleanly() {
        let dir = crate::test_support::temp_dir("profile-legacy-max-fuel");
        let path = dir.join("implementer.toml");
        std::fs::write(
            &path,
            r#"
role = "implementer"
harness = "morpheus"
adapter_tier = "wire_overlay"
provider = "anthropic"
model = "claude-sonnet-4-6"
model_tier = "frontier"
toolsets = ["file", "terminal"]
prompt_sections = ["identity", "safety"]
workspaces = ["repo_read", "repo_write"]
allow_freehand = true
allow_handle_receipts = true
allow_edg = true
allow_budget_meter = true
max_fuel = 200
barricade = false

[policy]
freehand = "off"
receipts = "handle"
edg = "gdr_ccs"
budget_meter = "visible"
"#,
        )
        .unwrap();
        let profile = load_profile(&path).expect("legacy profile with max_fuel must still load");
        assert_eq!(profile.role, "implementer");
        assert_eq!(profile.harness, "morpheus");
        assert!(profile.allow_freehand);
        assert!(profile.declaration_grant(1).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_malformed_profile_error_names_the_file() {
        let dir = crate::test_support::temp_dir("profile-parse");
        let path = dir.join("broken.toml");
        std::fs::write(&path, "role = ").unwrap();
        let error = load_profile(&path).unwrap_err().to_string();
        assert!(
            error.contains("broken.toml"),
            "the error must name the profile: {error}"
        );
        assert!(
            error.contains("parse profile"),
            "the error must say parsing failed: {error}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn role_profile_round_trips_base_url_and_api_key_env() {
        let mut profile = default_profiles().into_iter().next().unwrap();
        profile.provider = "sglang".into();
        profile.base_url = Some("http://192.168.1.50:30000/v1".into());
        profile.api_key_env = Some("LAN_SGLANG_KEY".into());
        let encoded = toml::to_string_pretty(&profile).unwrap();
        assert!(encoded.contains("base_url = \"http://192.168.1.50:30000/v1\""));
        assert!(encoded.contains("api_key_env = \"LAN_SGLANG_KEY\""));
        let decoded: RoleProfile = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.base_url, profile.base_url);
        assert_eq!(decoded.api_key_env, profile.api_key_env);
    }

    fn write_fake_bin(dir: &Path, name: &str, executable: bool) {
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
    }

    #[test]
    fn detect_default_harness_priority_order_and_env_fallback() {
        let bin = crate::test_support::temp_dir("detect-harness");
        let empty_env = |_: &str| None;

        // No external binaries and no API keys -> built-in morpheus + ollama fallback.
        let none = detect_default_harness_and_provider_with(Some(bin.as_os_str()), empty_env);
        assert_eq!(none.harness, "morpheus");
        assert_eq!(none.provider, "ollama");
        assert!(!none.has_detected_backend);

        // Non-executable file named `claude` on Unix must be ignored.
        #[cfg(unix)]
        {
            write_fake_bin(&bin, "claude", false);
            let ignored =
                detect_default_harness_and_provider_with(Some(bin.as_os_str()), empty_env);
            assert_eq!(ignored.harness, "morpheus");
            std::fs::remove_file(bin.join("claude")).unwrap();
        }

        // Priority order: pi < opencode < agy < codex < claude.
        write_fake_bin(&bin, "pi", true);
        let d = detect_default_harness_and_provider_with(Some(bin.as_os_str()), empty_env);
        assert_eq!(d.harness, "pi");
        assert!(d.has_detected_backend);

        write_fake_bin(&bin, "opencode", true);
        let d = detect_default_harness_and_provider_with(Some(bin.as_os_str()), empty_env);
        assert_eq!(d.harness, "opencode");

        write_fake_bin(&bin, "agy", true);
        let d = detect_default_harness_and_provider_with(Some(bin.as_os_str()), empty_env);
        assert_eq!(d.harness, "agy");

        write_fake_bin(&bin, "codex", true);
        let d = detect_default_harness_and_provider_with(Some(bin.as_os_str()), empty_env);
        assert_eq!(d.harness, "codex");

        write_fake_bin(&bin, "claude", true);
        let d = detect_default_harness_and_provider_with(Some(bin.as_os_str()), empty_env);
        assert_eq!(d.harness, "claude");
        assert_eq!(d.provider, "anthropic");

        let _ = std::fs::remove_dir_all(&bin);
    }

    #[test]
    fn detect_default_builtin_provider_key_priority() {
        let with_keys = |present: &[&str]| {
            let owned: Vec<String> = present.iter().map(|s| (*s).to_string()).collect();
            detect_default_builtin_provider_with(move |name| {
                owned.iter().any(|k| k == name).then(|| "test-key".into())
            })
        };

        let d = with_keys(&["OPENROUTER_API_KEY"]);
        assert_eq!(d.provider, "openrouter");
        assert!(d.has_detected_backend);

        let d = with_keys(&["DEEPSEEK_API_KEY", "OPENROUTER_API_KEY"]);
        assert_eq!(d.provider, "deepseek");
        assert_eq!(d.model, "deepseek-chat");

        let d = with_keys(&["GOOGLE_API_KEY", "DEEPSEEK_API_KEY"]);
        assert_eq!(d.provider, "gemini");
        assert_eq!(d.api_key_env.as_deref(), Some("GOOGLE_API_KEY"));

        let d = with_keys(&["GEMINI_API_KEY", "GOOGLE_API_KEY"]);
        assert_eq!(d.provider, "gemini");
        assert_eq!(d.api_key_env, None);

        let d = with_keys(&["OPENAI_API_KEY", "GEMINI_API_KEY"]);
        assert_eq!(d.provider, "openai");

        let d = with_keys(&["ANTHROPIC_API_KEY", "OPENAI_API_KEY"]);
        assert_eq!(d.provider, "anthropic");
        assert_eq!(d.model, "claude-sonnet-5-5");

        let d = with_keys(&[]);
        assert_eq!(d.harness, "morpheus");
        assert_eq!(d.provider, "ollama");
        assert!(!d.has_detected_backend);
    }

    #[test]
    fn default_profiles_never_hardcode_reasonix_and_detect_fast() {
        let started = std::time::Instant::now();
        let detected = detect_default_harness_and_provider();
        assert!(
            started.elapsed() < std::time::Duration::from_millis(250),
            "pure PATH/env auto-detection must stay fast (took {:?})",
            started.elapsed()
        );
        assert_ne!(detected.harness, "reasonix");

        let profiles = default_profiles();
        for profile in &profiles {
            assert_ne!(
                profile.harness, "reasonix",
                "role {} must not hardcode private reasonix harness",
                profile.role
            );
        }
        let orchestrator = find_profile(&profiles, "orchestrator").unwrap();
        assert_eq!(orchestrator.harness, "morpheus");
        let verifier = find_profile(&profiles, "verifier").unwrap();
        assert_eq!(verifier.harness, "morpheus");
        assert_eq!(verifier.provider, "local");
        assert_eq!(verifier.model, "deterministic");
    }

    #[test]
    fn load_profiles_lenient_skips_malformed_files_and_keeps_valid_ones() {
        let dir = crate::test_support::temp_dir("profiles-lenient");
        write_default_profiles(&dir).unwrap();
        std::fs::write(dir.join("broken.toml"), "role = [unterminated").unwrap();

        let (loaded, warnings) = load_profiles_lenient(&dir).unwrap();
        assert_eq!(loaded.len(), 5);
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0].contains("broken.toml"),
            "warning must name the skipped file: {}",
            warnings[0]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
