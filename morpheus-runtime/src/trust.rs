//! Trusted-workspace boundary for repo-scoped configuration.
//!
//! A cloned repository is untrusted input. Its `.morpheus/plugins`,
//! `.morpheus/harnesses`, and `profiles` can otherwise choose which programs
//! Morpheus executes and what authority a role receives. Those sources are
//! ignored until the operator trusts the canonical workspace path once (or
//! sets `MORPHEUS_TRUST_WORKSPACE=1` for an ephemeral/CI run).

use crate::error::{Result, RuntimeError};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Environment override for ephemeral/CI runs.
pub const TRUST_ENV: &str = "MORPHEUS_TRUST_WORKSPACE";

static TEMP_WRITE_SEQ: AtomicU64 = AtomicU64::new(1);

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

fn is_forbidden_trust_root(workspace_path: &Path) -> Option<&'static str> {
    if workspace_path.parent().is_none() {
        return Some("filesystem root");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        let home_path = PathBuf::from(home);
        if workspace_path == home_path || workspace_path == canonical(&home_path) {
            return Some("user home directory ($HOME)");
        }
    }
    #[cfg(windows)]
    if let Some(home) = std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()) {
        let home_path = PathBuf::from(home);
        if workspace_path == home_path || workspace_path == canonical(&home_path) {
            return Some("user home directory (%USERPROFILE%)");
        }
    }
    let temp_dir = std::env::temp_dir();
    if workspace_path == temp_dir || workspace_path == canonical(&temp_dir) {
        return Some("system temporary directory");
    }
    for sys_tmp in [Path::new("/tmp"), Path::new("/var/tmp")] {
        if workspace_path == sys_tmp || workspace_path == canonical(sys_tmp) {
            return Some("system temporary directory");
        }
    }
    None
}

fn write_trusted(paths: &[PathBuf]) -> Result<PathBuf> {
    let path = trust_file_path().ok_or_else(|| {
        RuntimeError::Adapter("could not resolve a trusted-workspaces config path".into())
    })?;
    let parent = path.parent().ok_or_else(|| {
        RuntimeError::Adapter("trusted-workspaces config path has no parent directory".into())
    })?;
    std::fs::create_dir_all(parent)?;
    let file = TrustedWorkspaces {
        workspaces: paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect(),
    };
    let body = toml::to_string_pretty(&file)
        .map_err(|error| RuntimeError::Adapter(format!("serialize trusted workspaces: {error}")))?;

    let seq = TEMP_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(
        ".trusted-workspaces.toml.tmp.{}.{seq}",
        std::process::id()
    ));

    let write_result = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut tmp_file = opts.open(&tmp_path)?;
        tmp_file.write_all(body.as_bytes())?;
        tmp_file.sync_all()?;
        drop(tmp_file);
        std::fs::rename(&tmp_path, &path)?;
        #[cfg(unix)]
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(path)
}

/// Witness type proving a workspace path passed the operator trust boundary.
///
/// Functions that read repo-scoped executable or policy-affecting config
/// (such as `.morpheus/tiers.toml`, `.morpheus/models.toml`, or workspace
/// `reasonix.toml`) can accept `&TrustedWorkspace` so untrusted workspaces
/// cannot bypass trust by accident.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedWorkspace(PathBuf);

impl TrustedWorkspace {
    /// Verify that `workspace` is trusted by the operator (or `MORPHEUS_TRUST_WORKSPACE`).
    pub fn verify(workspace: &Path) -> Option<Self> {
        is_workspace_trusted(workspace).then(|| Self(canonical(workspace)))
    }

    /// Construct a witness when trust was already checked by an internal caller.
    pub(crate) fn from_verified_flag(workspace: &Path, trusted: bool) -> Option<Self> {
        trusted.then(|| Self(canonical(workspace)))
    }

    /// The verified, canonicalized workspace root path.
    pub fn path(&self) -> &Path {
        self.0.as_path()
    }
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
        if is_forbidden_trust_root(&entry).is_some() {
            return false;
        }
        workspace_path == entry || workspace_path.starts_with(&entry)
    })
}

/// Trust a workspace, persisting its canonical path in the user config.
pub fn trust_workspace(workspace: &Path) -> Result<PathBuf> {
    let workspace_path = canonical(workspace);
    if let Some(reason) = is_forbidden_trust_root(&workspace_path) {
        return Err(RuntimeError::Adapter(format!(
            "refusing to trust {reason} ({}); trust a specific project workspace instead",
            workspace_path.display()
        )));
    }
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
        let _guard = crate::test_support::env_lock();
        let root = crate::test_support::temp_dir("trust-roundtrip");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", root.join("xdg"));
        assert!(!is_workspace_trusted(&workspace));
        let trust_path = trust_workspace(&workspace).unwrap();
        assert!(is_workspace_trusted(&workspace));
        assert!(trusted_workspaces()
            .iter()
            .any(|path| path == &canonical(&workspace)));
        // Atomic write must leave no leftover temp files next to trusted-workspaces.toml.
        let parent = trust_path.parent().unwrap();
        let entries: Vec<String> = std::fs::read_dir(parent)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["trusted-workspaces.toml".to_string()]);

        assert!(untrust_workspace(&workspace).unwrap());
        assert!(!is_workspace_trusted(&workspace));
        match previous {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn trust_workspace_rejects_broad_parent_roots_fail_closed() {
        let _guard = crate::test_support::env_lock();
        let root = crate::test_support::temp_dir("trust-reject-roots");
        let xdg = root.join("xdg");
        let untrusted_sub = root.join("fresh-untrusted-repo");
        std::fs::create_dir_all(&untrusted_sub).unwrap();

        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let prev_trust_env = std::env::var_os(TRUST_ENV);
        std::env::set_var("XDG_CONFIG_HOME", &xdg);
        std::env::remove_var(TRUST_ENV);

        // Filesystem root `/` must be rejected.
        let root_err = trust_workspace(Path::new("/")).unwrap_err();
        assert!(
            root_err.to_string().contains("filesystem root"),
            "unexpected error for /: {root_err}"
        );

        // `$HOME` must be rejected.
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            let home_err = trust_workspace(&PathBuf::from(home)).unwrap_err();
            assert!(
                home_err.to_string().contains("home"),
                "unexpected error for $HOME: {home_err}"
            );
        }

        // System temp roots (`/tmp`, `/var/tmp`, `std::env::temp_dir()`) must be rejected.
        for tmp_root in [
            PathBuf::from("/tmp"),
            PathBuf::from("/var/tmp"),
            std::env::temp_dir(),
        ] {
            let err = trust_workspace(&tmp_root).unwrap_err();
            assert!(
                err.to_string().contains("temporary"),
                "unexpected error for {}: {err}",
                tmp_root.display()
            );
        }

        // Nothing was persisted, and the fresh subdirectory underneath `/tmp` remains untrusted.
        assert!(!trust_file_path().unwrap().exists());
        assert!(!is_workspace_trusted(&untrusted_sub));

        // Defense in depth: even if a legacy or tampered config file contains `/`,
        // `$HOME`, or `/tmp`, `is_workspace_trusted` refuses to honor them.
        let cfg_path = trust_file_path().unwrap();
        std::fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
        let mut forged = vec!["/".to_string(), "/tmp".to_string(), "/var/tmp".to_string()];
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            forged.push(PathBuf::from(home).to_string_lossy().into_owned());
        }
        let body = toml::to_string_pretty(&TrustedWorkspaces { workspaces: forged }).unwrap();
        std::fs::write(&cfg_path, body).unwrap();
        assert!(
            !is_workspace_trusted(&untrusted_sub),
            "broad parent entries in trusted-workspaces.toml must not auto-trust subdirs"
        );

        // A specific project subdirectory inside `/tmp` CAN still be trusted explicitly.
        trust_workspace(&untrusted_sub).unwrap();
        assert!(is_workspace_trusted(&untrusted_sub));

        match prev_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match prev_trust_env {
            Some(value) => std::env::set_var(TRUST_ENV, value),
            None => std::env::remove_var(TRUST_ENV),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn trust_workspace_rejects_symlink_pointing_to_forbidden_root() {
        use std::os::unix::fs::symlink;

        let _guard = crate::test_support::env_lock();
        let root = crate::test_support::temp_dir("trust-symlink-root");
        let link_to_tmp = root.join("sneaky-tmp-link");
        symlink(Path::new("/tmp"), &link_to_tmp).unwrap();

        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", root.join("xdg"));

        assert!(trust_workspace(&link_to_tmp).is_err());
        assert!(!trust_file_path().unwrap().exists());

        match prev_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn trusted_workspace_witness_gates_on_operator_trust() {
        let _guard = crate::test_support::env_lock();
        let root = crate::test_support::temp_dir("trust-witness");
        let workspace = root.join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        let prev_xdg = std::env::var_os("XDG_CONFIG_HOME");
        let prev_trust_env = std::env::var_os(TRUST_ENV);
        std::env::set_var("XDG_CONFIG_HOME", root.join("xdg"));
        std::env::remove_var(TRUST_ENV);

        assert!(TrustedWorkspace::verify(&workspace).is_none());
        trust_workspace(&workspace).unwrap();
        let witness = TrustedWorkspace::verify(&workspace).expect("trusted workspace witness");
        assert_eq!(witness.path(), canonical(&workspace).as_path());

        match prev_xdg {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
        match prev_trust_env {
            Some(value) => std::env::set_var(TRUST_ENV, value),
            None => std::env::remove_var(TRUST_ENV),
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
