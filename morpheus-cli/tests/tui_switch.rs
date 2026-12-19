//! Switching model and harness through the real terminal.
//!
//! Ctrl+P opens the model picker; selecting a model updates the persistent
//! status line. Tab cycles roles and applies that role's declared harness, so
//! the status line changes harness without starting a turn.

mod support;

use std::time::Duration;
use support::provider::{Chunk, FakeProvider};
use support::TestWorkspace;

const START: Duration = Duration::from_secs(25);

fn set_toml_string(toml: &str, key: &str, value: &str) -> String {
    let prefix = format!("{key} = ");
    let mut replaced = false;
    let mut out: Vec<String> = toml
        .lines()
        .map(|line| {
            if !replaced && line.trim_start().starts_with(&prefix) {
                replaced = true;
                format!("{key} = \"{value}\"")
            } else {
                line.to_string()
            }
        })
        .collect();
    if !replaced {
        out.push(format!("{key} = \"{value}\""));
    }
    out.join("\n") + "\n"
}

#[test]
fn the_model_picker_changes_the_model_and_tab_cycles_the_harness() {
    let ws = TestWorkspace::new("tui-switch");
    ws.init();
    // Ensure the implementer profile explicitly declares an external harness
    // distinct from `morpheus`, so the Tab-cycle assertion holds deterministically
    // regardless of which CLIs happen to be installed on the test host's PATH.
    let implementer = ws.read(".morpheus/profiles/implementer.toml");
    let implementer = set_toml_string(&implementer, "harness", "claude");
    let implementer = set_toml_string(&implementer, "adapter_tier", "native_cli");
    ws.write(".morpheus/profiles/implementer.toml", &implementer);
    let added = ws.run(&[
        "models",
        "add",
        "ollama",
        "fixture-model-zeta",
        "--workspace",
        "--label",
        "Fixture Zeta",
    ]);
    assert!(
        added.status.success(),
        "models add failed: {}",
        String::from_utf8_lossy(&added.stderr)
    );

    let provider = FakeProvider::start(|_body, _index| {
        vec![Chunk::text("unused"), Chunk::Finish("stop"), Chunk::Done]
    });
    let mut tui = ws.spawn_pane_with_env(
        &[
            "--role",
            "free",
            "--harness",
            "morpheus",
            "--provider",
            "ollama",
            "--base-url",
            &provider.base_url(),
        ],
        42,
        140,
        &[("OLLAMA_HOST", provider.base_url())],
    );
    tui.wait_for_text("Ctrl+C quit", START);

    // Model switch.
    tui.ctrl('p').expect("ctrl+p");
    tui.wait_for_text("◆ models", Duration::from_secs(10));
    for ch in "fixture-model-zeta".chars() {
        tui.write_text(&ch.to_string()).expect("type filter");
    }
    tui.wait_for_text("Fixture Zeta", Duration::from_secs(10));
    tui.enter().expect("select model");
    tui.wait_for_text("fixture-model-zeta", START);
    // The picker is gone and the status line carries the selection.
    assert!(
        support::wait_until(Duration::from_secs(5), || {
            (!tui.screen_contains("◆ models")).then_some(())
        })
        .is_some(),
        "the model picker did not close\n{}",
        tui.dump()
    );

    // Harness switch: free -> orchestrator -> implementer. The implementer
    // profile declares claude, so the harness line must change.
    tui.write_bytes(b"\t").expect("tab");
    tui.wait_for_text("orchestrator", Duration::from_secs(10));
    tui.write_bytes(b"\t").expect("tab");
    tui.wait_for_text("implementer", Duration::from_secs(10));
    let switched = tui.wait_for("claude", Duration::from_secs(10));
    assert!(
        switched.is_some(),
        "the harness line never changed to the role's harness\n{}",
        tui.dump()
    );

    tui.write_text("/quit").expect("quit");
    tui.enter().expect("enter");
    let code = tui
        .wait_for_exit(Duration::from_secs(15))
        .unwrap_or_else(|| panic!("TUI did not exit\n{}", tui.dump()));
    assert_eq!(code, 0, "clean exit\n{}", tui.dump());
}

#[cfg(unix)]
mod tui_resilience_pty {
    use super::*;
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Instant;

    struct RawPtyHarness {
        child: std::process::Child,
        master: File,
        slave_keepalive: File,
        captured: Arc<Mutex<Vec<u8>>>,
    }

    impl RawPtyHarness {
        fn spawn(
            ws: &TestWorkspace,
            args: &[&str],
            rows: u16,
            cols: u16,
            envs: &[(&str, String)],
        ) -> Self {
            let master_fd =
                unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
            assert!(master_fd >= 0, "posix_openpt failed");
            let master = unsafe { File::from_raw_fd(master_fd) };
            assert_eq!(unsafe { libc::grantpt(master_fd) }, 0, "grantpt failed");
            assert_eq!(unsafe { libc::unlockpt(master_fd) }, 0, "unlockpt failed");

            let mut name_buf = [0i8; 128];
            assert_eq!(
                unsafe { libc::ptsname_r(master_fd, name_buf.as_mut_ptr(), name_buf.len()) },
                0,
                "ptsname_r failed"
            );
            let slave_name: String = name_buf
                .iter()
                .take_while(|c| **c != 0)
                .map(|c| *c as u8 as char)
                .collect();
            let slave_c = std::ffi::CString::new(slave_name).unwrap();
            let slave_fd = unsafe {
                libc::open(
                    slave_c.as_ptr(),
                    libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
                )
            };
            assert!(slave_fd >= 0, "open pty slave failed");
            let slave = unsafe { File::from_raw_fd(slave_fd) };

            let ws_size = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            assert_eq!(
                unsafe { libc::ioctl(master_fd, libc::TIOCSWINSZ, &ws_size) },
                0,
                "initial TIOCSWINSZ failed"
            );

            let bin = support::morpheus_binary();
            let slave_raw = slave.as_raw_fd();
            let mut cmd = Command::new(&bin);
            cmd.arg("--dir")
                .arg(&ws.dir)
                .args(args)
                .current_dir(&ws.dir)
                .env("HOME", &ws.home)
                .env("XDG_CONFIG_HOME", ws.home.join(".config"))
                .env("XDG_DATA_HOME", ws.home.join(".local/share"))
                .env("XDG_CACHE_HOME", ws.home.join(".cache"))
                .env("MORPHEUS_DISABLE_LIVE_MODEL_DISCOVERY", "1")
                .env("TERM", "xterm-256color")
                .env("COLORTERM", "truecolor")
                .env("COLUMNS", cols.to_string())
                .env("LINES", rows.to_string())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            for (k, v) in envs {
                cmd.env(k, v);
            }
            // SAFETY: only async-signal-safe syscalls inside `pre_exec`.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    let _ = libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0);
                    if libc::dup2(slave_raw, 0) == -1
                        || libc::dup2(slave_raw, 1) == -1
                        || libc::dup2(slave_raw, 2) == -1
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                    if slave_raw > 2 {
                        libc::close(slave_raw);
                    }
                    libc::signal(libc::SIGINT, libc::SIG_DFL);
                    libc::signal(libc::SIGTERM, libc::SIG_DFL);
                    libc::signal(libc::SIGHUP, libc::SIG_DFL);
                    Ok(())
                });
            }
            let child = cmd.spawn().expect("spawn morpheus in PTY");

            let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
            let captured_bg = Arc::clone(&captured);
            let mut reader = master.try_clone().expect("clone master reader");
            let mut responder = master.try_clone().expect("clone master responder");
            thread::spawn(move || {
                let mut buf = [0u8; 8192];
                let mut answered_da = false;
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let slice = &buf[..n];
                            if !answered_da
                                && (slice.windows(4).any(|w| w == b"\x1b[?u")
                                    || slice.windows(3).any(|w| w == b"\x1b[c"))
                            {
                                answered_da = true;
                                let _ = responder.write_all(b"\x1b[?1;2c");
                                let _ = responder.flush();
                            }
                            if let Ok(mut guard) = captured_bg.lock() {
                                guard.extend_from_slice(slice);
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            });

            Self {
                child,
                master,
                slave_keepalive: slave,
                captured,
            }
        }

        fn slave_lflag(&self) -> libc::tcflag_t {
            let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
            let rc =
                unsafe { libc::tcgetattr(self.slave_keepalive.as_raw_fd(), termios.as_mut_ptr()) };
            assert_eq!(rc, 0, "tcgetattr on PTY slave failed");
            unsafe { termios.assume_init().c_lflag }
        }

        fn wait_for_raw_mode(&self, timeout: Duration) {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                let lflag = self.slave_lflag();
                if (lflag & libc::ICANON) == 0 && (lflag & libc::ECHO) == 0 {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            panic!(
                "TUI did not enter raw mode within {timeout:?} (lflag={:#x})",
                self.slave_lflag()
            );
        }

        fn wait_for_captured_subslice(&self, needle: &[u8], timeout: Duration) {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if let Ok(guard) = self.captured.lock() {
                    if guard.windows(needle.len()).any(|w| w == needle) {
                        return;
                    }
                }
                thread::sleep(Duration::from_millis(20));
            }
            let dump = self
                .captured
                .lock()
                .map(|g| String::from_utf8_lossy(&g).into_owned())
                .unwrap_or_default();
            panic!(
                "timed out waiting for {:?} in PTY output:\n{dump}",
                String::from_utf8_lossy(needle)
            );
        }

        fn resize_and_sigwinch(&self, cols: u16, rows: u16) {
            let ws = libc::winsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            assert_eq!(
                unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) },
                0,
                "TIOCSWINSZ({cols}x{rows}) failed"
            );
            unsafe {
                libc::kill(self.child.id() as libc::pid_t, libc::SIGWINCH);
            }
        }

        fn send_signal(&self, sig: libc::c_int) {
            assert_eq!(
                unsafe { libc::kill(self.child.id() as libc::pid_t, sig) },
                0,
                "kill({sig}) failed"
            );
        }

        fn wait_for_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if let Some(status) = self.child.try_wait().expect("try_wait") {
                    return status;
                }
                thread::sleep(Duration::from_millis(20));
            }
            panic!("child did not exit within {timeout:?}");
        }

        fn captured_len(&self) -> usize {
            self.captured.lock().map(|g| g.len()).unwrap_or(0)
        }

        fn captured_since(&self, offset: usize) -> Vec<u8> {
            self.captured
                .lock()
                .map(|g| g.get(offset..).unwrap_or(&[]).to_vec())
                .unwrap_or_default()
        }
    }

    impl Drop for RawPtyHarness {
        fn drop(&mut self) {
            if let Ok(None) = self.child.try_wait() {
                unsafe {
                    libc::kill(self.child.id() as libc::pid_t, libc::SIGKILL);
                }
                let _ = self.child.wait();
            }
        }
    }

    #[test]
    fn tui_survives_tiny_resize_and_restores_termios_on_sigterm() {
        let ws = TestWorkspace::new("tui-resize-sigterm");
        ws.init();
        let provider = FakeProvider::start(|_body, _index| {
            vec![Chunk::text("unused"), Chunk::Finish("stop"), Chunk::Done]
        });

        let mut pty = RawPtyHarness::spawn(
            &ws,
            &[],
            24,
            80,
            &[("OLLAMA_HOST", provider.base_url())],
        );

        pty.wait_for_raw_mode(START);
        pty.wait_for_captured_subslice(b"\x1b[?1049h", START);
        pty.wait_for_captured_subslice(b"MORPHEUS", START);

        // Repro Bug #7(a): resize through 10x3..=10x6 (and 1x1) with draw dwell.
        for &(cols, rows) in &[(10, 3), (10, 4), (10, 5), (10, 6), (1, 1), (80, 24)] {
            pty.resize_and_sigwinch(cols, rows);
            thread::sleep(Duration::from_millis(120));
            assert!(
                pty.child.try_wait().expect("try_wait").is_none(),
                "TUI crashed on resize to {cols}x{rows}!"
            );
        }

        // Repro Bug #7(b): send SIGTERM while running in raw mode.
        let before_sigterm = pty.captured_len();
        pty.send_signal(libc::SIGTERM);
        let status = pty.wait_for_exit(Duration::from_secs(10));
        assert_eq!(
            status.code(),
            Some(143),
            "SIGTERM must exit cleanly with 128+15=143, got {status:?}"
        );
        thread::sleep(Duration::from_millis(50));

        let lflag = pty.slave_lflag();
        assert_ne!(
            lflag & libc::ICANON,
            0,
            "SIGTERM left terminal in non-canonical raw mode (lflag={lflag:#x})"
        );
        assert_ne!(
            lflag & libc::ECHO,
            0,
            "SIGTERM left terminal with ECHO disabled (lflag={lflag:#x})"
        );

        let teardown = pty.captured_since(before_sigterm);
        assert!(
            teardown.windows(8).any(|w| w == b"\x1b[?1049l"),
            "SIGTERM teardown must leave alternate screen: {:?}",
            String::from_utf8_lossy(&teardown)
        );
        assert!(
            teardown.windows(8).any(|w| w == b"\x1b[?2004l"),
            "SIGTERM teardown must disable bracketed paste: {:?}",
            String::from_utf8_lossy(&teardown)
        );
        assert!(
            teardown.windows(8).any(|w| w == b"\x1b[?1000l")
                || teardown.windows(8).any(|w| w == b"\x1b[?1006l"),
            "SIGTERM teardown must disable mouse capture: {:?}",
            String::from_utf8_lossy(&teardown)
        );
        assert!(
            teardown.windows(6).any(|w| w == b"\x1b[?25h"),
            "SIGTERM teardown must show cursor: {:?}",
            String::from_utf8_lossy(&teardown)
        );
    }

    #[test]
    fn tui_restores_termios_on_sighup() {
        let ws = TestWorkspace::new("tui-sighup");
        ws.init();
        let provider = FakeProvider::start(|_body, _index| {
            vec![Chunk::text("unused"), Chunk::Finish("stop"), Chunk::Done]
        });

        let mut pty = RawPtyHarness::spawn(
            &ws,
            &[],
            24,
            80,
            &[("OLLAMA_HOST", provider.base_url())],
        );

        pty.wait_for_raw_mode(START);
        pty.wait_for_captured_subslice(b"MORPHEUS", START);

        let before_sighup = pty.captured_len();
        pty.send_signal(libc::SIGHUP);
        let status = pty.wait_for_exit(Duration::from_secs(10));
        assert_eq!(
            status.code(),
            Some(129),
            "SIGHUP must exit cleanly with 128+1=129, got {status:?}"
        );
        thread::sleep(Duration::from_millis(50));

        let lflag = pty.slave_lflag();
        assert_ne!(
            lflag & libc::ICANON,
            0,
            "SIGHUP left terminal in non-canonical raw mode (lflag={lflag:#x})"
        );
        assert_ne!(
            lflag & libc::ECHO,
            0,
            "SIGHUP left terminal with ECHO disabled (lflag={lflag:#x})"
        );
        let teardown = pty.captured_since(before_sighup);
        assert!(
            teardown.windows(8).any(|w| w == b"\x1b[?1049l"),
            "SIGHUP teardown must leave alternate screen"
        );
    }

    #[test]
    fn tui_compact_reduces_wire_payload_and_preserves_context_across_turn_2() {
        let ws = TestWorkspace::new("tui-compact-wire");
        ws.init();

        let captured_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let bodies_cb = Arc::clone(&captured_bodies);
        let verbose_reply = format!(
            "Investigated src/critical_auth_fix.rs and identified the exact token leak root cause in the authentication middleware handler.\n\nDetailed diagnostic trace dump:\n{}\nUNIQUE_PRE_COMPACT_TAIL_99999\nEND_OF_VERBOSE_TRACE",
            "ordinary verbose diagnostic output prose line repeated for compaction testing. "
                .repeat(140)
        );
        let provider = FakeProvider::start(move |body, _index| {
            let body_str = body.to_string();
            let reply = if body_str.contains("verify the patch tests") {
                if let Ok(mut guard) = bodies_cb.lock() {
                    guard.push(body_str);
                }
                "TURN_TWO_AFTER_COMPACT_ACK".to_string()
            } else if body_str.contains("apply the patch now") {
                if let Ok(mut guard) = bodies_cb.lock() {
                    guard.push(body_str);
                }
                "TURN_ONE_AFTER_COMPACT_ACK".to_string()
            } else if body_str.contains("inspect src/critical_auth_fix.rs for token leak") {
                if let Ok(mut guard) = bodies_cb.lock() {
                    guard.push(body_str);
                }
                verbose_reply.clone()
            } else {
                "probe_ok".to_string()
            };
            vec![Chunk::text(reply), Chunk::Finish("stop"), Chunk::Done]
        });

        let mut tui = ws.spawn_pane_with_env(
            &[
                "--role",
                "free",
                "--harness",
                "morpheus",
                "--provider",
                "ollama",
                "--base-url",
                &provider.base_url(),
            ],
            42,
            140,
            &[
                ("OLLAMA_HOST", provider.base_url()),
                ("HOSTNAME", "compacthost".into()),
            ],
        );
        tui.wait_for_text("Ctrl+C quit", START);

        tui.write_text("inspect src/critical_auth_fix.rs for token leak")
            .expect("type turn 0");
        tui.enter().expect("send turn 0");
        tui.wait_for_text("END_OF_VERBOSE_TRACE", START);

        tui.write_text("/compact focus on critical_auth_fix")
            .expect("type /compact");
        tui.enter().expect("run /compact");
        tui.wait_for_text("context compacted", START);

        tui.write_text("apply the patch now").expect("type turn 1");
        tui.enter().expect("send turn 1");
        tui.wait_for_text("TURN_ONE_AFTER_COMPACT_ACK", START);

        tui.write_text("verify the patch tests")
            .expect("type turn 2");
        tui.enter().expect("send turn 2");
        tui.wait_for_text("TURN_TWO_AFTER_COMPACT_ACK", START);

        tui.write_text("/quit").expect("type /quit");
        tui.enter().expect("send /quit");
        let code = tui
            .wait_for_exit(Duration::from_secs(15))
            .unwrap_or_else(|| panic!("TUI did not exit\n{}", tui.dump()));
        assert_eq!(code, 0, "clean exit\n{}", tui.dump());

        let bodies = captured_bodies.lock().unwrap().clone();
        assert_eq!(
            bodies.len(),
            3,
            "expected 3 provider turns, got {}",
            bodies.len()
        );

        let req1 = &bodies[1];
        let req2 = &bodies[2];

        assert!(
            req1.contains("MORPHEUS COMPACTED CONTEXT"),
            "Turn 1 after /compact must include compacted checkpoint:\n{req1}"
        );
        assert!(
            req1.contains("critical_auth_fix"),
            "Turn 1 after /compact must retain key compacted artifact:\n{req1}"
        );
        assert!(
            !req1.contains("UNIQUE_PRE_COMPACT_TAIL_99999"),
            "Turn 1 after /compact must NOT re-send raw pre-compact assistant bloat:\n{req1}"
        );
        assert!(
            req1.len() < bodies[0].len() + 3500,
            "Turn 1 wire body ({} bytes) must strictly reduce context instead of doubling pre-compact bloat (turn 0 was {} bytes)",
            req1.len(),
            bodies[0].len()
        );

        assert!(
            req2.contains("MORPHEUS COMPACTED CONTEXT"),
            "Turn 2 after /compact must preserve compacted checkpoint (not drop it):\n{req2}"
        );
        assert!(
            req2.contains("critical_auth_fix"),
            "Turn 2 after /compact must preserve compacted focus/artifacts:\n{req2}"
        );
        assert!(
            req2.contains("TURN_ONE_AFTER_COMPACT_ACK"),
            "Turn 2 after /compact must preserve Turn 1 reply:\n{req2}"
        );
        assert!(
            !req2.contains("UNIQUE_PRE_COMPACT_TAIL_99999"),
            "Turn 2 after /compact must NOT resurrect pre-compact bloat:\n{req2}"
        );
    }
}
