//! Extensible TOML theme engine for the Morpheus Ratatui control pane.
//!
//! Ships six curated built-in palettes (`morpheus`, `tokyo-night`,
//! `catppuccin-mocha`, `gruvbox`, `nord`, `transparent`) and loads custom user
//! themes seamlessly from `.morpheus/themes/<name>.toml`,
//! `~/.config/morpheus/themes/<name>.toml`, or `.morpheus/theme.toml`.

use ratatui::style::Color;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Semantic color palette for the Morpheus TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiPalette {
    pub name: String,
    pub bg: Color,
    pub surface: Color,
    pub surface_alt: Color,
    pub text: Color,
    pub text_dim: Color,
    pub muted: Color,
    pub accent: Color,
    pub accent_alt: Color,
    pub success: Color,
    pub warning: Color,
    pub error: Color,
    pub code_fg: Color,
}

#[derive(Debug, Default, Deserialize)]
struct ThemeFile {
    name: Option<String>,
    base: Option<String>,
    bg: Option<String>,
    surface: Option<String>,
    surface_alt: Option<String>,
    text: Option<String>,
    text_dim: Option<String>,
    muted: Option<String>,
    accent: Option<String>,
    accent_alt: Option<String>,
    success: Option<String>,
    warning: Option<String>,
    error: Option<String>,
    code_fg: Option<String>,
}

pub const BUILTIN_THEMES: &[&str] = &[
    "morpheus",
    "tokyo-night",
    "catppuccin-mocha",
    "gruvbox",
    "nord",
    "transparent",
];

impl TuiPalette {
    /// Built-in Morpheus palette: deep obsidian slate, electric teal, calm violet.
    pub fn morpheus() -> Self {
        Self {
            name: "morpheus".into(),
            bg: Color::Rgb(13, 17, 23),
            surface: Color::Rgb(22, 27, 34),
            surface_alt: Color::Rgb(28, 35, 45),
            text: Color::Rgb(230, 237, 243),
            text_dim: Color::Rgb(155, 168, 182),
            muted: Color::Rgb(101, 115, 130),
            accent: Color::Rgb(45, 212, 191),
            accent_alt: Color::Rgb(167, 139, 250),
            success: Color::Rgb(52, 211, 153),
            warning: Color::Rgb(251, 191, 36),
            error: Color::Rgb(248, 113, 113),
            code_fg: Color::Rgb(125, 211, 252),
        }
    }

    pub fn tokyo_night() -> Self {
        Self {
            name: "tokyo-night".into(),
            bg: Color::Rgb(26, 27, 38),
            surface: Color::Rgb(36, 40, 59),
            surface_alt: Color::Rgb(41, 46, 66),
            text: Color::Rgb(192, 202, 245),
            text_dim: Color::Rgb(169, 177, 214),
            muted: Color::Rgb(86, 95, 137),
            accent: Color::Rgb(122, 162, 247),
            accent_alt: Color::Rgb(187, 154, 247),
            success: Color::Rgb(158, 206, 106),
            warning: Color::Rgb(224, 175, 104),
            error: Color::Rgb(247, 118, 142),
            code_fg: Color::Rgb(125, 207, 255),
        }
    }

    pub fn catppuccin_mocha() -> Self {
        Self {
            name: "catppuccin-mocha".into(),
            bg: Color::Rgb(30, 30, 46),
            surface: Color::Rgb(49, 50, 68),
            surface_alt: Color::Rgb(69, 71, 90),
            text: Color::Rgb(205, 214, 244),
            text_dim: Color::Rgb(166, 173, 200),
            muted: Color::Rgb(108, 112, 134),
            accent: Color::Rgb(203, 166, 247),
            accent_alt: Color::Rgb(137, 180, 250),
            success: Color::Rgb(166, 227, 161),
            warning: Color::Rgb(249, 226, 175),
            error: Color::Rgb(243, 139, 168),
            code_fg: Color::Rgb(148, 226, 213),
        }
    }

    pub fn gruvbox() -> Self {
        Self {
            name: "gruvbox".into(),
            bg: Color::Rgb(29, 32, 33),
            surface: Color::Rgb(40, 40, 40),
            surface_alt: Color::Rgb(60, 56, 54),
            text: Color::Rgb(235, 219, 178),
            text_dim: Color::Rgb(189, 174, 147),
            muted: Color::Rgb(146, 131, 116),
            accent: Color::Rgb(254, 128, 25),
            accent_alt: Color::Rgb(142, 192, 124),
            success: Color::Rgb(184, 187, 38),
            warning: Color::Rgb(250, 189, 47),
            error: Color::Rgb(251, 73, 52),
            code_fg: Color::Rgb(131, 165, 152),
        }
    }

    pub fn nord() -> Self {
        Self {
            name: "nord".into(),
            bg: Color::Rgb(46, 52, 64),
            surface: Color::Rgb(59, 66, 82),
            surface_alt: Color::Rgb(67, 76, 94),
            text: Color::Rgb(236, 239, 244),
            text_dim: Color::Rgb(216, 222, 233),
            muted: Color::Rgb(129, 161, 193),
            accent: Color::Rgb(136, 192, 208),
            accent_alt: Color::Rgb(180, 142, 173),
            success: Color::Rgb(163, 190, 140),
            warning: Color::Rgb(235, 203, 139),
            error: Color::Rgb(191, 97, 106),
            code_fg: Color::Rgb(143, 188, 187),
        }
    }

    /// Native terminal / Stylix-friendly palette using `Color::Reset` backgrounds.
    pub fn transparent() -> Self {
        Self {
            name: "transparent".into(),
            bg: Color::Reset,
            surface: Color::Reset,
            surface_alt: Color::Reset,
            text: Color::Reset,
            text_dim: Color::Gray,
            muted: Color::DarkGray,
            accent: Color::Cyan,
            accent_alt: Color::Magenta,
            success: Color::Green,
            warning: Color::Yellow,
            error: Color::Red,
            code_fg: Color::LightCyan,
        }
    }

    /// Subtle tinted selection background derived from `bg` + `accent` so
    /// selected text preserves syntax foreground colors without a harsh neon
    /// block. Returns `None` on transparent/non-RGB themes so callers can fall
    /// back to `Modifier::REVERSED`.
    pub fn selection_bg(&self) -> Option<Color> {
        match (self.bg, self.accent) {
            (Color::Rgb(br, bg, bb), Color::Rgb(ar, ag, ab)) => {
                let mix = |b: u8, a: u8| -> u8 {
                    let b = u16::from(b);
                    let a = u16::from(a);
                    ((b * 72 + a * 28 + 50) / 100) as u8
                };
                Some(Color::Rgb(mix(br, ar), mix(bg, ag), mix(bb, ab)))
            }
            _ => None,
        }
    }

    pub fn builtin(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "morpheus" | "default" => Some(Self::morpheus()),
            "tokyo-night" | "tokyonight" | "tokyo_night" => Some(Self::tokyo_night()),
            "catppuccin-mocha" | "catppuccin" | "mocha" => Some(Self::catppuccin_mocha()),
            "gruvbox" => Some(Self::gruvbox()),
            "nord" => Some(Self::nord()),
            "transparent" | "stylix" | "native" | "reset" => Some(Self::transparent()),
            _ => None,
        }
    }

    /// Resolve a theme by optional explicit name, checking custom TOML files
    /// before built-ins, and falling back to `.morpheus/theme.toml` or `morpheus`.
    pub fn resolve(workspace_dir: &Path, requested: Option<&str>) -> Result<Self, String> {
        if let Some(name) = requested {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                for candidate in custom_theme_candidates(workspace_dir, trimmed) {
                    if candidate.is_file() {
                        return Self::from_toml_file(&candidate, trimmed);
                    }
                }
                if let Some(builtin) = Self::builtin(trimmed) {
                    return Ok(builtin);
                }
                let available = available_themes(workspace_dir).join(", ");
                return Err(format!(
                    "unknown theme '{trimmed}' (available: {available})"
                ));
            }
        }

        // Workspace default override: `.morpheus/theme.toml`
        let workspace_default = workspace_dir.join(".morpheus").join("theme.toml");
        if workspace_default.is_file() {
            if let Ok(palette) = Self::from_toml_file(&workspace_default, "custom") {
                return Ok(palette);
            }
        }

        Ok(Self::morpheus())
    }

    fn from_toml_file(path: &Path, fallback_name: &str) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|error| format!("failed to read theme {}: {error}", path.display()))?;
        Self::from_toml_str(&raw, fallback_name)
    }

    pub fn from_toml_str(raw: &str, fallback_name: &str) -> Result<Self, String> {
        let parsed: ThemeFile =
            toml::from_str(raw).map_err(|error| format!("invalid theme TOML: {error}"))?;
        let mut palette = parsed
            .base
            .as_deref()
            .and_then(Self::builtin)
            .unwrap_or_else(Self::morpheus);

        palette.name = parsed.name.unwrap_or_else(|| fallback_name.to_string());
        apply_color(&mut palette.bg, parsed.bg.as_deref())?;
        apply_color(&mut palette.surface, parsed.surface.as_deref())?;
        apply_color(&mut palette.surface_alt, parsed.surface_alt.as_deref())?;
        apply_color(&mut palette.text, parsed.text.as_deref())?;
        apply_color(&mut palette.text_dim, parsed.text_dim.as_deref())?;
        apply_color(&mut palette.muted, parsed.muted.as_deref())?;
        apply_color(&mut palette.accent, parsed.accent.as_deref())?;
        apply_color(&mut palette.accent_alt, parsed.accent_alt.as_deref())?;
        apply_color(&mut palette.success, parsed.success.as_deref())?;
        apply_color(&mut palette.warning, parsed.warning.as_deref())?;
        apply_color(&mut palette.error, parsed.error.as_deref())?;
        apply_color(&mut palette.code_fg, parsed.code_fg.as_deref())?;
        Ok(palette)
    }
}

/// List all built-in themes plus any `.toml` themes discovered in workspace or
/// `~/.config/morpheus/themes/`.
pub fn available_themes(workspace_dir: &Path) -> Vec<String> {
    let mut names: BTreeSet<String> = BUILTIN_THEMES.iter().map(|s| (*s).to_string()).collect();
    for dir in theme_search_dirs(workspace_dir) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|ext| ext.to_str()) == Some("toml") {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        names.insert(stem.to_string());
                    }
                }
            }
        }
    }
    names.into_iter().collect()
}

fn theme_search_dirs(workspace_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![workspace_dir.join(".morpheus").join("themes")];
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            dirs.push(PathBuf::from(xdg).join("morpheus").join("themes"));
        }
    } else if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            dirs.push(
                PathBuf::from(home)
                    .join(".config")
                    .join("morpheus")
                    .join("themes"),
            );
        }
    }
    dirs
}

fn custom_theme_candidates(workspace_dir: &Path, name: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let direct = PathBuf::from(name);
    if direct.is_file() {
        out.push(direct);
    }
    let file_name = if name.ends_with(".toml") {
        name.to_string()
    } else {
        format!("{name}.toml")
    };
    for dir in theme_search_dirs(workspace_dir) {
        out.push(dir.join(&file_name));
    }
    out
}

fn apply_color(target: &mut Color, spec: Option<&str>) -> Result<(), String> {
    if let Some(raw) = spec {
        *target = parse_color(raw)?;
    }
    Ok(())
}

pub fn parse_color(raw: &str) -> Result<Color, String> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6 {
            let r = u8::from_str_radix(&hex[0..2], 16)
                .map_err(|_| format!("invalid hex color '{raw}'"))?;
            let g = u8::from_str_radix(&hex[2..4], 16)
                .map_err(|_| format!("invalid hex color '{raw}'"))?;
            let b = u8::from_str_radix(&hex[4..6], 16)
                .map_err(|_| format!("invalid hex color '{raw}'"))?;
            return Ok(Color::Rgb(r, g, b));
        }
        return Err(format!("expected #rrggbb hex color, got '{raw}'"));
    }

    match s.to_ascii_lowercase().as_str() {
        "reset" | "transparent" | "default" => Ok(Color::Reset),
        "black" => Ok(Color::Black),
        "red" => Ok(Color::Red),
        "green" => Ok(Color::Green),
        "yellow" => Ok(Color::Yellow),
        "blue" => Ok(Color::Blue),
        "magenta" => Ok(Color::Magenta),
        "cyan" => Ok(Color::Cyan),
        "gray" | "grey" => Ok(Color::Gray),
        "dark_gray" | "darkgray" | "dark_grey" => Ok(Color::DarkGray),
        "light_red" | "lightred" => Ok(Color::LightRed),
        "light_green" | "lightgreen" => Ok(Color::LightGreen),
        "light_yellow" | "lightyellow" => Ok(Color::LightYellow),
        "light_blue" | "lightblue" => Ok(Color::LightBlue),
        "light_magenta" | "lightmagenta" => Ok(Color::LightMagenta),
        "light_cyan" | "lightcyan" => Ok(Color::LightCyan),
        "white" => Ok(Color::White),
        _ => Err(format!("unknown color '{raw}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_and_transparent_toml_theme() {
        let toml_src = r##"
            name = "neon-glass"
            base = "tokyo-night"
            bg = "transparent"
            accent = "#00ffcc"
            error = "#ff3366"
        "##;
        let palette = TuiPalette::from_toml_str(toml_src, "fallback").expect("theme parses");
        assert_eq!(palette.name, "neon-glass");
        assert_eq!(palette.bg, Color::Reset);
        assert_eq!(palette.accent, Color::Rgb(0, 255, 204));
        assert_eq!(palette.error, Color::Rgb(255, 51, 102));
        // Inherited from tokyo-night base
        assert_eq!(palette.surface, TuiPalette::tokyo_night().surface);
    }

    #[test]
    fn resolves_all_builtins() {
        for name in BUILTIN_THEMES {
            let p = TuiPalette::builtin(name).expect("builtin exists");
            assert_eq!(p.name, *name);
        }
    }
}
