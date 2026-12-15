//! `morpheus` — one coherent control pane over foreign agent harnesses.
//!
//! The binary is deliberately thin: it owns presentation and input parsing,
//! while every grant, sight, Mark and barricade decision flows through
//! `morpheus-runtime` into the verified `morpheus-core` gates.

mod cli;
mod commands;
mod doctor;
mod learn;
mod pane;
mod plan_turn;
mod pty_login;
mod theme;
mod tui;
mod tui_theme;
mod unlearn;
mod update;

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
    let tab = cli.tab.clone().unwrap_or_else(|| default_tab_for(&cli.dir));
    let app = App {
        dir: cli.dir,
        tab,
        json: cli.json,
        theme,
        tui_theme_name,
        permission: if cli.yolo {
            Some(morpheus_runtime::PermissionPosture::Allow)
        } else {
            cli.permission.map(Into::into)
        },
    };

    match commands::dispatch(&app, cli.command) {
        Ok(code) => ExitCode::from(code as u8),
        Err(error) => {
            if app.json {
                let value = serde_json::json!({
                    "status": "error",
                    "error": error.to_string(),
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".into())
                );
            } else {
                eprintln!("{} {}", app.theme.red("error:"), error);
            }
            ExitCode::from(1)
        }
    }
}

/// Best-effort machine name, used only to name this host's ledger file.
pub fn host_name() -> String {
    std::env::var("HOSTNAME")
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
    let canonical = canonical_workspace(dir);
    let name = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("session");
    let slug = sanitize_segment(name, "session");
    let digest = morpheus_runtime::sha256_hex(canonical.to_string_lossy().as_bytes());
    format!("{slug}-{}", &digest[..8])
}

/// Canonicalize the part of a path that exists, then re-attach the rest. `init`
/// names a session before it creates the workspace, and the directory has to
/// name the same session afterwards (`--dir rel/new init` then `--dir rel/new`
/// used to hash two different paths).
fn canonical_workspace(dir: &std::path::Path) -> std::path::PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(dir) {
        return canonical;
    }
    let absolute = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(dir))
            .unwrap_or_else(|_| dir.to_path_buf())
    };
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut current = absolute.clone();
    loop {
        if let Ok(base) = std::fs::canonicalize(&current) {
            let mut out = base.clone();
            for part in tail.iter().rev() {
                // The missing tail is normalised lexically against the resolved
                // ancestor: `.` vanishes and `..` cancels the component before
                // it, climbing above `base` when the OS would climb too.
                if part.as_os_str() == std::ffi::OsStr::new(".") {
                    continue;
                }
                if part.as_os_str() == std::ffi::OsStr::new("..") {
                    // `..` in the missing tail climbs past the resolved
                    // ancestor exactly as `create_dir_all`/`canonicalize` will:
                    // only the filesystem root stops it (`PathBuf::pop` is a
                    // no-op there), never `base`.
                    out.pop();
                    continue;
                }
                out.push(part);
            }
            return out;
        }
        // Peel the last component. `file_name()` returns `None` for a path that
        // ends in `..`, so walk components instead and keep `..` in the tail.
        let step = current
            .components()
            .next_back()
            .map(|component| match component {
                std::path::Component::Normal(name) => (true, Some(name.to_os_string())),
                std::path::Component::ParentDir => (true, Some(std::ffi::OsString::from(".."))),
                std::path::Component::CurDir => (true, None),
                _ => (false, None),
            });
        match step {
            Some((true, Some(part))) => {
                tail.push(part);
                current.pop();
            }
            Some((true, None)) => {
                current.pop();
            }
            _ => return absolute,
        }
    }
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

    #[test]
    fn a_missing_workspace_uses_the_tab_it_will_have_once_created() {
        let root = temp_dir("missing");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        // `--dir rel/new init` names the session before the directory exists.
        let missing = root.join("new/deep");
        let before = default_tab_for(&missing);
        std::fs::create_dir_all(&missing).unwrap();
        assert_eq!(before, default_tab_for(&missing), "init tab must be reused");

        // The same directory spelled with `..` resolves to the same session.
        let lexical = repo.join("..").join("later");
        let before = default_tab_for(&lexical);
        std::fs::create_dir_all(&lexical).unwrap();
        assert_eq!(before, default_tab_for(&lexical));

        // A missing sibling before `..` cancels lexically: `missing/../fresh`
        // names `fresh`, before and after `init` creates the directories.
        let cancelled = root.join("missing").join("..").join("fresh");
        let target = root.join("fresh");
        assert_eq!(default_tab_for(&cancelled), default_tab_for(&target));
        std::fs::create_dir_all(&cancelled).unwrap();
        assert_eq!(default_tab_for(&cancelled), default_tab_for(&target));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_missing_tail_climbs_with_parent_steps_the_way_the_os_will() {
        let root = temp_dir("parents");
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();

        // `a/missing/../../x` climbs out of the missing tail and out of `work`
        // itself: the OS creates `work/x`, so `init` must hash that path, not a
        // tail clamped below `work`.
        std::fs::create_dir_all(work.join("a")).unwrap();
        let climbing = work.join("a/missing/../../x");
        let before = default_tab_for(&climbing);
        assert_eq!(before, default_tab_for(&work.join("x")));
        std::fs::create_dir_all(&climbing).unwrap();
        assert_eq!(
            before,
            default_tab_for(&climbing),
            "init tab must be reused"
        );

        // A tail that ends in `..` climbs the same way.
        let lone = work.join("new2/../..");
        let before = default_tab_for(&lone);
        assert_eq!(before, default_tab_for(&root));
        std::fs::create_dir_all(&lone).unwrap();
        assert_eq!(before, default_tab_for(&lone));

        // And `..` right after a missing component cancels only that component.
        let sibling = work.join("missing/../fresh");
        let before = default_tab_for(&sibling);
        assert_eq!(before, default_tab_for(&work.join("fresh")));
        std::fs::create_dir_all(&sibling).unwrap();
        assert_eq!(before, default_tab_for(&sibling));

        let _ = std::fs::remove_dir_all(root);
    }
}
