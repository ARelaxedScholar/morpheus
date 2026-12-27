//! User keybindings with `when` contexts.
//!
//! Stolen at the idea level from t1code's terminal client, but scoped to
//! Morpheus' policy: only **global commands** are rebindable, and only with a
//! modifier (or `F1`–`F12`). Unmodified typing keys stay reserved so a bad
//! config can never break the composer.
//!
//! Config lives at `~/.config/morpheus/keybindings.json`, or a trusted
//! `<workspace>/.morpheus/keybindings.json`. Rules are evaluated **last match
//! wins**, matching t1code. `mod` is `ctrl` on every platform: Morpheus is
//! terminal-first and its defaults are ctrl-based, so a Mac user is never
//! silently moved to `cmd`.

use crate::error::{Result, RuntimeError};
use crate::trust::is_workspace_trusted;
use serde::Deserialize;
use std::path::{Path, PathBuf};

pub const KEYBINDINGS_FILE: &str = "keybindings.json";
/// A config larger than this is refused outright: it is a shortcut list, not a
/// data store, and unbounded reads are an easy way to wedge the TUI.
const MAX_KEYBINDINGS_BYTES: u64 = 256 * 1024;

/// Global commands the TUI knows how to execute. Anything else is ignored with
/// a warning rather than executed blindly.
pub const KNOWN_COMMANDS: &[&str] = &[
    "app.models",
    "app.team",
    "app.tools",
    "app.inspector",
    "app.agents",
    "app.plan",
    "app.suspend",
    "app.keybindings",
    "app.voice",
    "app.stash",
    "app.ask",
    "app.palette",
    "app.inbox",
    "app.gitview",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyEvent {
    /// Normalised key name (`p`, `enter`, `f5`, `pageup`, …).
    pub key: String,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chord {
    pub key: String,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    pub uses_mod: bool,
}

impl Chord {
    fn matches(&self, event: &KeyEvent) -> bool {
        let expected_ctrl = self.ctrl || self.uses_mod;
        let expected_meta = self.meta;
        self.key == event.key
            && expected_ctrl == event.ctrl
            && expected_meta == event.meta
            && self.shift == event.shift
            && self.alt == event.alt
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum When {
    Ident(String),
    Not(Box<When>),
    And(Box<When>, Box<When>),
    Or(Box<When>, Box<When>),
}

impl When {
    pub fn eval(&self, context: &Context) -> bool {
        match self {
            When::Ident(name) => context.get(name),
            When::Not(inner) => !inner.eval(context),
            When::And(left, right) => left.eval(context) && right.eval(context),
            When::Or(left, right) => left.eval(context) || right.eval(context),
        }
    }
}

/// Boolean context keys a `when` clause may reference. Unknown names are
/// `false`, so a typo disables a rule instead of enabling it.
#[derive(Debug, Clone, Copy, Default)]
pub struct Context {
    pub modal_open: bool,
    pub busy: bool,
    pub dry_run: bool,
    pub orchestrator: bool,
    pub composer_empty: bool,
}

impl Context {
    pub fn get(&self, name: &str) -> bool {
        match name {
            "modalOpen" | "modal_open" => self.modal_open,
            "busy" => self.busy,
            "dryRun" | "dry_run" => self.dry_run,
            "orchestrator" => self.orchestrator,
            "composerEmpty" | "composer_empty" => self.composer_empty,
            "true" => true,
            "false" => false,
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Binding {
    pub chord: Chord,
    pub command: String,
    pub when: Option<When>,
    pub when_source: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Keymap {
    pub bindings: Vec<Binding>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct KeymapLoad {
    pub keymap: Keymap,
    pub source: Option<PathBuf>,
    pub workspace_ignored_untrusted: bool,
}

impl Keymap {
    pub fn defaults() -> Self {
        let rules: &[(&str, &str, Option<&str>)] = &[
            ("mod+p", "app.models", None),
            ("mod+g", "app.team", None),
            ("mod+o", "app.tools", None),
            ("mod+i", "app.inspector", None),
            ("mod+k", "app.palette", Some("composerEmpty")),
            ("alt+k", "app.palette", None),
            ("alt+n", "app.inbox", None),
            ("alt+g", "app.gitview", None),
            ("alt+a", "app.agents", None),
            ("alt+p", "app.plan", None),
            ("mod+z", "app.suspend", None),
        ];
        let mut keymap = Keymap::default();
        for (key, command, when_raw) in rules {
            if let Ok(chord) = parse_chord(key) {
                let when = when_raw.and_then(|expr| parse_when(expr).ok());
                keymap.bindings.push(Binding {
                    chord,
                    command: (*command).into(),
                    when,
                    when_source: when_raw.map(str::to_string),
                });
            }
        }
        keymap
    }

    /// Parse a JSON array of `{key, command, when?}` rules. Invalid individual
    /// rules are skipped with a warning; invalid JSON is a hard error so the
    /// caller can keep defaults and say why.
    pub fn parse(text: &str) -> Result<Self> {
        #[derive(Deserialize)]
        struct RawRule {
            key: String,
            command: String,
            #[serde(default)]
            when: Option<String>,
        }

        let rules: Vec<RawRule> = serde_json::from_str(text).map_err(|error| {
            RuntimeError::InvalidProfile(format!("keybindings: invalid JSON: {error}"))
        })?;
        let mut keymap = Keymap::default();
        for (index, rule) in rules.into_iter().enumerate() {
            let command = rule.command.trim().to_string();
            if command.is_empty() {
                keymap
                    .warnings
                    .push(format!("rule {}: empty command", index + 1));
                continue;
            }
            if !KNOWN_COMMANDS.contains(&command.as_str()) {
                keymap.warnings.push(format!(
                    "rule {}: unknown command {command:?} (known: {})",
                    index + 1,
                    KNOWN_COMMANDS.join(", ")
                ));
                continue;
            }
            let chord = match parse_chord(&rule.key) {
                Ok(chord) => chord,
                Err(error) => {
                    keymap.warnings.push(format!("rule {}: {error}", index + 1));
                    continue;
                }
            };
            if !has_modifier(&chord) && !is_function_key(&chord.key) {
                keymap.warnings.push(format!(
                    "rule {}: {:?} is reserved for typing; add ctrl/alt/meta or use F1–F12",
                    index + 1,
                    rule.key
                ));
                continue;
            }
            let when = match rule.when.as_deref() {
                None | Some("") => None,
                Some(source) => match parse_when(source) {
                    Ok(when) => Some(when),
                    Err(error) => {
                        keymap
                            .warnings
                            .push(format!("rule {}: when: {error}", index + 1));
                        continue;
                    }
                },
            };
            keymap.bindings.push(Binding {
                chord,
                command,
                when,
                when_source: rule.when.filter(|source| !source.trim().is_empty()),
            });
        }
        Ok(keymap)
    }

    /// Last matching rule wins. `None` means "not bound; use built-in editing".
    pub fn resolve(&self, event: &KeyEvent, context: &Context) -> Option<&str> {
        self.bindings
            .iter()
            .rev()
            .find(|binding| {
                binding.chord.matches(event)
                    && binding.when.as_ref().is_none_or(|when| when.eval(context))
            })
            .map(|binding| binding.command.as_str())
    }
}

fn has_modifier(chord: &Chord) -> bool {
    chord.ctrl || chord.alt || chord.meta || chord.uses_mod
}

fn is_function_key(key: &str) -> bool {
    key.len() > 1
        && key.starts_with('f')
        && key[1..]
            .parse::<u8>()
            .is_ok_and(|number| (1..=12).contains(&number))
}

pub fn user_keybindings_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(xdg).join("morpheus").join(KEYBINDINGS_FILE));
    }
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".config")
                .join("morpheus")
                .join(KEYBINDINGS_FILE)
        })
}

pub fn workspace_keybindings_path(workspace: impl AsRef<Path>) -> PathBuf {
    workspace.as_ref().join(".morpheus").join(KEYBINDINGS_FILE)
}

/// Workspace bindings win only when the workspace is trusted; otherwise the user
/// file is used and the caller can explain why.
pub fn load(workspace: impl AsRef<Path>) -> Result<KeymapLoad> {
    let workspace = workspace.as_ref();
    let ws_path = workspace_keybindings_path(workspace);
    let trusted = ws_path.is_file() && is_workspace_trusted(workspace);
    load_from(user_keybindings_path().as_deref(), Some(&ws_path), trusted)
}

fn load_from(
    user_path: Option<&Path>,
    workspace_path: Option<&Path>,
    workspace_trusted: bool,
) -> Result<KeymapLoad> {
    let mut load = KeymapLoad {
        keymap: Keymap::defaults(),
        source: None,
        workspace_ignored_untrusted: false,
    };
    if let Some(ws_path) = workspace_path.filter(|path| path.is_file()) {
        if !workspace_trusted {
            load.workspace_ignored_untrusted = true;
        } else {
            load.keymap = read_keymap(ws_path)?;
            load.source = Some(ws_path.to_path_buf());
            return Ok(load);
        }
    }
    if let Some(user_path) = user_path.filter(|path| path.is_file()) {
        load.keymap = read_keymap(user_path)?;
        load.source = Some(user_path.to_path_buf());
    }
    Ok(load)
}

fn read_keymap(path: &Path) -> Result<Keymap> {
    let size = std::fs::metadata(path)?.len();
    if size > MAX_KEYBINDINGS_BYTES {
        return Err(RuntimeError::InvalidProfile(format!(
            "keybindings: {} is {size} bytes (max {MAX_KEYBINDINGS_BYTES})",
            path.display()
        )));
    }
    let text = std::fs::read_to_string(path)?;
    Keymap::parse(&text)
}

/// `mod` is ctrl everywhere; `cmd`/`meta` are explicit.
pub fn parse_chord(raw: &str) -> std::result::Result<Chord, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("empty key".into());
    }
    let parts: Vec<&str> = raw.split('+').map(str::trim).collect();
    if parts.iter().any(|part| part.is_empty()) {
        return Err(format!("invalid chord {raw:?}"));
    }
    let Some((key_part, modifiers)) = parts.split_last() else {
        return Err("empty key".into());
    };
    let mut chord = Chord {
        key: normalize_key(key_part)?,
        ctrl: false,
        alt: false,
        shift: false,
        meta: false,
        uses_mod: false,
    };
    for modifier in modifiers {
        match modifier.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => chord.ctrl = true,
            "alt" | "option" | "opt" => chord.alt = true,
            "shift" => chord.shift = true,
            "meta" | "cmd" | "command" | "super" | "win" => chord.meta = true,
            "mod" => chord.uses_mod = true,
            other => return Err(format!("unknown modifier {other:?}")),
        }
    }
    if chord.key == "plus" {
        chord.key = "+".into();
    }
    Ok(chord)
}

fn normalize_key(raw: &str) -> std::result::Result<String, String> {
    let key = raw.trim().to_ascii_lowercase();
    let normalized = match key.as_str() {
        "" => return Err("missing key".into()),
        "esc" | "escape" => "escape",
        "return" | "enter" => "enter",
        "space" | "spacebar" => "space",
        "tab" => "tab",
        "backtab" => "backtab",
        "backspace" => "backspace",
        "delete" | "del" => "delete",
        "insert" | "ins" => "insert",
        "up" | "down" | "left" | "right" => key.as_str(),
        "home" | "end" => key.as_str(),
        "pageup" | "pgup" => "pageup",
        "pagedown" | "pgdn" => "pagedown",
        "+" | "plus" => "plus",
        other if other.len() == 1 => other,
        other if other.starts_with('f') && other[1..].parse::<u8>().is_ok() => other,
        other => return Err(format!("unknown key {other:?}")),
    };
    // Borrowed matches above need an owned copy.
    Ok(normalized.to_string())
}

/// `!`, `&&`, `||`, parentheses, identifiers. Precedence: `!` > `&&` > `||`.
pub fn parse_when(raw: &str) -> std::result::Result<When, String> {
    let mut parser = WhenParser {
        chars: raw.chars().collect(),
        pos: 0,
        depth: 0,
    };
    let expr = parser.parse_or()?;
    parser.skip_ws();
    if parser.pos != parser.chars.len() {
        return Err(format!("unexpected trailing input at {}", parser.pos));
    }
    Ok(expr)
}

/// Deep `!`/parenthesis nesting is cheap to write and expensive to recurse
/// through; a malicious config must not be able to overflow the TUI stack.
const MAX_WHEN_DEPTH: usize = 64;

struct WhenParser {
    chars: Vec<char>,
    pos: usize,
    depth: usize,
}

impl WhenParser {
    fn skip_ws(&mut self) {
        while self.chars.get(self.pos).is_some_and(|c| c.is_whitespace()) {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn parse_or(&mut self) -> std::result::Result<When, String> {
        let mut left = self.parse_and()?;
        loop {
            self.skip_ws();
            if self.chars[self.pos..].starts_with(&['|', '|']) {
                self.pos += 2;
                let right = self.parse_and()?;
                left = When::Or(Box::new(left), Box::new(right));
            } else {
                return Ok(left);
            }
        }
    }

    fn parse_and(&mut self) -> std::result::Result<When, String> {
        let mut left = self.parse_unary()?;
        loop {
            self.skip_ws();
            if self.chars[self.pos..].starts_with(&['&', '&']) {
                self.pos += 2;
                let right = self.parse_unary()?;
                left = When::And(Box::new(left), Box::new(right));
            } else {
                return Ok(left);
            }
        }
    }

    fn parse_unary(&mut self) -> std::result::Result<When, String> {
        self.skip_ws();
        self.depth += 1;
        if self.depth > MAX_WHEN_DEPTH {
            return Err(format!("expression nests deeper than {MAX_WHEN_DEPTH}"));
        }
        let result = match self.peek() {
            Some('!') => {
                self.pos += 1;
                Ok(When::Not(Box::new(self.parse_unary()?)))
            }
            Some('(') => {
                self.pos += 1;
                let inner = self.parse_or()?;
                self.skip_ws();
                if self.peek() != Some(')') {
                    return Err("missing ')'".into());
                }
                self.pos += 1;
                Ok(inner)
            }
            Some(_) => self.parse_ident(),
            None => Err("unexpected end of expression".into()),
        };
        self.depth = self.depth.saturating_sub(1);
        result
    }

    fn parse_ident(&mut self) -> std::result::Result<When, String> {
        let start = self.pos;
        while self
            .peek()
            .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
        {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(format!("expected identifier at {}", self.pos));
        }
        Ok(When::Ident(self.chars[start..self.pos].iter().collect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morpheus-keymap-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn event(key: &str, ctrl: bool, alt: bool, shift: bool, meta: bool) -> KeyEvent {
        KeyEvent {
            key: key.into(),
            ctrl,
            alt,
            shift,
            meta,
        }
    }

    #[test]
    fn defaults_resolve_ctrl_chords() {
        let keymap = Keymap::defaults();
        let context = Context::default();
        assert_eq!(
            keymap.resolve(&event("p", true, false, false, false), &context),
            Some("app.models")
        );
        assert_eq!(
            keymap.resolve(&event("g", true, false, false, false), &context),
            Some("app.team")
        );
        assert_eq!(
            keymap.resolve(&event("p", false, false, false, false), &context),
            None
        );
        assert_eq!(
            keymap.resolve(&event("a", false, true, false, false), &context),
            Some("app.agents")
        );
        assert_eq!(
            keymap.resolve(&event("p", false, true, false, false), &context),
            Some("app.plan")
        );
        // Ctrl+K opens palette only when composer_empty == true; otherwise yields to Emacs kill_to_end.
        assert_eq!(
            keymap.resolve(&event("k", true, false, false, false), &context),
            None
        );
        let empty_ctx = Context {
            composer_empty: true,
            ..context
        };
        assert_eq!(
            keymap.resolve(&event("k", true, false, false, false), &empty_ctx),
            Some("app.palette")
        );
        assert_eq!(
            keymap.resolve(&event("k", false, true, false, false), &context),
            Some("app.palette")
        );
        assert_eq!(
            keymap.resolve(&event("n", false, true, false, false), &context),
            Some("app.inbox")
        );
        assert_eq!(
            keymap.resolve(&event("g", false, true, false, false), &context),
            Some("app.gitview")
        );
    }

    #[test]
    fn when_expressions_respect_precedence_and_negation() {
        let when = parse_when("!busy && (orchestrator || dryRun)").unwrap();
        let mut context = Context {
            busy: false,
            orchestrator: false,
            dry_run: true,
            ..Context::default()
        };
        assert!(when.eval(&context));
        context.busy = true;
        assert!(!when.eval(&context));
        context.busy = false;
        context.dry_run = false;
        assert!(!when.eval(&context));
        assert!(parse_when("busy &&").is_err());
        assert!(parse_when("(busy").is_err());
    }

    #[test]
    fn last_matching_rule_wins() {
        let mut keymap = Keymap::defaults();
        keymap.bindings.push(Binding {
            chord: parse_chord("mod+p").unwrap(),
            command: "app.team".into(),
            when: None,
            when_source: None,
        });
        assert_eq!(
            keymap.resolve(&event("p", true, false, false, false), &Context::default()),
            Some("app.team")
        );
    }

    #[test]
    fn unmodified_keys_are_reserved_and_reported() {
        let keymap = Keymap::parse(
            r#"[{"key":"p","command":"app.models"},{"key":"mod+p","command":"app.models"}]"#,
        )
        .unwrap();
        assert_eq!(keymap.bindings.len(), 1);
        assert!(keymap
            .warnings
            .iter()
            .any(|warning| warning.contains("reserved")));
    }

    #[test]
    fn unknown_commands_and_bad_when_are_skipped_with_warnings() {
        let keymap = Keymap::parse(
            r#"[
                {"key":"mod+p","command":"app.nope"},
                {"key":"mod+i","command":"app.inspector","when":"busy &&"},
                {"key":"mod+o","command":"app.tools"}
            ]"#,
        )
        .unwrap();
        assert_eq!(keymap.bindings.len(), 1);
        assert_eq!(keymap.bindings[0].command, "app.tools");
        assert_eq!(keymap.warnings.len(), 2);
    }

    #[test]
    fn monitor_and_plan_commands_are_known_and_bindable() {
        let keymap = Keymap::parse(
            r#"[
                {"key":"alt+a","command":"app.agents"},
                {"key":"alt+p","command":"app.plan"}
            ]"#,
        )
        .unwrap();
        assert_eq!(keymap.bindings.len(), 2);
        assert!(keymap.warnings.is_empty(), "{:?}", keymap.warnings);
        assert_eq!(keymap.bindings[0].command, "app.agents");
        assert_eq!(keymap.bindings[1].command, "app.plan");
    }

    #[test]
    fn invalid_json_is_a_hard_error() {
        assert!(Keymap::parse("{").is_err());
    }

    #[test]
    fn pathological_nesting_and_oversized_files_are_refused() {
        let deep = format!("{}busy", "!".repeat(10_000));
        assert!(parse_when(&deep).is_err());

        let dir = temp_dir("oversize");
        let path = dir.join("big.json");
        std::fs::write(&path, "[]".repeat(200_000)).unwrap();
        assert!(load_from(Some(&path), None, false).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn malformed_chords_and_expressions_never_panic() {
        let mut state = 0x9e3779b97f4a7c15u64;
        for _ in 0..4_000 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let len = (state % 32) as usize;
            let mut raw = String::with_capacity(len);
            for index in 0..len {
                let byte = ((state >> ((index % 8) * 8)) & 0x7f) as u8;
                raw.push(char::from(byte));
            }
            let _ = parse_chord(&raw);
            let _ = parse_when(&raw);
        }
    }

    #[test]
    fn parse_chord_rejects_empty_and_malformed_inputs() {
        for bad in ["", "   ", "+", "ctrl+", "+a", "ctrl++a", "unknown+a"] {
            assert!(
                parse_chord(bad).is_err(),
                "expected parse_chord({bad:?}) to fail"
            );
        }
        let plus = parse_chord("ctrl++").unwrap_or_else(|_| {
            // Note: "ctrl++" has trailing empty segment after '+', so it's rejected;
            // explicit "ctrl+plus" parses as '+'.
            parse_chord("ctrl+plus").unwrap()
        });
        assert!(plus.ctrl);
        assert_eq!(plus.key, "+");
    }

    #[test]
    fn workspace_file_wins_only_when_trusted() {
        let dir = temp_dir("precedence");
        let user = dir.join("user.json");
        let workspace = dir.join("workspace.json");
        std::fs::write(&user, r#"[{"key":"mod+p","command":"app.models"}]"#).unwrap();
        std::fs::write(&workspace, r#"[{"key":"mod+p","command":"app.team"}]"#).unwrap();

        let untrusted = load_from(Some(&user), Some(&workspace), false).unwrap();
        assert_eq!(untrusted.keymap.bindings[0].command, "app.models");
        assert!(untrusted.workspace_ignored_untrusted);

        let trusted = load_from(Some(&user), Some(&workspace), true).unwrap();
        assert_eq!(trusted.keymap.bindings[0].command, "app.team");
        assert_eq!(trusted.source.as_deref(), Some(workspace.as_path()));
        let _ = std::fs::remove_dir_all(dir);
    }
}
