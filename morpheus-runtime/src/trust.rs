//! Trusted-workspace boundary for repo-scoped configuration.
//!
//! A cloned repository is untrusted input. Its `.morpheus/plugins`,
//! `.morpheus/harnesses`, and `profiles` can otherwise choose which programs
//! Morpheus executes and what authority a role receives. Those sources are
//! ignored until the operator trusts the canonical workspace path once (or
//! sets `MORPHEUS_TRUST_WORKSPACE=1` for an ephemeral/CI run).

use crate::error::{Result, RuntimeError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Environment override for ephemeral/CI runs.
pub const TRUST_ENV: &str = "MORPHEUS_TRUST_WORKSPACE";

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustedWorkspaces {
    #[serde(default)]
    workspaces: Vec<String>,
}

fn config_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(xdg));
    }
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|home| PathBuf::from(home).join(".config"))
}

/// `~/.config/morpheus/trusted-workspaces.toml` (or the XDG equivalent).
pub fn trust_file_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("morpheus").join("trusted-workspaces.toml"))
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn env_opted_in() -> bool {
    std::env::var_os(TRUST_ENV).is_some_and(|value| {
        let value = value.to_string_lossy().trim().to_ascii_lowercase();
        matches!(value.as_str(), "1" | "true" | "yes" | "on")
    })
}

fn read_trusted() -> Vec<PathBuf> {
    let Some(path) = trust_file_path() else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(list) = toml::from_str::<TrustedWorkspaces>(&text) else {
        return Vec::new();
    };
    list.workspaces.into_iter().map(PathBuf::from).collect()
}

fn write_trusted(paths: &[PathBuf]) -> Result<PathBuf> {
    let path = trust_file_path().ok_or_else(|| {
        RuntimeError::Adapter("could not resolve a trusted-workspaces config path".into())
    })?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = TrustedWorkspaces {
        workspaces: paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect(),
    };
    let body = toml::to_string_pretty(&file)
        .map_err(|error| RuntimeError::Adapter(format!("serialize trusted workspaces: {error}")))?;
    std::fs::write(&path, body)?;
    Ok(path)
}

/// True when the canonical workspace has been trusted by the operator.
pub fn is_workspace_trusted(workspace: &Path) -> bool {
    if env_opted_in() {
        return true;
    }
    let workspace_path = canonical(workspace);
    #[cfg(test)]
    if test_trusted().lock().is_ok_and(|set| {
        set.iter()
            .any(|entry| workspace_path == *entry || workspace_path.starts_with(entry))
    }) {
        return true;
    }
    read_trusted().iter().any(|entry| {
        let entry = canonical(entry);
        workspace_path == entry || workspace_path.starts_with(&entry)
    })
}

/// Trust a workspace, persisting its canonical path in the user config.
pub fn trust_workspace(workspace: &Path) -> Result<PathBuf> {
    let workspace_path = canonical(workspace);
    if !workspace_path.is_dir() {
        return Err(RuntimeError::Adapter(format!(
            "workspace {} is not a directory",
            workspace_path.display()
        )));
    }
    let mut paths = read_trusted();
    if !paths.iter().any(|entry| canonical(entry) == workspace_path) {
        paths.push(workspace_path);
        paths.sort();
    }
    write_trusted(&paths)
}

/// Forget a trusted workspace. Returns whether an entry was removed.
pub fn untrust_workspace(workspace: &Path) -> Result<bool> {
    let workspace_path = canonical(workspace);
    let mut paths = read_trusted();
    let before = paths.len();
    paths.retain(|entry| canonical(entry) != workspace_path);
    let removed = paths.len() != before;
    write_trusted(&paths)?;
    Ok(removed)
}

/// Every trusted workspace, canonicalized and sorted.
pub fn trusted_workspaces() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = read_trusted().iter().map(|path| canonical(path)).collect();
    paths.sort();
    paths.dedup();
    paths
}

#[cfg(test)]
fn test_trusted() -> &'static std::sync::Mutex<std::collections::HashSet<PathBuf>> {
    use std::sync::{Mutex, OnceLock};
    static SET: OnceLock<Mutex<std::collections::HashSet<PathBuf>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// Mark a workspace trusted for the current test process without touching the
/// real user config.
#[cfg(test)]
pub fn trust_workspace_for_test(workspace: &Path) {
    if let Ok(mut set) = test_trusted().lock() {
        set.insert(canonical(workspace));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_file_round_trips_and_untrusts() {
        let root = crate::test_support::temp_dir("trust-roundtrip");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", root.join("xdg"));
        assert!(!is_workspace_trusted(&workspace));
        trust_workspace(&workspace).unwrap();
        assert!(is_workspace_trusted(&workspace));
        assert!(trusted_workspaces()
            .iter()
            .any(|path| path == &canonical(&workspace)));
        assert!(untrust_workspace(&workspace).unwrap());
        assert!(!is_workspace_trusted(&workspace));
        match previous {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
