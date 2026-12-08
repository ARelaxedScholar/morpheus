//! `morpheus` — one coherent control pane over foreign agent harnesses.
//!
//! The binary is deliberately thin: it owns presentation and input parsing,
//! while every grant, sight, Mark and barricade decision flows through
//! `morpheus-runtime` into the verified `morpheus-core` gates.

mod cli;
mod commands;
mod pane;
mod theme;
mod tui;
mod tui_theme;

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
}

impl App {
    /// Open the workspace engine for this tab. Host and tab names are reduced
    /// to safe filename segments; no two tabs share a ledger file.
    pub fn engine(&self) -> Result<MorpheusEngine, CliError> {
        let host = sanitize_segment(&host_name(), "local");
        let tab = sanitize_segment(&self.tab, "main");
        Ok(MorpheusEngine::open(&self.dir, host, tab)?)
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

fn main() -> ExitCode {
    let cli = cli::Cli::parse();
    let theme = theme::Theme::detect(cli.no_color || cli.json);
    let tui_theme_name = cli.theme.or_else(|| std::env::var("MORPHEUS_THEME").ok());
    let app = App {
        dir: cli.dir,
        tab: cli.tab,
        json: cli.json,
        theme,
        tui_theme_name,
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
