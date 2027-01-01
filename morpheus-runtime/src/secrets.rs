//! Local secret store for provider keys.
//!
//! Keys normally come from the environment. This store is the fallback for
//! terminals that cannot export a variable for every local model: a 0600
//! `~/.config/morpheus/secrets.toml` mapping env names to values.
//!
//! Values are never printed, logged, or written to the ledger. Only the key
//! names are surfaced by `morpheus secrets list`.

use crate::error::{Result, RuntimeError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const SECRETS_FILE: &str = "secrets.toml";
/// Secrets are small; a huge file is a mistake or an attack, not data.
const MAX_SECRETS_BYTES: u64 = 256 * 1024;

/// Secret string wrapper whose `Debug` and `Display` implementations always
/// emit `"[REDACTED]"`, preventing accidental leakage into logs, panics, or
/// diagnostics.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl std::fmt::Display for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct SecretsFile {
    #[serde(default)]
    keys: BTreeMap<String, String>,
}

#[derive(Clone, Default)]
pub struct SecretStore {
    values: BTreeMap<String, SecretString>,
}

impl std::fmt::Debug for SecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretStore")
            .field("keys", &self.values.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl SecretStore {
    pub fn load() -> Result<Self> {
        Self::load_from(path().as_deref())
    }

    pub fn load_from(path: Option<&Path>) -> Result<Self> {
        let Some(path) = path.filter(|path| path.is_file()) else {
            return Ok(Self::default());
        };
        let size = std::fs::metadata(path)?.len();
        if size > MAX_SECRETS_BYTES {
            return Err(RuntimeError::InvalidProfile(format!(
                "secrets: {} is {size} bytes (max {MAX_SECRETS_BYTES})",
                path.display()
            )));
        }
        let text = std::fs::read_to_string(path)?;
        let file: SecretsFile = toml::from_str(&text).map_err(|error| {
            RuntimeError::InvalidProfile(format!("secrets: {}: {error}", path.display()))
        })?;
        Ok(Self {
            values: file
                .keys
                .into_iter()
                .map(|(k, v)| (k, SecretString::new(v)))
                .collect(),
        })
    }

    pub fn get(&self, env: &str) -> Option<&str> {
        self.values.get(env).map(SecretString::expose_secret)
    }

    pub fn names(&self) -> Vec<&str> {
        self.values.keys().map(String::as_str).collect()
    }

    pub fn set(&mut self, env: &str, value: &str) -> Result<()> {
        validate_env(env)?;
        if value.trim().is_empty() {
            return Err(RuntimeError::InvalidProfile(
                "secret value must not be empty".into(),
            ));
        }
        self.values
            .insert(env.to_string(), SecretString::new(value));
        Ok(())
    }

    pub fn remove(&mut self, env: &str) -> bool {
        self.values.remove(env).is_some()
    }

    /// Write atomically with 0600 permissions (0700 directory on Unix).
    pub fn save(&self) -> Result<PathBuf> {
        let path = path().ok_or_else(|| {
            RuntimeError::InvalidProfile(
                "cannot locate a config dir: set XDG_CONFIG_HOME or HOME".into(),
            )
        })?;
        self.save_to(&path)?;
        Ok(path)
    }

    fn save_to(&self, path: &Path) -> Result<()> {
        let file = SecretsFile {
            keys: self
                .values
                .iter()
                .map(|(k, v)| (k.clone(), v.expose_secret().to_string()))
                .collect(),
        };
        let text = toml::to_string_pretty(&file)
            .map_err(|error| RuntimeError::InvalidProfile(format!("secrets: {error}")))?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        create_secret_dir(parent)?;
        // Never follow a symlink planted at the destination: truncating through
        // it would overwrite an arbitrary user file.
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if meta.file_type().is_symlink() {
                return Err(RuntimeError::InvalidProfile(format!(
                    "refusing to write secrets through a symlink: {}",
                    path.display()
                )));
            }
        }
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|age| age.as_nanos())
            .unwrap_or(0);
        let tmp = parent.join(format!(
            ".{SECRETS_FILE}.tmp.{}.{unique}",
            std::process::id()
        ));
        write_private(&tmp, text.as_bytes())?;
        if let Err(error) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(error.into());
        }
        restrict_file(path)?;
        Ok(())
    }
}

/// Env names are the lookup key; reject anything that is not a shell identifier.
pub fn validate_env(env: &str) -> Result<()> {
    let valid = !env.is_empty()
        && env
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && env
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    if valid {
        Ok(())
    } else {
        Err(RuntimeError::InvalidProfile(format!(
            "invalid secret name {env:?}; use a shell env name like API_KEY_UNSLOTH"
        )))
    }
}

pub fn path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(xdg).join("morpheus").join(SECRETS_FILE));
    }
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".config")
                .join("morpheus")
                .join(SECRETS_FILE)
        })
}

/// Env first, then the store. Empty env names mean "no key required".
pub fn has_key(env: &str) -> bool {
    if env.trim().is_empty() {
        return true;
    }
    if std::env::var_os(env).is_some_and(|value| !value.is_empty()) {
        return true;
    }
    SecretStore::load()
        .ok()
        .and_then(|store| store.get(env).map(|_| true))
        .unwrap_or(false)
}

/// True when an existing secrets file is readable by group/other.
pub fn insecure_permissions() -> bool {
    let Some(path) = path().filter(|path| path.is_file()) else {
        return false;
    };
    #[cfg(unix)]
    let insecure = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|meta| meta.permissions().mode() & 0o077 != 0)
            .unwrap_or(false)
    };
    #[cfg(not(unix))]
    let insecure = {
        let _ = path;
        false
    };
    insecure
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    // `create_new` refuses an existing path, so a pre-planted symlink cannot
    // redirect the temp write either.
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    use std::io::Write;
    file.write_all(bytes)?;
    file.flush()?;
    Ok(())
}

fn create_secret_dir(parent: &Path) -> Result<()> {
    match std::fs::symlink_metadata(parent) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let meta = std::fs::metadata(parent)?;
                if meta.permissions().mode() & 0o777 != 0o700 {
                    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
                }
            }
            Ok(())
        }
        Err(err) => Err(err.into()),
        Ok(_) => {
            let meta = std::fs::metadata(parent)?;
            if !meta.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("secrets parent is not a directory: {}", parent.display()),
                )
                .into());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().readonly() || (meta.permissions().mode() & 0o200 == 0) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("secrets directory is read-only: {}", parent.display()),
                    )
                    .into());
                }
            }
            #[cfg(not(unix))]
            {
                if meta.permissions().readonly() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("secrets directory is read-only: {}", parent.display()),
                    )
                    .into());
                }
            }
            Ok(())
        }
    }
}

fn restrict_file(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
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
            "morpheus-secrets-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn round_trips_and_never_exposes_values_in_names() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("secrets.toml");
        let mut store = SecretStore::default();
        store.set("API_KEY_UNSLOTH", "sk-live-123").unwrap();
        store.set("OPENAI_API_KEY", "sk-openai").unwrap();
        // Save uses the global path, so write the same file shape directly for
        // this path-level test.
        let file = SecretsFile {
            keys: store
                .values
                .iter()
                .map(|(k, v)| (k.clone(), v.expose_secret().to_string()))
                .collect(),
        };
        std::fs::write(&path, toml::to_string_pretty(&file).unwrap()).unwrap();

        let loaded = SecretStore::load_from(Some(&path)).unwrap();
        assert_eq!(loaded.get("API_KEY_UNSLOTH"), Some("sk-live-123"));
        assert_eq!(loaded.names(), vec!["API_KEY_UNSLOTH", "OPENAI_API_KEY"]);
        assert!(loaded.names().iter().all(|name| !name.contains("sk-")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rejects_invalid_env_names_and_empty_values() {
        assert!(validate_env("API_KEY").is_ok());
        assert!(validate_env("_LOCAL").is_ok());
        assert!(validate_env("1KEY").is_err());
        assert!(validate_env("KEY-WITH-DASH").is_err());
        assert!(validate_env("").is_err());
        let mut store = SecretStore::default();
        assert!(store.set("API_KEY", "  ").is_err());
    }

    #[test]
    fn oversized_secrets_files_are_refused() {
        let dir = temp_dir("oversize");
        let path = dir.join("secrets.toml");
        std::fs::write(&path, "#".repeat((MAX_SECRETS_BYTES as usize) + 1)).unwrap();
        assert!(SecretStore::load_from(Some(&path)).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[cfg(unix)]
    fn refuses_to_write_through_a_symlink() {
        use std::os::unix::fs::symlink;
        let dir = temp_dir("symlink");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, "keep").unwrap();
        let link = dir.join("secrets.toml");
        symlink(&victim, &link).unwrap();
        let mut store = SecretStore::default();
        store.set("API_KEY", "value").unwrap();
        assert!(
            store.save_to(&link).is_err(),
            "symlink write must fail closed"
        );
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[cfg(unix)]
    fn saved_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("perms");
        let path = dir.join("secrets.toml");
        write_private(&path, b"x").unwrap();
        restrict_file(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[cfg(unix)]
    fn missing_nested_dir_is_created_with_0700() {
        use std::os::unix::fs::PermissionsExt;
        let base = temp_dir("nested-0700");
        let nested = base.join("config").join("morpheus");
        let path = nested.join("secrets.toml");
        let mut store = SecretStore::default();
        store.set("API_KEY", "secret-value").unwrap();
        store.save_to(&path).unwrap();

        let dir_mode = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let parent_mode = std::fs::metadata(base.join("config"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(parent_mode, 0o700);
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    #[cfg(unix)]
    fn readonly_parent_dir_fails_closed_without_mutating_mode() {
        use std::os::unix::fs::PermissionsExt;
        let base = temp_dir("readonly-dir");
        let ro_dir = base.join("morpheus");
        std::fs::create_dir_all(&ro_dir).unwrap();
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        let path = ro_dir.join("secrets.toml");
        let mut store = SecretStore::default();
        store.set("API_KEY", "secret-value").unwrap();
        let err = store.save_to(&path).unwrap_err();
        match err {
            RuntimeError::Io(io_err) => {
                assert_eq!(io_err.kind(), std::io::ErrorKind::PermissionDenied);
            }
            other => panic!("expected PermissionDenied io error, got {other:?}"),
        }

        let mode = std::fs::metadata(&ro_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o555,
            "read-only directory mode must never be mutated"
        );
        assert!(!path.exists(), "no partial secrets file should exist");

        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn restrict_file_propagates_errors() {
        let dir = temp_dir("restrict-err");
        let missing = dir.join("does-not-exist.toml");
        #[cfg(unix)]
        {
            let err = restrict_file(&missing).unwrap_err();
            assert!(matches!(err, RuntimeError::Io(_)));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn secret_string_and_store_debug_display_never_leak_values() {
        let secret = SecretString::new("sk-live-super-secret-value-999");
        assert_eq!(secret.expose_secret(), "sk-live-super-secret-value-999");
        let formatted = format!("{secret:?} {secret}");
        assert_eq!(formatted, "[REDACTED] [REDACTED]");
        assert!(!formatted.contains("sk-live-super-secret-value-999"));

        let mut store = SecretStore::default();
        store
            .set("OPENAI_API_KEY", "sk-openai-do-not-leak-12345")
            .unwrap();
        store
            .set("ANTHROPIC_API_KEY", "sk-ant-do-not-leak-67890")
            .unwrap();
        let store_debug = format!("{store:?}");
        assert!(store_debug.contains("OPENAI_API_KEY"));
        assert!(store_debug.contains("ANTHROPIC_API_KEY"));
        assert!(!store_debug.contains("sk-openai-do-not-leak-12345"));
        assert!(!store_debug.contains("sk-ant-do-not-leak-67890"));
    }
}
