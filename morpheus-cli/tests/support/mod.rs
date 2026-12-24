//! Shared test-support for the black-box acceptance suite.
//!
//! Everything here drives the *compiled* product: the real `morpheus` binary,
//! the real HTTP provider client, real child processes and a real PTY. Nothing
//! in this module is linked into the shipped binary.

#![allow(dead_code)]

pub mod github;
pub mod harness;
pub mod provider;
pub mod pty;
pub mod screen;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use pty::PtySession;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// The compiled binary under test.
pub fn morpheus_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_morpheus"))
}

pub struct TestWorkspace {
    pub dir: PathBuf,
    pub home: PathBuf,
    pub bin: PathBuf,
}

impl TestWorkspace {
    pub fn new(label: &str) -> Self {
        let unique = format!(
            "morpheus-accept-{label}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(unique);
        let dir = root.join("ws");
        let home = root.join("home");
        let bin = root.join("bin");
        std::fs::create_dir_all(&dir).expect("workspace");
        std::fs::create_dir_all(&home).expect("home");
        std::fs::create_dir_all(&bin).expect("bin");
        Self { dir, home, bin }
    }

    pub fn write(&self, relative: &str, contents: &str) -> PathBuf {
        let path = self.dir.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("parent");
        }
        std::fs::write(&path, contents).expect("write fixture");
        path
    }

    pub fn read(&self, relative: &str) -> String {
        std::fs::read_to_string(self.dir.join(relative)).unwrap_or_default()
    }

    /// Environment isolation: every mutable path lands inside this workspace,
    /// so the suite never sees the operator's profiles, ledger, models or
    /// harness configuration and parallel tests cannot collide.
    pub fn apply_env(&self, command: &mut Command) {
        command
            .env("GIT_CEILING_DIRECTORIES", self.dir.parent().unwrap())
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("XDG_CACHE_HOME", self.home.join(".cache"))
            .env_remove("MORPHEUS_PROFILE")
            .env_remove("MORPHEUS_API_KEY")
            .env_remove("CODEX_HOME")
            .env("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY", "1");
    }

    pub fn envs(&self) -> Vec<(&'static str, String)> {
        vec![
            // Cargo places these fixtures under target/tmp. Never checkpoint
            // the developer's enclosing checkout when a test submits a turn.
            (
                "GIT_CEILING_DIRECTORIES",
                self.dir.parent().unwrap().display().to_string(),
            ),
            ("HOME", self.home.display().to_string()),
            (
                "XDG_CONFIG_HOME",
                self.home.join(".config").display().to_string(),
            ),
            (
                "XDG_DATA_HOME",
                self.home.join(".local/share").display().to_string(),
            ),
            (
                "XDG_CACHE_HOME",
                self.home.join(".cache").display().to_string(),
            ),
            // Keep TUI acceptance runs deterministic: no harness model command
            // may spawn a background service during a test, and Day-0 zero-backend
            // quickstart auto-open stays off unless a test explicitly opts in.
            ("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY", "1".to_string()),
            ("MORPHEUS_SKIP_ONBOARD", "1".to_string()),
            // Deterministic host segment for ledger/transcript discovery.
            ("HOSTNAME", "testhost".to_string()),
        ]
    }

    pub fn command(&self) -> Command {
        let mut command = Command::new(morpheus_binary());
        command.arg("--dir").arg(&self.dir);
        self.apply_env(&mut command);
        command.env("NO_COLOR", "1").env("TERM", "dumb");
        command
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().expect("spawn morpheus")
    }

    pub fn run_ok(&self, args: &[&str]) -> Output {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "morpheus {args:?} failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    pub fn run_json(&self, args: &[&str]) -> serde_json::Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let output = self.run(&all);
        serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
            panic!(
                "morpheus {args:?} --json did not print JSON: {error}\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        })
    }

    pub fn init(&self) -> Output {
        let output = self.run(&["init"]);
        assert!(
            output.status.success(),
            "init failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    /// PATH value with the isolated fake-harness directory first.
    pub fn path_env(&self) -> String {
        let mut path = self.bin.display().to_string();
        if let Some(existing) = std::env::var_os("PATH") {
            path.push(':');
            path.push_str(&existing.to_string_lossy());
        }
        path
    }

    pub fn with_bin_on_path(&self, command: &mut Command) {
        let mut path = self.bin.display().to_string();
        if let Some(existing) = std::env::var_os("PATH") {
            path.push(':');
            path.push_str(&existing.to_string_lossy());
        }
        command.env("PATH", path);
    }

    /// Launch the real TUI inside a PTY. `args` are appended after `pane`.
    pub fn spawn_pane(&self, args: &[&str], rows: u16, cols: u16) -> PtySession {
        self.spawn_pane_with_env(args, rows, cols, &[])
    }

    pub fn spawn_pane_with_env(
        &self,
        args: &[&str],
        rows: u16,
        cols: u16,
        extra_env: &[(&str, String)],
    ) -> PtySession {
        let program = morpheus_binary();
        let mut argv = vec![
            "--dir".to_string(),
            self.dir.display().to_string(),
            "pane".to_string(),
        ];
        argv.extend(args.iter().map(|arg| arg.to_string()));
        let mut envs = self.envs();
        envs.extend(extra_env.iter().map(|(key, value)| (*key, value.clone())));
        PtySession::spawn(&program, &argv, &self.dir, &envs, rows, cols)
            .expect("spawn morpheus pane under a PTY")
    }

    /// Write an executable into the isolated PATH directory.
    pub fn install_binary(&self, name: &str, script: &str) -> PathBuf {
        harness::write_executable(&self.bin, name, script)
    }

    /// Bind the personal orchestrator roster (no workspace trust required).
    pub fn write_user_team(&self, implementer: &str, reviewer: Option<&str>) {
        let path = self.home.join(".config/morpheus/team.toml");
        std::fs::create_dir_all(path.parent().expect("team dir")).expect("team dir");
        let mut text = String::new();
        text.push_str("[implementer]\n");
        text.push_str(&format!("harness = {implementer:?}\n"));
        text.push_str("model = \"fake-model\"\n");
        text.push_str("provider = \"ollama\"\n");
        if let Some(reviewer) = reviewer {
            text.push_str("\n[reviewer]\n");
            text.push_str(&format!("harness = {reviewer:?}\n"));
            text.push_str("model = \"fake-model\"\n");
            text.push_str("provider = \"ollama\"\n");
        }
        std::fs::write(path, text).expect("write user team");
    }
}

pub fn json_stdout(output: &Output) -> serde_json::Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "expected JSON stdout: {error}\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

/// Poll a closure until it yields `Some`; used for observations that are not
/// tied to a PTY (files, process counts, provider requests).
pub fn wait_until<T>(timeout: Duration, mut probe: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = probe() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Run a command with stdin text, used for `morpheus secrets set`.
pub fn run_with_stdin(command: &mut Command, input: &str) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(input.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait")
}

/// Number of live descendants of `pid` (Linux `/proc` walk). Used to prove a
/// cancelled dispatch does not leave orphaned children.
pub fn descendant_count(pid: u32) -> usize {
    #[cfg(target_os = "linux")]
    {
        let mut children: std::collections::HashMap<u32, Vec<u32>> = Default::default();
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                let Ok(child_pid) = name.parse::<u32>() else {
                    continue;
                };
                let stat = std::fs::read_to_string(format!("/proc/{child_pid}/stat"));
                let Ok(stat) = stat else { continue };
                // comm may contain spaces/parens; parent pid follows the last ')'.
                if let Some(rest) = stat.rsplit_once(')').map(|(_, rest)| rest) {
                    let mut fields = rest.split_whitespace();
                    let _state = fields.next();
                    if let Some(parent) = fields.next().and_then(|p| p.parse::<u32>().ok()) {
                        children.entry(parent).or_default().push(child_pid);
                    }
                }
            }
        }
        let mut total = 0usize;
        let mut stack = vec![pid];
        while let Some(current) = stack.pop() {
            if let Some(kids) = children.get(&current) {
                total += kids.len();
                stack.extend(kids.iter().copied());
            }
        }
        total
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        0
    }
}

/// Read a file as JSON-lines.
pub fn jsonl(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("fixture line is JSON"))
        .collect()
}

/// Path to a checked-in protocol fixture.
pub fn fixture(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(relative)
}
