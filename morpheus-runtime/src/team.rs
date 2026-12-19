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
        toml::from_str(text).map_err(|e| RuntimeError::InvalidProfile(format!("team config: {e}")))
    }

    /// Non-fatal problems a TUI should show inline instead of discovering at
    /// dispatch time.
    pub fn validate(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        for slot in TeamSlot::ALL {
            let Some(member) = self.member(slot) else {
                continue;
            };
            if member.harness.trim().is_empty() {
                warnings.push(format!("{}: harness is empty", slot.as_str()));
            } else if adapter_for(&member.harness).is_err() {
                warnings.push(format!(
                    "{}: unknown harness {:?}",
                    slot.as_str(),
                    member.harness
                ));
            }
            if member.model.trim().is_empty() {
                warnings.push(format!("{}: model is empty", slot.as_str()));
            }
            if let Some(tier) = member.model_tier.as_deref() {
                if tier != "lower" && tier != "frontier" {
                    warnings.push(format!(
                        "{}: model_tier must be 'lower' or 'frontier', got {tier:?}",
                        slot.as_str()
                    ));
                }
            }
        }
        warnings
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

fn read_config(path: Option<&Path>) -> Result<TeamConfig> {
    let Some(path) = path.filter(|path| path.is_file()) else {
        return Ok(TeamConfig::default());
    };
    let text = std::fs::read_to_string(path)?;
    TeamConfig::from_toml(&text).map_err(|error| match error {
        RuntimeError::InvalidProfile(message) => {
            RuntimeError::InvalidProfile(format!("{}: {message}", path.display()))
        }
        other => other,
    })
}

/// Write the workspace roster (creating `<workspace>/.morpheus/`).
pub fn save_workspace(workspace: impl AsRef<Path>, config: &TeamConfig) -> Result<PathBuf> {
    let path = workspace_team_path(workspace);
    atomic_write(&path, config.to_toml()?.as_bytes())?;
    Ok(path)
}

/// Write the user roster (creating `~/.config/morpheus/`).
pub fn save_user(config: &TeamConfig) -> Result<PathBuf> {
    let path = user_team_path().ok_or_else(|| {
        RuntimeError::InvalidProfile(
            "cannot locate a config dir: set XDG_CONFIG_HOME or HOME".into(),
        )
    })?;
    atomic_write(&path, config.to_toml()?.as_bytes())?;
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

/// Copy the user roster into the workspace so it becomes diffable. The caller
/// is responsible for confirming the workspace is trusted before invoking this.
pub fn promote_to_workspace(workspace: impl AsRef<Path>) -> Result<Option<PathBuf>> {
    let workspace = workspace.as_ref();
    let user = read_config(user_team_path().as_deref())?;
    if user.is_empty() {
        return Ok(None);
    }
    save_workspace(workspace, &user).map(Some)
}

/// Save an edit to the file that owns the roster: an existing trusted workspace
/// file, otherwise the user file. Never creates workspace config implicitly.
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
            implementer: Some(member("reasonix", "user-model")),
            reviewer: Some(member("pi", "user-reviewer")),
            ..TeamConfig::default()
        };
        std::fs::write(&user_path, user.to_toml().unwrap()).unwrap();
        let ws = TeamConfig {
            implementer: Some(member("morpheus", "ws-model")),
            ..TeamConfig::default()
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
    }

    #[test]
    fn save_workspace_round_trips_and_creates_dot_morpheus() {
        let dir = temp_dir("roundtrip");
        let config = TeamConfig {
            reviewer: Some(TeamMember {
                harness: "pi".into(),
                model: "deepseek-v4-flash".into(),
                model_tier: Some("lower".into()),
                provider: Some("deepseek".into()),
                base_url: None,
                api_key_env: None,
            }),
            ..TeamConfig::default()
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
            implementer: Some(TeamMember {
                harness: "definitely-not-a-harness".into(),
                model: "m".into(),
                model_tier: Some("middle".into()),
                provider: None,
                base_url: None,
                api_key_env: None,
            }),
            ..TeamConfig::default()
        };
        let warnings = config.validate();
        assert!(warnings.iter().any(|w| w.contains("unknown harness")));
        assert!(warnings.iter().any(|w| w.contains("model_tier")));
    }

    #[test]
    fn delegation_needs_both_workers() {
        let mut config = TeamConfig {
            implementer: Some(member("reasonix", "m")),
            ..TeamConfig::default()
        };
        assert!(!config.delegation_active());
        config.reviewer = Some(member("pi", "m"));
        assert!(config.delegation_active());
    }

    #[test]
    fn team_member_round_trips_base_url_and_api_key_env() {
        let config = TeamConfig {
            implementer: Some(TeamMember {
                harness: "morpheus".into(),
                model: "qwen2.5-coder:32b".into(),
                model_tier: Some("frontier".into()),
                provider: Some("ollama".into()),
                base_url: Some("http://192.168.1.20:11434/v1".into()),
                api_key_env: Some("CUSTOM_LOCAL_KEY".into()),
            }),
            ..TeamConfig::default()
        };
        let encoded = config.to_toml().unwrap();
        assert!(encoded.contains("base_url = \"http://192.168.1.20:11434/v1\""));
        assert!(encoded.contains("api_key_env = \"CUSTOM_LOCAL_KEY\""));
        let decoded = TeamConfig::from_toml(&encoded).unwrap();
        assert_eq!(decoded, config);
    }
}
