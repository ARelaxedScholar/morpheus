//! Zero-VM, zero-daemon, sub-millisecond OS-level `bash` sandboxing.
//!
//! Wraps built-in `bash` tool commands using OS-native isolation primitives:
//! - Linux: `bwrap` (`bubblewrap`) mounting the workspace RW, system toolchains
//!   (`/usr`, `/bin`, `/sbin`, `/lib`, `/lib64`, `/nix`, `/etc`) RO, `--tmpfs /tmp`,
//!   explicitly masking sensitive host paths (`~/.ssh`, `~/.aws`, `~/.gnupg`,
//!   `~/.config/morpheus/secrets.toml`), and `--unshare-net` when network is
//!   disallowed. Also probes Linux Landlock and user-namespace readiness.
//! - macOS: `/usr/bin/sandbox-exec` with a generated Seatbelt SBPL profile
//!   granting workspace RW + system RO, explicitly denying sensitive paths
//!   (`~/.ssh`, `~/.aws`, `~/.gnupg`, `secrets.toml`), and optionally
//!   `(deny network*)`.
//!
//! Morpheus never silently pretends to sandbox when no OS backend is available:
//! - [`SandboxMode::Strict`] fails closed with an explicit error when
//!   [`SandboxProbe::detect`] reports [`SandboxBackend::Unsupported`].
//! - [`SandboxMode::Auto`] sandboxes when supported, and otherwise executes
//!   unsandboxed while returning an honest status/warning and recording a
//!   diagnostic event.
//! - [`SandboxMode::Off`] preserves exact unsandboxed backwards compatibility.

use crate::error::{Result, RuntimeError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Operator-selected sandboxing posture for the built-in `bash` tool.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    /// Disabled (default for full backwards compatibility).
    #[default]
    Off,
    /// Use the detected OS sandbox (`bwrap` / `sandbox-exec`) when available;
    /// if unavailable, report status honestly instead of pretending.
    Auto,
    /// Require an active OS sandbox; fail closed when unavailable.
    Strict,
}

impl SandboxMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            SandboxMode::Off => "off",
            SandboxMode::Auto => "auto",
            SandboxMode::Strict => "strict",
        }
    }

    pub fn is_enabled(&self) -> bool {
        *self != SandboxMode::Off
    }

    /// Return the stricter of two sandbox postures (`Strict > Auto > Off`).
    pub fn strictest(self, other: Self) -> Self {
        match (self, other) {
            (SandboxMode::Strict, _) | (_, SandboxMode::Strict) => SandboxMode::Strict,
            (SandboxMode::Auto, _) | (_, SandboxMode::Auto) => SandboxMode::Auto,
            (SandboxMode::Off, SandboxMode::Off) => SandboxMode::Off,
        }
    }
}

impl std::fmt::Display for SandboxMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for SandboxMode {
    type Err = String;

    fn from_str(raw: &str) -> std::result::Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "false" | "0" => Ok(SandboxMode::Off),
            "auto" | "on" | "true" | "1" => Ok(SandboxMode::Auto),
            "strict" | "required" => Ok(SandboxMode::Strict),
            other => Err(format!(
                "invalid sandbox mode {other:?}; expected one of: off, auto, strict"
            )),
        }
    }
}

/// Detected OS-level sandboxing backend on this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxBackend {
    Bwrap,
    SandboxExec,
    Unsupported,
}

impl SandboxBackend {
    pub fn as_str(&self) -> &'static str {
        match self {
            SandboxBackend::Bwrap => "bwrap",
            SandboxBackend::SandboxExec => "sandbox-exec",
            SandboxBackend::Unsupported => "unsupported",
        }
    }

    /// Compact TUI status-bar pill label when active.
    pub fn pill_label(&self) -> Option<&'static str> {
        match self {
            SandboxBackend::Bwrap => Some("sandbox:bwrap"),
            SandboxBackend::SandboxExec => Some("sandbox:sbpl"),
            SandboxBackend::Unsupported => None,
        }
    }
}

impl std::fmt::Display for SandboxBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Honest probe of OS sandbox availability on the current machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxProbe {
    pub backend: SandboxBackend,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<PathBuf>,
    pub landlock_available: bool,
    pub userns_available: bool,
    pub detail: String,
}

impl SandboxProbe {
    /// Detect the available OS sandboxing backend in sub-millisecond time
    /// (zero subprocesses).
    pub fn detect() -> Self {
        #[cfg(target_os = "linux")]
        {
            let landlock_available = detect_linux_landlock();
            let userns_available = detect_linux_userns();
            if let Some(bwrap_path) = find_executable_on_path("bwrap") {
                return Self {
                    backend: SandboxBackend::Bwrap,
                    executable: Some(bwrap_path.clone()),
                    landlock_available,
                    userns_available,
                    detail: format!(
                        "bubblewrap available at {} (landlock={}, userns={})",
                        bwrap_path.display(),
                        landlock_available,
                        userns_available
                    ),
                };
            }
            let detail = format!(
                "bwrap (bubblewrap) not found on PATH (landlock={landlock_available}, userns={userns_available}); install bubblewrap for Linux OS bash sandboxing"
            );
            Self {
                backend: SandboxBackend::Unsupported,
                executable: None,
                landlock_available,
                userns_available,
                detail,
            }
        }
        #[cfg(target_os = "macos")]
        {
            let sb = PathBuf::from("/usr/bin/sandbox-exec");
            if is_executable_file(&sb) {
                return Self {
                    backend: SandboxBackend::SandboxExec,
                    executable: Some(sb),
                    landlock_available: false,
                    userns_available: false,
                    detail: "macOS Seatbelt available at /usr/bin/sandbox-exec".into(),
                };
            }
            Self {
                backend: SandboxBackend::Unsupported,
                executable: None,
                landlock_available: false,
                userns_available: false,
                detail: "/usr/bin/sandbox-exec not found on macOS".into(),
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            Self {
                backend: SandboxBackend::Unsupported,
                executable: None,
                landlock_available: false,
                userns_available: false,
                detail: format!("OS sandbox unsupported on {}", std::env::consts::OS),
            }
        }
    }

    pub fn is_supported(&self) -> bool {
        self.backend != SandboxBackend::Unsupported
    }

    /// Compact pill string suitable for a TUI status bar, or `None` when mode is `Off`.
    pub fn pill(&self, mode: SandboxMode) -> Option<String> {
        match mode {
            SandboxMode::Off => None,
            SandboxMode::Auto => match self.backend.pill_label() {
                Some(label) => Some(label.to_string()),
                None => Some("sandbox:unavailable".to_string()),
            },
            SandboxMode::Strict => match self.backend.pill_label() {
                Some(label) => Some(format!("{label}!")),
                None => Some("sandbox:blocked".to_string()),
            },
        }
    }
}

/// Filesystem, network, and command-rule policy enforced for a sandboxed `bash` invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxPolicy {
    pub workspace: PathBuf,
    pub read_only_paths: Vec<PathBuf>,
    pub denied_paths: Vec<PathBuf>,
    pub allow_network: bool,
    pub command_allow_rules: Vec<String>,
}

impl SandboxPolicy {
    /// Construct the default OS sandbox policy for `workspace` using the
    /// current `$HOME` / `$XDG_CONFIG_HOME` for sensitive path masking.
    pub fn for_workspace(workspace: impl AsRef<Path>) -> Self {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let xdg = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self::for_workspace_with_env(workspace, home.as_deref(), xdg.as_deref())
    }

    /// Hermetic constructor taking an explicit `home` directory (for tests).
    pub fn for_workspace_with_home(workspace: impl AsRef<Path>, home: Option<&Path>) -> Self {
        Self::for_workspace_with_env(workspace, home, None)
    }

    fn for_workspace_with_env(
        workspace: impl AsRef<Path>,
        home: Option<&Path>,
        xdg: Option<&Path>,
    ) -> Self {
        let ws = std::fs::canonicalize(workspace.as_ref())
            .unwrap_or_else(|_| workspace.as_ref().to_path_buf());
        Self {
            workspace: ws,
            read_only_paths: default_read_only_paths(),
            denied_paths: default_denied_paths(home, xdg),
            allow_network: false,
            command_allow_rules: Vec::new(),
        }
    }

    pub fn with_allow_network(mut self, allow_network: bool) -> Self {
        self.allow_network = allow_network;
        self
    }

    pub fn with_command_allow_rules(mut self, rules: Vec<String>) -> Self {
        self.command_allow_rules = rules;
        self
    }
}

pub fn default_read_only_paths() -> Vec<PathBuf> {
    ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/nix", "/etc"]
        .into_iter()
        .map(PathBuf::from)
        .collect()
}

pub fn default_denied_paths(home: Option<&Path>, xdg: Option<&Path>) -> Vec<PathBuf> {
    const HOME_ENTRIES: &[&[&str]] = &[
        &[".ssh"],
        &[".aws"],
        &[".gnupg"],
        &[".kube"],
        &[".docker"],
        &[".netrc"],
        &[".git-credentials"],
        &[".config", "morpheus", "secrets.toml"],
        &[".config", "morpheus", "auth.json"],
        &[".config", "gh", "hosts.yml"],
    ];
    const XDG_ENTRIES: &[&[&str]] = &[
        &["morpheus", "secrets.toml"],
        &["morpheus", "auth.json"],
        &["gh", "hosts.yml"],
    ];

    let mut paths = Vec::new();
    let mut push_unique = |candidate: PathBuf| {
        if !paths.contains(&candidate) {
            paths.push(candidate);
        }
    };
    let mut push_with_canonical = |candidate: PathBuf| {
        if let Some(canon) = canonicalize_best_effort(&candidate) {
            push_unique(candidate);
            push_unique(canon);
        } else {
            push_unique(candidate);
        }
    };

    if let Some(home) = home {
        let mut home_roots = vec![home.to_path_buf()];
        if let Some(canon) = canonicalize_best_effort(home) {
            if !home_roots.contains(&canon) {
                home_roots.push(canon);
            }
        }
        for root in home_roots {
            for entry in HOME_ENTRIES {
                let mut path = root.clone();
                for segment in *entry {
                    path.push(segment);
                }
                push_with_canonical(path);
            }
        }
    }

    if let Some(xdg) = xdg {
        let mut xdg_roots = vec![xdg.to_path_buf()];
        if let Some(canon) = canonicalize_best_effort(xdg) {
            if !xdg_roots.contains(&canon) {
                xdg_roots.push(canon);
            }
        }
        for root in xdg_roots {
            for entry in XDG_ENTRIES {
                let mut path = root.clone();
                for segment in *entry {
                    path.push(segment);
                }
                push_with_canonical(path);
            }
        }
    }

    paths
}

/// Resolve symlinks in `path`, falling back to canonicalizing the deepest
/// existing ancestor so non-existent leaf paths under symlinked roots (such as
/// `/var -> /private/var` or `/home -> /var/home`) are still canonicalized.
fn canonicalize_best_effort(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return Some(canon);
    }
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = path;
    while let Some(name) = cursor.file_name() {
        suffix.push(name.to_os_string());
        let parent = cursor.parent()?;
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(mut canon_parent) = std::fs::canonicalize(parent) {
            for comp in suffix.into_iter().rev() {
                canon_parent.push(comp);
            }
            return Some(canon_parent);
        }
        cursor = parent;
    }
    None
}

// ---------------------------------------------------------------------------
// Granular Command Allow-Rules (`command(cargo test *)`)
// ---------------------------------------------------------------------------

/// Evaluate one granular command allow-rule (such as `command(cargo test *)`,
/// `bash(git status *)`, or a bare glob `cargo test *`) against `command`.
///
/// Rejects shell chaining, backgrounding, redirection, and substitution
/// metacharacters (`;`, `&&`, `||`, `|`, `&`, `>`, `>>`, `<`, `<(`, `>(`,
/// `` ` ``, `$(`, newlines) when the rule itself does not explicitly contain
/// them, so `cargo test && rm -rf /` or `cargo test > ~/.bashrc` can never
/// bypass `command(cargo test *)`.
pub fn command_matches_allow_rule(rule: &str, command: &str) -> bool {
    let trimmed_rule = rule.trim();
    if trimmed_rule.is_empty() {
        return false;
    }
    let pattern = extract_command_rule_pattern(trimmed_rule);
    if pattern.is_empty() {
        return false;
    }
    let cmd = command.trim();
    if cmd.is_empty() {
        return false;
    }
    if pattern != "*" && contains_disallowed_shell_chaining(pattern, cmd) {
        return false;
    }
    glob_match(pattern, cmd)
}

/// True when `rules` is empty (no additional command restriction beyond `Grant`)
/// or `command` matches at least one rule.
pub fn command_allowed_by_rules(rules: &[String], command: &str) -> bool {
    if rules.is_empty() {
        return true;
    }
    rules
        .iter()
        .any(|rule| command_matches_allow_rule(rule, command))
}

fn extract_command_rule_pattern(rule: &str) -> &str {
    for prefix in ["command(", "bash(", "shell("] {
        if let Some(rest) = strip_ascii_prefix_ci(rule, prefix) {
            if let Some(inner) = rest.strip_suffix(')') {
                return inner.trim();
            }
        }
    }
    rule
}

fn strip_ascii_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    if text.len() < prefix.len() {
        return None;
    }
    let head = text.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&text[prefix.len()..])
    } else {
        None
    }
}

/// Collect distinct shell control, chaining, redirection, and command-substitution
/// operators present in `text`. Returns `None` on unclosed quotes or a trailing
/// backslash escape so callers fail closed.
fn extract_shell_operators(text: &str) -> Option<Vec<&'static str>> {
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut ops: Vec<&'static str> = Vec::new();
    let mut record = |op: &'static str| {
        if !ops.contains(&op) {
            ops.push(op);
        }
    };

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            record("\n");
            i += 1;
            continue;
        }
        if b == b'\r' {
            record("\r");
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            match b {
                b'\\' => {
                    let &next = bytes.get(i + 1)?;
                    if next == b'\n' || next == b'\r' {
                        i += 1;
                    } else {
                        i += 2;
                    }
                }
                b'"' => {
                    in_double = false;
                    i += 1;
                }
                b'`' => {
                    record("`");
                    i += 1;
                }
                b'$' if bytes.get(i + 1) == Some(&b'(') => {
                    record("$(");
                    i += 2;
                }
                _ => {
                    i += 1;
                }
            }
            continue;
        }

        match b {
            b'\\' => {
                let &next = bytes.get(i + 1)?;
                if next == b'\n' || next == b'\r' {
                    i += 1;
                } else {
                    i += 2;
                }
            }
            b'\'' => {
                in_single = true;
                i += 1;
            }
            b'"' => {
                in_double = true;
                i += 1;
            }
            b';' => {
                record(";");
                i += 1;
            }
            b'&' => {
                if bytes.get(i + 1) == Some(&b'&') {
                    record("&&");
                    i += 2;
                } else {
                    record("&");
                    i += 1;
                }
            }
            b'|' => {
                if bytes.get(i + 1) == Some(&b'|') {
                    record("||");
                    i += 2;
                } else {
                    record("|");
                    i += 1;
                }
            }
            b'>' => {
                if bytes.get(i + 1) == Some(&b'>') {
                    record(">>");
                    i += 2;
                } else if bytes.get(i + 1) == Some(&b'(') {
                    record(">(");
                    i += 2;
                } else {
                    record(">");
                    i += 1;
                }
            }
            b'<' => {
                if bytes.get(i + 1) == Some(&b'(') {
                    record("<(");
                    i += 2;
                } else {
                    record("<");
                    i += 1;
                }
            }
            b'`' => {
                record("`");
                i += 1;
            }
            b'$' if bytes.get(i + 1) == Some(&b'(') => {
                record("$(");
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }

    if in_single || in_double {
        return None;
    }
    Some(ops)
}

fn contains_disallowed_shell_chaining(pattern: &str, command: &str) -> bool {
    let Some(cmd_ops) = extract_shell_operators(command) else {
        return pattern != command;
    };
    if cmd_ops.is_empty() {
        return false;
    }
    let pattern_ops = extract_shell_operators(pattern).unwrap_or_default();
    cmd_ops.iter().any(|op| !pattern_ops.contains(op))
}

/// Simple deterministic `*` / `?` glob matching.
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None::<usize>, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

// ---------------------------------------------------------------------------
// Linux `bwrap` Argument Builder & macOS SBPL Profile Generator
// ---------------------------------------------------------------------------

/// Build the explicit `bwrap` (`bubblewrap`) argument vector for running
/// `sh -c <command>` inside `cwd` under `policy`.
pub fn build_bwrap_args(policy: &SandboxPolicy, cwd: &Path, command: &str) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "--die-with-parent".into(),
        "--new-session".into(),
        "--unshare-pid".into(),
        "--proc".into(),
        "/proc".into(),
        "--dev".into(),
        "/dev".into(),
        "--tmpfs".into(),
        "/tmp".into(),
    ];

    if !policy.allow_network {
        args.push("--unshare-net".into());
    }

    for ro in &policy.read_only_paths {
        if ro == &policy.workspace {
            continue;
        }
        let s = ro.to_string_lossy().into_owned();
        args.push("--ro-bind-try".into());
        args.push(s.clone());
        args.push(s);
    }

    // Mount workspace read-write.
    let ws = policy.workspace.to_string_lossy().into_owned();
    args.push("--bind".into());
    args.push(ws.clone());
    args.push(ws);

    // Explicitly mask sensitive credential directories and files.
    for denied in &policy.denied_paths {
        let s = denied.to_string_lossy().into_owned();
        if looks_like_file_path(denied) {
            args.push("--ro-bind-try".into());
            args.push("/dev/null".into());
            args.push(s);
        } else {
            args.push("--tmpfs".into());
            args.push(s);
        }
    }

    args.push("--chdir".into());
    args.push(cwd.to_string_lossy().into_owned());
    args.push("--".into());
    args.push("sh".into());
    args.push("-c".into());
    args.push(command.to_string());
    args
}

fn looks_like_file_path(path: &Path) -> bool {
    if let Ok(meta) = std::fs::metadata(path) {
        return meta.is_file();
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            matches!(name, ".netrc" | ".git-credentials")
                || (!name.starts_with('.') && name.contains('.'))
        })
}

/// Generate a strict macOS Seatbelt SBPL profile string for `/usr/bin/sandbox-exec`.
///
/// In Apple SBPL, the last matching rule takes precedence, so explicit
/// `(deny file-read* file-write* ...)` rules for sensitive host paths are
/// emitted AFTER the workspace and system allow rules.
pub fn generate_sbpl_profile(policy: &SandboxPolicy) -> String {
    let mut lines = vec![
        "(version 1)".to_string(),
        "(deny default)".to_string(),
        "(allow process*)".to_string(),
        "(allow sysctl-read)".to_string(),
        "(allow mach-lookup)".to_string(),
    ];

    // System read-only paths (includes macOS core directories).
    let mut ro_clauses = Vec::new();
    for path in &policy.read_only_paths {
        ro_clauses.push(format!(
            "(subpath \"{}\")",
            escape_sbpl(&path.to_string_lossy())
        ));
    }
    for mac_ro in [
        "/System",
        "/Library",
        "/dev",
        "/private/etc",
        "/private/var/run",
    ] {
        if !policy
            .read_only_paths
            .iter()
            .any(|p| p == Path::new(mac_ro))
        {
            ro_clauses.push(format!("(subpath \"{mac_ro}\")"));
        }
    }
    lines.push(format!("(allow file-read* {})", ro_clauses.join(" ")));

    // Workspace and temporary directories are read-write.
    let ws = escape_sbpl(&policy.workspace.to_string_lossy());
    lines.push(format!(
        "(allow file-read* file-write* (subpath \"{ws}\") (subpath \"/tmp\") (subpath \"/private/tmp\"))"
    ));

    // Sensitive host paths explicitly denied (last rule wins in SBPL).
    if !policy.denied_paths.is_empty() {
        let mut deny_clauses = Vec::new();
        for denied in &policy.denied_paths {
            let escaped = escape_sbpl(&denied.to_string_lossy());
            if looks_like_file_path(denied) {
                deny_clauses.push(format!("(literal \"{escaped}\")"));
            } else {
                deny_clauses.push(format!("(subpath \"{escaped}\")"));
            }
        }
        lines.push(format!(
            "(deny file-read* file-write* {})",
            deny_clauses.join(" ")
        ));
    }

    if policy.allow_network {
        lines.push("(allow network*)".to_string());
    } else {
        lines.push("(deny network*)".to_string());
    }

    lines.join("\n")
}

fn escape_sbpl(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Command Wrapping Entry Point
// ---------------------------------------------------------------------------

/// Concrete executable + arguments chosen by the sandbox wrapper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxedCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub backend: Option<SandboxBackend>,
    pub sandboxed: bool,
    pub warning: Option<String>,
}

/// Wrap `sh -c <command>` according to `mode` and `policy` using the live host
/// [`SandboxProbe::detect`].
pub fn wrap_bash_command(
    mode: SandboxMode,
    policy: &SandboxPolicy,
    cwd: &Path,
    command: &str,
) -> Result<SandboxedCommand> {
    if !command_allowed_by_rules(&policy.command_allow_rules, command) {
        return Err(RuntimeError::Tool(format!(
            "command rejected by sandbox command_allow_rules: {command:?}"
        )));
    }
    if mode == SandboxMode::Off {
        return Ok(SandboxedCommand {
            program: PathBuf::from("sh"),
            args: vec!["-c".into(), command.to_string()],
            backend: None,
            sandboxed: false,
            warning: None,
        });
    }
    let probe = SandboxProbe::detect();
    wrap_bash_command_with_probe(mode, policy, cwd, command, &probe)
}

/// Deterministic wrapper taking an explicit [`SandboxProbe`] so callers and
/// cross-platform tests can verify `bwrap`, `sandbox-exec`, and `unsupported`
/// fail-closed / fallback behavior without relying on host binaries.
pub fn wrap_bash_command_with_probe(
    mode: SandboxMode,
    policy: &SandboxPolicy,
    cwd: &Path,
    command: &str,
    probe: &SandboxProbe,
) -> Result<SandboxedCommand> {
    if !command_allowed_by_rules(&policy.command_allow_rules, command) {
        return Err(RuntimeError::Tool(format!(
            "command rejected by sandbox command_allow_rules: {command:?}"
        )));
    }
    if mode == SandboxMode::Off {
        return Ok(SandboxedCommand {
            program: PathBuf::from("sh"),
            args: vec!["-c".into(), command.to_string()],
            backend: None,
            sandboxed: false,
            warning: None,
        });
    }

    match probe.backend {
        SandboxBackend::Bwrap => {
            let program = probe
                .executable
                .clone()
                .unwrap_or_else(|| PathBuf::from("bwrap"));
            let args = build_bwrap_args(policy, cwd, command);
            Ok(SandboxedCommand {
                program,
                args,
                backend: Some(SandboxBackend::Bwrap),
                sandboxed: true,
                warning: None,
            })
        }
        SandboxBackend::SandboxExec => {
            let program = probe
                .executable
                .clone()
                .unwrap_or_else(|| PathBuf::from("/usr/bin/sandbox-exec"));
            let profile = generate_sbpl_profile(policy);
            Ok(SandboxedCommand {
                program,
                args: vec![
                    "-p".into(),
                    profile,
                    "sh".into(),
                    "-c".into(),
                    command.to_string(),
                ],
                backend: Some(SandboxBackend::SandboxExec),
                sandboxed: true,
                warning: None,
            })
        }
        SandboxBackend::Unsupported => match mode {
            SandboxMode::Strict => Err(RuntimeError::Tool(format!(
                "sandbox strict mode refused bash execution (no OS sandbox backend): {}",
                probe.detail
            ))),
            SandboxMode::Auto => {
                let warning = format!(
                    "sandbox auto mode running unsandboxed (backend=unsupported): {}",
                    probe.detail
                );
                crate::diagnostics::record(
                    crate::diagnostics::DiagnosticEventKind::Phase,
                    Some("sandbox"),
                    warning.clone(),
                );
                Ok(SandboxedCommand {
                    program: PathBuf::from("sh"),
                    args: vec!["-c".into(), command.to_string()],
                    backend: Some(SandboxBackend::Unsupported),
                    sandboxed: false,
                    warning: Some(warning),
                })
            }
            SandboxMode::Off => unreachable!(),
        },
    }
}

// ---------------------------------------------------------------------------
// Platform Probes (zero subprocesses)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
fn find_executable_on_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn detect_linux_landlock() -> bool {
    if let Ok(lsm) = std::fs::read_to_string("/sys/kernel/security/lsm") {
        if lsm.split(',').any(|entry| entry.trim() == "landlock") {
            return true;
        }
    }
    false
}

#[cfg(target_os = "linux")]
fn detect_linux_userns() -> bool {
    if let Ok(val) = std::fs::read_to_string("/proc/sys/kernel/unprivileged_userns_clone") {
        return val.trim() == "1";
    }
    Path::new("/proc/self/ns/user").exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bwrap_args_mount_workspace_rw_system_ro_mask_secrets_and_unshare_net() {
        let home = PathBuf::from("/home/tester");
        let ws = PathBuf::from("/home/tester/project");
        let policy = SandboxPolicy::for_workspace_with_home(&ws, Some(&home));
        let args = build_bwrap_args(&policy, &ws, "cargo test");

        assert!(args.contains(&"--unshare-net".to_string()));
        assert!(args.contains(&"--tmpfs".to_string()));
        assert!(args.windows(2).any(|w| w == ["--tmpfs", "/tmp"]));
        assert!(args
            .windows(3)
            .any(|w| w == ["--bind", "/home/tester/project", "/home/tester/project"]));
        assert!(args
            .windows(3)
            .any(|w| w == ["--ro-bind-try", "/usr", "/usr"]));
        assert!(args
            .windows(3)
            .any(|w| w == ["--ro-bind-try", "/nix", "/nix"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--tmpfs", "/home/tester/.ssh"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--tmpfs", "/home/tester/.aws"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--tmpfs", "/home/tester/.gnupg"]));
        assert!(args.windows(3).any(|w| {
            w == [
                "--ro-bind-try",
                "/dev/null",
                "/home/tester/.config/morpheus/secrets.toml",
            ]
        }));
        assert!(args.ends_with(&["--".into(), "sh".into(), "-c".into(), "cargo test".into()]));

        // When allow_network is true, --unshare-net is omitted.
        let net_policy = policy.with_allow_network(true);
        let net_args = build_bwrap_args(&net_policy, &ws, "curl https://example.com");
        assert!(!net_args.contains(&"--unshare-net".to_string()));
    }

    #[test]
    fn sbpl_profile_denies_secrets_after_allow_and_toggles_network() {
        let home = PathBuf::from("/Users/tester");
        let ws = PathBuf::from("/Users/tester/repo");
        let policy = SandboxPolicy::for_workspace_with_home(&ws, Some(&home));
        let sbpl = generate_sbpl_profile(&policy);

        assert!(sbpl.starts_with("(version 1)\n(deny default)"));
        assert!(sbpl.contains("(allow file-read* file-write* (subpath \"/Users/tester/repo\")"));
        assert!(sbpl.contains("(deny file-read* file-write*"));
        assert!(sbpl.contains("(subpath \"/Users/tester/.ssh\")"));
        assert!(sbpl.contains("(subpath \"/Users/tester/.aws\")"));
        assert!(sbpl.contains("(literal \"/Users/tester/.config/morpheus/secrets.toml\")"));
        assert!(sbpl.contains("(deny network*)"));

        // Verify deny rule appears AFTER allow rule (last rule wins in SBPL).
        let allow_pos = sbpl.find("(allow file-read* file-write*").unwrap();
        let deny_pos = sbpl.find("(deny file-read* file-write*").unwrap();
        assert!(deny_pos > allow_pos);

        let net_sbpl = generate_sbpl_profile(&policy.with_allow_network(true));
        assert!(net_sbpl.contains("(allow network*)"));
        assert!(!net_sbpl.contains("(deny network*)"));
    }

    #[test]
    fn strict_fails_closed_and_auto_reports_honestly_when_unsupported() {
        let ws = PathBuf::from("/tmp/morpheus-sandbox-test");
        let policy = SandboxPolicy::for_workspace_with_home(&ws, None);
        let unsupported = SandboxProbe {
            backend: SandboxBackend::Unsupported,
            executable: None,
            landlock_available: true,
            userns_available: true,
            detail: "bwrap missing".into(),
        };

        let strict_err = wrap_bash_command_with_probe(
            SandboxMode::Strict,
            &policy,
            &ws,
            "echo hi",
            &unsupported,
        )
        .unwrap_err();
        assert!(strict_err
            .to_string()
            .contains("sandbox strict mode refused"));

        let auto_cmd =
            wrap_bash_command_with_probe(SandboxMode::Auto, &policy, &ws, "echo hi", &unsupported)
                .unwrap();
        assert!(!auto_cmd.sandboxed);
        assert_eq!(auto_cmd.backend, Some(SandboxBackend::Unsupported));
        assert!(auto_cmd.warning.is_some());
        assert_eq!(auto_cmd.program, PathBuf::from("sh"));

        let bwrap_probe = SandboxProbe {
            backend: SandboxBackend::Bwrap,
            executable: Some(PathBuf::from("/usr/bin/bwrap")),
            landlock_available: true,
            userns_available: true,
            detail: "bwrap ok".into(),
        };
        let strict_ok = wrap_bash_command_with_probe(
            SandboxMode::Strict,
            &policy,
            &ws,
            "echo hi",
            &bwrap_probe,
        )
        .unwrap();
        assert!(strict_ok.sandboxed);
        assert_eq!(strict_ok.backend, Some(SandboxBackend::Bwrap));
        assert_eq!(strict_ok.program, PathBuf::from("/usr/bin/bwrap"));
    }

    #[test]
    fn granular_command_allow_rules_match_globs_and_block_shell_chaining() {
        let rules = vec![
            "command(cargo test *)".to_string(),
            "command(git status)".to_string(),
        ];
        assert!(command_allowed_by_rules(
            &rules,
            "cargo test -p morpheus-runtime"
        ));
        assert!(command_allowed_by_rules(&rules, "git status"));
        assert!(!command_allowed_by_rules(&rules, "rm -rf /"));
        assert!(!command_allowed_by_rules(
            &rules,
            "cargo test -p foo && rm -rf /"
        ));
        assert!(!command_allowed_by_rules(
            &rules,
            "cargo test; cat ~/.ssh/id_rsa"
        ));
    }

    #[test]
    fn allow_rules_block_backgrounding_redirections_process_subst_and_allow_quoted_literals() {
        let rules = vec!["command(cargo test *)".to_string()];

        for dangerous in [
            "cargo test & rm -rf /",
            "cargo test -p foo &",
            "cargo test > /tmp/out",
            "cargo test >> /tmp/out",
            "cargo test < /etc/passwd",
            "cargo test <(cat /etc/passwd)",
            "cargo test >(sh)",
            "cargo test 2>&1",
            "cargo test <<< secret",
            "cargo test \"$(id)\"",
            "cargo test \"`id`\"",
            "cargo test 'unclosed & evil",
            "cargo test \"unclosed > out",
            "cargo test \\\nrm -rf /",
        ] {
            assert!(
                !command_allowed_by_rules(&rules, dangerous),
                "expected allow-rule to block dangerous command: {dangerous:?}"
            );
        }

        // Legitimate quoted literal arguments must still match cleanly.
        assert!(command_allowed_by_rules(
            &rules,
            "cargo test -- \"a > b & c\""
        ));
        assert!(command_allowed_by_rules(
            &rules,
            "cargo test -- 'a < b & c'"
        ));

        // A rule that explicitly mentions `&&` must NOT permit single `&`.
        let chained_rule = vec!["command(cargo test && echo *)".to_string()];
        assert!(command_allowed_by_rules(
            &chained_rule,
            "cargo test && echo ok"
        ));
        assert!(!command_allowed_by_rules(
            &chained_rule,
            "cargo test & echo pwn"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn default_denied_paths_canonicalize_symlinked_home_and_mask_credential_stores() {
        let root = crate::test_support::temp_dir("sandbox-symlink-home");
        let real_home = root.join("private_home");
        let link_home = root.join("symlink_home");
        let real_xdg = root.join("private_xdg");
        let link_xdg = root.join("symlink_xdg");
        let ws = root.join("workspace");
        std::fs::create_dir_all(&real_home).unwrap();
        std::fs::create_dir_all(&real_xdg).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        std::os::unix::fs::symlink(&real_home, &link_home).unwrap();
        std::os::unix::fs::symlink(&real_xdg, &link_xdg).unwrap();

        let canon_home = std::fs::canonicalize(&real_home).unwrap();
        let canon_xdg = std::fs::canonicalize(&real_xdg).unwrap();

        let policy = SandboxPolicy::for_workspace_with_home(&ws, Some(&link_home));
        for base in [&link_home, &canon_home] {
            for rel in [
                ".ssh",
                ".aws",
                ".gnupg",
                ".kube",
                ".docker",
                ".netrc",
                ".git-credentials",
                ".config/morpheus/secrets.toml",
                ".config/morpheus/auth.json",
                ".config/gh/hosts.yml",
            ] {
                let expected = base.join(rel);
                assert!(
                    policy.denied_paths.contains(&expected),
                    "denied_paths missing {}: {:?}",
                    expected.display(),
                    policy.denied_paths
                );
            }
        }

        // Verify bwrap masks file credential stores with /dev/null and dirs with tmpfs.
        let bwrap_args = build_bwrap_args(&policy, &ws, "echo hi");
        for file_rel in [
            ".netrc",
            ".git-credentials",
            ".config/morpheus/auth.json",
            ".config/gh/hosts.yml",
        ] {
            let canon_file = canon_home.join(file_rel).to_string_lossy().into_owned();
            assert!(
                bwrap_args
                    .windows(3)
                    .any(|w| w == ["--ro-bind-try", "/dev/null", canon_file.as_str()]),
                "bwrap missing /dev/null bind for {canon_file}"
            );
        }
        for dir_rel in [".kube", ".docker"] {
            let canon_dir = canon_home.join(dir_rel).to_string_lossy().into_owned();
            assert!(
                bwrap_args
                    .windows(2)
                    .any(|w| w == ["--tmpfs", canon_dir.as_str()]),
                "bwrap missing --tmpfs for {canon_dir}"
            );
        }

        // Verify SBPL denies canonicalized paths with literal (files) and subpath (dirs).
        let sbpl = generate_sbpl_profile(&policy);
        assert!(sbpl.contains(&format!(
            "(literal \"{}\")",
            canon_home.join(".netrc").display()
        )));
        assert!(sbpl.contains(&format!(
            "(literal \"{}\")",
            canon_home.join(".git-credentials").display()
        )));
        assert!(sbpl.contains(&format!(
            "(literal \"{}\")",
            canon_home.join(".config/morpheus/auth.json").display()
        )));
        assert!(sbpl.contains(&format!(
            "(literal \"{}\")",
            canon_home.join(".config/gh/hosts.yml").display()
        )));
        assert!(sbpl.contains(&format!(
            "(subpath \"{}\")",
            canon_home.join(".kube").display()
        )));
        assert!(sbpl.contains(&format!(
            "(subpath \"{}\")",
            canon_home.join(".docker").display()
        )));

        // Verify symlinked XDG_CONFIG_HOME is also canonicalized for auth.json / hosts.yml / secrets.toml.
        let xdg_denied = default_denied_paths(Some(&link_home), Some(&link_xdg));
        for base in [&link_xdg, &canon_xdg] {
            for rel in [
                "morpheus/secrets.toml",
                "morpheus/auth.json",
                "gh/hosts.yml",
            ] {
                let expected = base.join(rel);
                assert!(
                    xdg_denied.contains(&expected),
                    "xdg denied_paths missing {}",
                    expected.display()
                );
            }
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
