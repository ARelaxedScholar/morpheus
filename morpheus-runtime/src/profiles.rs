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
    #[serde(default)]
    pub max_fuel: u64,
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
            max_fuel: self.max_fuel,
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

/// The built-in roles from `docs/contracts-spec.md` §3.2, plus the
/// zero-friction full-access `free` role.
pub fn default_profiles() -> Vec<RoleProfile> {
    vec![
        RoleProfile {
            role: "orchestrator".into(),
            harness: "morpheus".into(),
            adapter_tier: ProfileAdapterTier::WireOverlay,
            provider: "deepseek".into(),
            model: "deepseek-v4.1-pro".into(),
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
            max_fuel: 50,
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
            harness: "reasonix".into(),
            adapter_tier: ProfileAdapterTier::WireOverlay,
            provider: "deepseek".into(),
            model: "deepseek-v4.1-pro".into(),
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
            max_fuel: 200,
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
            harness: "claude".into(),
            adapter_tier: ProfileAdapterTier::NativeCli,
            provider: "anthropic".into(),
            model: "claude-opus".into(),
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
            max_fuel: 100,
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
            harness: "reasonix".into(),
            adapter_tier: ProfileAdapterTier::WireOverlay,
            provider: "local".into(),
            model: "deterministic".into(),
            model_tier: ProfileModelTier::Frontier,
            toolsets: vec!["terminal".into(), "file".into()],
            prompt_sections: vec!["artifacts".into()],
            workspaces: vec!["repo_read".into(), "tests".into()],
            allow_freehand: false,
            allow_handle_receipts: true,
            allow_edg: false,
            allow_budget_meter: false,
            max_fuel: 20,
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
            harness: "reasonix".into(),
            adapter_tier: ProfileAdapterTier::WireOverlay,
            provider: "deepseek".into(),
            model: "deepseek-v4.1-pro".into(),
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
            max_fuel: 500,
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
        assert_eq!(free.max_fuel, 500);
        assert_ne!(free.policy_axes().unwrap().toolsets, 0);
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
}
