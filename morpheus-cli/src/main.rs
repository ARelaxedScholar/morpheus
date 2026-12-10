//! `morpheus` — one coherent control pane over foreign agent harnesses.
//!
//! The binary is deliberately thin: it owns presentation and input parsing,
//! while every grant, sight, Mark and barricade decision flows through
//! `morpheus-runtime` into the verified `morpheus-core` gates.

mod cli;
mod commands;
mod learn;
mod pane;
mod pty_login;
mod theme;
mod tui;
mod tui_theme;
mod unlearn;

use clap::Parser;
use commands::CliError;
use morpheus_runtime::MorpheusEngine;
use serde_json::Value;
use std::path::PathBuf;
use std::process::ExitCode;

/// Process-wide context: workspace, tab, output mode, and the resolved theme.
pub struct App {
    pub dir: PathBuf,
    pub tab: String,
    pub json: bool,
    pub theme: theme::Theme,
    pub tui_theme_name: Option<String>,
    /// Explicit posture from `--permission`; `None` leaves the TUI/last-saved
    /// choice in charge.
    pub permission: Option<morpheus_runtime::PermissionPosture>,
}

impl App {
    /// Open the workspace engine for this tab. Host and tab names are reduced
    /// to safe filename segments; no two tabs share a ledger file.
    ///
    /// Every CLI subcommand and delegated `/team` run resolves the same
    /// isolated `/profile` store as the TUI: `MORPHEUS_PROFILE` wins, then the
    /// directory's pinned profile, then `default`. Role definitions still come
    /// from `<workspace>/profiles`, but ledger, receipts, cards, and transcripts
    /// never land in the workspace unless no profile root can be resolved.
    pub fn engine(&self) -> Result<MorpheusEngine, CliError> {
        let _ = morpheus_runtime::reload_custom_harnesses(Some(&self.dir));
        let host = sanitize_segment(&host_name(), "local");
        let tab = sanitize_segment(&self.tab, "main");
        let (profile, state_dir) = tui::resolve_cli_profile_state_dir(&self.dir);
        Ok(MorpheusEngine::open_with_profile(
            &self.dir, &state_dir, profile, host, tab,
        )?)
    }

    /// Emit either the human chrome or one machine-readable JSON document.
    pub fn emit(&self, human: impl AsRef<str>, value: Value) {
        if self.json {
            match serde_json::to_string_pretty(&value) {
                Ok(text) => println!("{text}"),
                Err(error) => eprintln!("json error: {error}"),
            }
        } else {
            println!("{}", human.as_ref());
        }
    }
}

struct McpProcessGuard;

impl Drop for McpProcessGuard {
    fn drop(&mut self) {
        morpheus_runtime::clear_mcp_caches();
    }
}

fn main() -> ExitCode {
    let _mcp_guard = McpProcessGuard;
    let cli = cli::Cli::parse();
    let theme = theme::Theme::detect(cli.no_color || cli.json);
    let tui_theme_name = cli.theme.or_else(|| std::env::var("MORPHEUS_THEME").ok());
    let tab = cli
        .tab
        .clone()
        .unwrap_or_else(|| default_tab_for(&cli.dir));
    let app = App {
        dir: cli.dir,
        tab,
        json: cli.json,
        theme,
        tui_theme_name,
        permission: cli.permission.map(Into::into),
    };

    match commands::dispatch(&app, cli.command) {
        Ok(code) => ExitCode::from(code as u8),
        Err(error) => {
            if app.json {
                let value = serde_json::json!({
                    "status": "error",
                    "error": error.to_string(),
                });
                println!("{}", serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".into()));
            } else {
                eprintln!("{} {}", app.theme.red("error:"), error);
            }
            ExitCode::from(1)
        }
    }
}

/// Best-effort machine name, used only to name this host's ledger file.
pub fn host_name() -> String {    std::env::var("HOSTNAME")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .unwrap_or_else(|| "local".to_string())
        .trim()
        .to_string()
}

/// Keep host/tab/file names printable and path-safe.
pub fn sanitize_segment(input: &str, fallback: &str) -> String {
    let cleaned: String = input
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('-');
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned.to_string()
    }
}

/// A stable, workspace-scoped default tab. Sessions are keyed by tab, so
/// scoping the default by the canonical workspace path keeps two repositories
/// from sharing (and silently resuming) the same transcript.
pub fn default_tab_for(dir: &std::path::Path) -> String {
    let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let name = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("session");
    let slug = sanitize_segment(name, "session");
    let digest = morpheus_runtime::sha256_hex(canonical.to_string_lossy().as_bytes());
    format!("{slug}-{}", &digest[..8])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morpheus-tab-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn default_tab_is_stable_and_workspace_scoped() {
        let first_dir = temp_dir("a");
        let second_dir = temp_dir("b");
        let scoped = default_tab_for(&first_dir);
        assert_eq!(scoped, default_tab_for(&first_dir));
        assert_ne!(scoped, default_tab_for(&second_dir));
        assert!(scoped.starts_with("morpheus-tab-a-"), "{scoped}");
        let _ = std::fs::remove_dir_all(first_dir);
        let _ = std::fs::remove_dir_all(second_dir);
    }
}
