//! Native Herdr terminal-multiplexer session and lifecycle reporting.
//!
//! When Morpheus runs inside a Herdr pane (`HERDR_ENV=1`, `HERDR_PANE_ID`,
//! `HERDR_SOCKET_PATH`), this module reports Morpheus's own session identity,
//! `resume_argv`, and lifecycle state (`idle`, `working`, `blocked`) directly
//! over Herdr's local Unix socket (protocol 22).
//!
//! Combined with [`morpheus_runtime::strip_herdr_env`] on child harness spawns,
//! Herdr tracks Morpheus as the pane's agent instead of whichever underlying
//! harness (`agy`, `claude`, `codex`, `pi`, etc.) Morpheus is driving, and
//! reopens Morpheus to the same tab on a Herdr restart.

use morpheus_runtime::PermissionPosture;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::time::Duration;

const HERDR_SOURCE: &str = "morpheus";
const HERDR_AGENT: &str = "morpheus";
#[cfg(unix)]
const SOCKET_IO_TIMEOUT: Duration = Duration::from_millis(50);

/// Lifecycle state reported to Herdr's `pane.report_agent` RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HerdrAgentState {
    Idle,
    Working,
    Blocked,
}

impl HerdrAgentState {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReportedSnapshot {
    state: HerdrAgentState,
    dir: PathBuf,
    tab: String,
    explicit_permission: Option<PermissionPosture>,
    explicit_theme: Option<String>,
    resume_argv: Vec<String>,
    message: Option<String>,
}

/// Best-effort, zero-daemon Unix-socket reporter for a single Herdr pane.
pub(super) struct HerdrReporter {
    #[cfg_attr(not(unix), allow(dead_code))]
    socket_path: PathBuf,
    pane_id: String,
    seq: u64,
    last_report: Option<ReportedSnapshot>,
}

impl HerdrReporter {
    /// Detect whether this process is running inside a Herdr pane.
    ///
    /// Returns `None` outside Herdr (or on non-Unix targets), imposing zero
    /// overhead on the hot path.
    pub(super) fn from_env() -> Option<Self> {
        #[cfg(not(unix))]
        {
            None
        }
        #[cfg(unix)]
        {
            if std::env::var("HERDR_ENV").ok().as_deref() != Some("1") {
                return None;
            }
            let pane_id = std::env::var("HERDR_PANE_ID")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())?;
            let socket_path = std::env::var_os("HERDR_SOCKET_PATH")
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)?;
            Some(Self::with_socket(socket_path, pane_id))
        }
    }

    pub(super) fn with_socket(socket_path: PathBuf, pane_id: String) -> Self {
        Self {
            socket_path,
            pane_id,
            seq: now_nanos(),
            last_report: None,
        }
    }

    /// Hot-path helper for the TUI event loop: avoids building `resume_argv`
    /// unless `state`, `tab`, `dir`, `explicit_permission`, `explicit_theme`,
    /// or `message` actually changed.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn sync(
        &mut self,
        state: HerdrAgentState,
        dir: &Path,
        cwd: Option<&Path>,
        tab: &str,
        explicit_permission: Option<PermissionPosture>,
        explicit_theme: Option<&str>,
        message: Option<&str>,
    ) {
        let normalized_theme = explicit_theme.map(str::trim).filter(|t| !t.is_empty());
        let unchanged = self.last_report.as_ref().is_some_and(|prev| {
            prev.state == state
                && prev.tab == tab
                && prev.message.as_deref() == message
                && prev.dir == dir
                && prev.explicit_permission == explicit_permission
                && prev.explicit_theme.as_deref() == normalized_theme
        });
        if unchanged {
            return;
        }
        let resume_argv = build_resume_argv(dir, cwd, tab, explicit_permission, normalized_theme);
        self.report_inner(
            state,
            dir,
            tab,
            explicit_permission,
            normalized_theme,
            resume_argv,
            message,
        );
    }

    /// Report Morpheus's current lifecycle state and restart command to Herdr.
    ///
    /// Deduplicates identical consecutive reports so calling this from the TUI
    /// event loop performs socket I/O only on actual state or tab transitions.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn report(
        &mut self,
        state: HerdrAgentState,
        tab: &str,
        resume_argv: Vec<String>,
        message: Option<&str>,
    ) {
        let unchanged = self.last_report.as_ref().is_some_and(|prev| {
            prev.state == state
                && prev.tab == tab
                && prev.resume_argv == resume_argv
                && prev.message.as_deref() == message
        });
        if unchanged {
            return;
        }
        self.report_inner(state, Path::new("."), tab, None, None, resume_argv, message);
    }

    #[allow(clippy::too_many_arguments)]
    fn report_inner(
        &mut self,
        state: HerdrAgentState,
        dir: &Path,
        tab: &str,
        explicit_permission: Option<PermissionPosture>,
        explicit_theme: Option<&str>,
        resume_argv: Vec<String>,
        message: Option<&str>,
    ) {
        let seq = self.next_seq();
        let mut params = serde_json::Map::new();
        params.insert("pane_id".into(), json!(self.pane_id));
        params.insert("source".into(), json!(HERDR_SOURCE));
        params.insert("agent".into(), json!(HERDR_AGENT));
        params.insert("state".into(), json!(state.as_str()));
        params.insert("seq".into(), json!(seq));
        if !tab.is_empty() {
            params.insert("agent_session_id".into(), json!(tab));
        }
        if !resume_argv.is_empty() {
            params.insert("resume_argv".into(), json!(resume_argv));
        }
        if let Some(msg) = message.filter(|m| !m.is_empty()) {
            params.insert("message".into(), json!(msg));
        }

        let request = json!({
            "id": format!("{HERDR_SOURCE}:{seq}"),
            "method": "pane.report_agent",
            "params": Value::Object(params),
        });
        self.send_request(&request);
        self.last_report = Some(ReportedSnapshot {
            state,
            dir: dir.to_path_buf(),
            tab: tab.to_string(),
            explicit_permission,
            explicit_theme: explicit_theme.map(str::to_string),
            resume_argv,
            message: message.map(str::to_string),
        });
    }

    /// Release Herdr lifecycle authority on a clean TUI exit (e.g. `/quit`).
    ///
    /// Not called on sudden termination (`SIGHUP`/`SIGTERM` during a Herdr
    /// server restart), so Herdr retains `resume_argv` and reopens Morpheus.
    pub(super) fn release(&mut self) {
        let seq = self.next_seq();
        let request = json!({
            "id": format!("{HERDR_SOURCE}:{seq}"),
            "method": "pane.release_agent",
            "params": {
                "pane_id": self.pane_id,
                "source": HERDR_SOURCE,
                "agent": HERDR_AGENT,
                "seq": seq,
            },
        });
        self.send_request(&request);
        self.last_report = None;
    }

    fn next_seq(&mut self) -> u64 {
        let now = now_nanos();
        self.seq = now.max(self.seq.saturating_add(1));
        self.seq
    }

    #[cfg(unix)]
    fn send_request(&self, request: &Value) {
        let Ok(mut payload) = serde_json::to_vec(request) else {
            return;
        };
        payload.push(b'\n');

        let Ok(mut stream) = UnixStream::connect(&self.socket_path) else {
            return;
        };
        let _ = stream.set_write_timeout(Some(SOCKET_IO_TIMEOUT));
        let _ = stream.set_read_timeout(Some(SOCKET_IO_TIMEOUT));
        if stream.write_all(&payload).is_ok() {
            // Read the single-line ack so the server does not observe EPIPE.
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
        }
    }

    #[cfg(not(unix))]
    fn send_request(&self, _request: &Value) {}
}

/// Build a Herdr `resume_argv` that reopens Morpheus to the active tab and
/// preserves explicit CLI posture/theme flags.
///
/// Herdr requires the first element to be a plain command name (no slashes).
pub(super) fn build_resume_argv(
    dir: &Path,
    cwd: Option<&Path>,
    tab: &str,
    explicit_permission: Option<PermissionPosture>,
    explicit_theme: Option<&str>,
) -> Vec<String> {
    let mut argv = vec!["morpheus".to_string()];

    if dir != Path::new(".") && !same_path(dir, cwd) {
        argv.push("--dir".to_string());
        argv.push(dir.to_string_lossy().into_owned());
    }

    if !tab.is_empty() {
        argv.push("--tab".to_string());
        argv.push(tab.to_string());
    }

    if let Some(posture) = explicit_permission {
        let label = match posture {
            PermissionPosture::Allow => "allow",
            PermissionPosture::Ask => "ask",
            PermissionPosture::Reject => "reject",
        };
        argv.push("--permission".to_string());
        argv.push(label.to_string());
    }

    if let Some(theme) = explicit_theme.map(str::trim).filter(|t| !t.is_empty()) {
        argv.push("--theme".to_string());
        argv.push(theme.to_string());
    }

    argv
}

fn same_path(dir: &Path, cwd: Option<&Path>) -> bool {
    let Some(cwd) = cwd else {
        return false;
    };
    if dir == cwd {
        return true;
    }
    match (std::fs::canonicalize(dir), std::fs::canonicalize(cwd)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_argv_starts_with_plain_command_name_and_includes_tab() {
        let dir = Path::new("/tmp/repo");
        let argv = build_resume_argv(dir, Some(dir), "morpheus-main", None, None);
        assert_eq!(argv, vec!["morpheus", "--tab", "morpheus-main"]);
        assert!(!argv[0].contains('/'));
    }

    #[test]
    fn resume_argv_includes_dir_only_when_different_from_cwd() {
        let argv = build_resume_argv(
            Path::new("/tmp/other"),
            Some(Path::new("/tmp/cwd")),
            "feature",
            Some(PermissionPosture::Allow),
            Some("nord"),
        );
        assert_eq!(
            argv,
            vec![
                "morpheus",
                "--dir",
                "/tmp/other",
                "--tab",
                "feature",
                "--permission",
                "allow",
                "--theme",
                "nord",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn reporter_sends_report_deduplicates_and_releases_over_unix_socket() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;

        let sock_path = std::env::temp_dir().join(format!(
            "morpheus-herdr-test-{}-{}.sock",
            std::process::id(),
            now_nanos()
        ));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind unix socket");
        let (tx, rx) = mpsc::channel::<Value>();

        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut line = String::new();
                reader.read_line(&mut line).expect("read line");
                let msg: Value = serde_json::from_str(&line).expect("valid json");
                tx.send(msg).expect("send");
                let _ = stream.write_all(b"{\"ok\":true}\n");
            }
        });

        let mut reporter = HerdrReporter::with_socket(sock_path.clone(), "w4:p8".into());
        let argv = vec!["morpheus".into(), "--tab".into(), "work".into()];

        // 1. Initial idle report.
        reporter.report(HerdrAgentState::Idle, "work", argv.clone(), None);
        // Duplicate call should be a no-op (no socket message sent).
        reporter.report(HerdrAgentState::Idle, "work", argv.clone(), None);
        // 2. State transition to working.
        reporter.report(
            HerdrAgentState::Working,
            "work",
            argv.clone(),
            Some("agy · working"),
        );
        // 3. Clean exit release.
        reporter.release();

        server.join().expect("server join");
        let _ = std::fs::remove_file(&sock_path);

        let first = rx.recv().expect("first");
        assert_eq!(first["method"], "pane.report_agent");
        assert_eq!(first["params"]["pane_id"], "w4:p8");
        assert_eq!(first["params"]["source"], "morpheus");
        assert_eq!(first["params"]["agent"], "morpheus");
        assert_eq!(first["params"]["state"], "idle");
        assert_eq!(first["params"]["agent_session_id"], "work");
        assert_eq!(first["params"]["resume_argv"], json!(argv));

        let second = rx.recv().expect("second");
        assert_eq!(second["method"], "pane.report_agent");
        assert_eq!(second["params"]["state"], "working");
        assert_eq!(second["params"]["message"], "agy · working");
        assert!(
            second["params"]["seq"].as_u64().unwrap() > first["params"]["seq"].as_u64().unwrap()
        );

        let third = rx.recv().expect("third");
        assert_eq!(third["method"], "pane.release_agent");
        assert_eq!(third["params"]["pane_id"], "w4:p8");
        assert_eq!(third["params"]["source"], "morpheus");
        assert_eq!(third["params"]["agent"], "morpheus");
    }

    #[cfg(unix)]
    #[test]
    fn inv_herdr_resume_sync_re_reports_on_permission_and_theme_changes_while_idle() {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;

        let sock_path = std::env::temp_dir().join(format!(
            "morpheus-herdr-sync-test-{}-{}.sock",
            std::process::id(),
            now_nanos()
        ));
        let _ = std::fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).expect("bind unix socket");
        let (tx, rx) = mpsc::channel::<Value>();

        let server = std::thread::spawn(move || {
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut line = String::new();
                reader.read_line(&mut line).expect("read line");
                let msg: Value = serde_json::from_str(&line).expect("valid json");
                tx.send(msg).expect("send");
                let _ = stream.write_all(b"{\"ok\":true}\n");
            }
        });

        let mut reporter = HerdrReporter::with_socket(sock_path.clone(), "w4:p9".into());
        let dir = Path::new("/tmp/repo");

        // 1. Initial idle sync.
        reporter.sync(
            HerdrAgentState::Idle,
            dir,
            Some(dir),
            "work",
            None,
            None,
            None,
        );
        // Identical sync (including whitespace-only theme) must deduplicate.
        reporter.sync(
            HerdrAgentState::Idle,
            dir,
            Some(dir),
            "work",
            None,
            Some("  "),
            None,
        );
        // 2. Toggle explicit_permission while remaining Idle.
        reporter.sync(
            HerdrAgentState::Idle,
            dir,
            Some(dir),
            "work",
            Some(PermissionPosture::Allow),
            None,
            None,
        );
        // 3. Change explicit_theme while remaining Idle.
        reporter.sync(
            HerdrAgentState::Idle,
            dir,
            Some(dir),
            "work",
            Some(PermissionPosture::Allow),
            Some("nord"),
            None,
        );
        // 4. Clear explicit_permission while keeping theme and remaining Idle.
        reporter.sync(
            HerdrAgentState::Idle,
            dir,
            Some(dir),
            "work",
            None,
            Some("nord"),
            None,
        );

        server.join().expect("server join");
        let _ = std::fs::remove_file(&sock_path);

        let msgs: Vec<Value> = (0..4).map(|_| rx.recv().expect("report")).collect();
        assert_eq!(
            msgs[0]["params"]["resume_argv"],
            json!(["morpheus", "--tab", "work"])
        );
        assert_eq!(
            msgs[1]["params"]["resume_argv"],
            json!(["morpheus", "--tab", "work", "--permission", "allow"])
        );
        assert_eq!(
            msgs[2]["params"]["resume_argv"],
            json!([
                "morpheus",
                "--tab",
                "work",
                "--permission",
                "allow",
                "--theme",
                "nord"
            ])
        );
        assert_eq!(
            msgs[3]["params"]["resume_argv"],
            json!(["morpheus", "--tab", "work", "--theme", "nord"])
        );
        for pair in msgs.windows(2) {
            assert!(
                pair[1]["params"]["seq"].as_u64().unwrap()
                    > pair[0]["params"]["seq"].as_u64().unwrap()
            );
        }
    }
}
