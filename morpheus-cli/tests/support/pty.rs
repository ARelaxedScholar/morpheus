//! POSIX PTY driver for the real compiled `morpheus` binary.
//!
//! The binary is launched exactly as an operator launches it: a real terminal,
//! raw mode, alternate screen, the actual Ratatui renderer, the actual input
//! parser. Tests assert against the reconstructed screen buffer, never against
//! an internal state struct, so a feature that exists in code but never
//! reaches the terminal fails here.

#![cfg(unix)]

use super::screen::Screen;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub struct PtySession {
    child: Child,
    master: File,
    screen: Arc<Mutex<Screen>>,
    changed: Arc<Condvar>,
    eof: Arc<AtomicBool>,
    rows: u16,
    cols: u16,
    exit: Option<i32>,
}

impl PtySession {
    pub fn spawn(
        program: &Path,
        args: &[String],
        cwd: &Path,
        envs: &[(&str, String)],
        rows: u16,
        cols: u16,
    ) -> io::Result<Self> {
        let rows = rows.max(10);
        let cols = cols.max(40);
        let master_fd =
            unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
        if master_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let master = unsafe { File::from_raw_fd(master_fd) };
        if unsafe { libc::grantpt(master_fd) } != 0 || unsafe { libc::unlockpt(master_fd) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let slave_name = pty_slave_name(master_fd)?;
        let slave_c = std::ffi::CString::new(slave_name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad pty slave path"))?;
        let slave_fd = unsafe {
            libc::open(
                slave_c.as_ptr(),
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
            )
        };
        if slave_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let slave = unsafe { File::from_raw_fd(slave_fd) };
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            libc::ioctl(master_fd, libc::TIOCSWINSZ, &ws);
        }

        let slave_raw = slave.as_raw_fd();
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env("COLUMNS", cols.to_string())
            .env("LINES", rows.to_string())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        for (key, value) in envs {
            command.env(key, value);
        }
        // SAFETY: only async-signal-safe syscalls inside `pre_exec`.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                let _ = libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0);
                if libc::dup2(slave_raw, 0) == -1
                    || libc::dup2(slave_raw, 1) == -1
                    || libc::dup2(slave_raw, 2) == -1
                {
                    return Err(io::Error::last_os_error());
                }
                if slave_raw > 2 {
                    libc::close(slave_raw);
                }
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
                Ok(())
            });
        }
        let child = command.spawn()?;

        let screen = Arc::new(Mutex::new(Screen::new(rows, cols)));
        let eof = Arc::new(AtomicBool::new(false));
        let changed = Arc::new(Condvar::new());
        let mut reader = master.try_clone()?;
        let mut responder = master.try_clone()?;
        let screen_bg = Arc::clone(&screen);
        let eof_bg = Arc::clone(&eof);
        let changed_bg = Arc::clone(&changed);
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            // Crossterm asks the terminal for keyboard-enhancement flags and
            // primary device attributes, waiting up to 2 s for an answer. A
            // bare PTY has no terminal on the other end, so answer like one:
            // a primary device attributes reply makes crossterm resolve
            // "unsupported" immediately instead of stalling the first frame.
            let mut answered_attributes = false;
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if !answered_attributes
                            && (buf[..n].windows(4).any(|w| w == b"\x1b[?u")
                                || buf[..n].windows(3).any(|w| w == b"\x1b[c"))
                        {
                            answered_attributes = true;
                            let _ = responder.write_all(b"\x1b[?1;2c");
                            let _ = responder.flush();
                        }
                        if let Ok(mut guard) = screen_bg.lock() {
                            guard.feed(&buf[..n]);
                        }
                        changed_bg.notify_all();
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    // Linux reports EIO when the last slave closes.
                    Err(_) => break,
                }
            }
            let _screen = screen_bg.lock().unwrap_or_else(|e| e.into_inner());
            eof_bg.store(true, Ordering::Release);
            changed_bg.notify_all();
        });

        Ok(Self {
            child,
            master,
            screen,
            eof,
            changed,
            rows,
            cols,
            exit: None,
        })
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Raw bytes, for control keys and escape sequences.
    pub fn write_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.master.write_all(bytes)?;
        self.master.flush()
    }

    /// Type literal text (UTF-8). `\r` must be sent explicitly.
    pub fn write_text(&mut self, text: &str) -> io::Result<()> {
        self.write_bytes(text.as_bytes())
    }

    pub fn enter(&mut self) -> io::Result<()> {
        self.write_bytes(b"\r")
    }

    pub fn escape(&mut self) -> io::Result<()> {
        self.write_bytes(b"\x1b")
    }

    /// Alt+<char> (crossterm's ESC-prefixed encoding).
    pub fn alt(&mut self, ch: char) -> io::Result<()> {
        let mut bytes = vec![0x1b];
        let mut buf = [0u8; 4];
        bytes.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        self.write_bytes(&bytes)
    }

    pub fn ctrl(&mut self, ch: char) -> io::Result<()> {
        let byte = (ch.to_ascii_lowercase() as u8) & 0x1f;
        self.write_bytes(&[byte])
    }

    pub fn resize(&mut self, rows: u16, cols: u16) -> io::Result<()> {
        if rows == self.rows && cols == self.cols {
            return Ok(());
        }
        self.rows = rows;
        self.cols = cols;
        if let Ok(mut guard) = self.screen.lock() {
            guard.resize(rows, cols);
        }
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn screen_text(&self) -> String {
        self.screen
            .lock()
            .map(|guard| guard.text())
            .unwrap_or_default()
    }

    pub fn screen_contains(&self, needle: &str) -> bool {
        self.screen
            .lock()
            .map(|guard| guard.contains(needle))
            .unwrap_or(false)
    }

    pub fn invalid_utf8(&self) -> bool {
        self.screen
            .lock()
            .map(|guard| guard.invalid_utf8)
            .unwrap_or(false)
    }

    /// Wait for actual PTY output so timing is not rounded to a polling interval.
    pub fn wait_for(&self, needle: &str, timeout: Duration) -> Option<Instant> {
        self.wait_until(timeout, |screen| screen.contains(needle))
    }

    pub fn wait_until(
        &self,
        timeout: Duration,
        mut predicate: impl FnMut(&Screen) -> bool,
    ) -> Option<Instant> {
        let deadline = Instant::now() + timeout;
        let mut screen = self.screen.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if predicate(&screen) {
                return Some(Instant::now());
            }
            if self.eof.load(Ordering::Acquire) {
                return None;
            }
            let remaining = deadline.checked_duration_since(Instant::now())?;
            screen = self
                .changed
                .wait_timeout(screen, remaining)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }

    pub fn wait_for_text(&self, needle: &str, timeout: Duration) -> Instant {
        self.wait_for(needle, timeout).unwrap_or_else(|| {
            panic!(
                "timed out after {timeout:?} waiting for {needle:?}\n--- screen ---\n{}",
                self.screen_text()
            )
        })
    }

    pub fn wait_for_exit(&mut self, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(code) = self.try_exit() {
                return Some(code);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn try_exit(&mut self) -> Option<i32> {
        if self.exit.is_none() {
            if let Ok(Some(status)) = self.child.try_wait() {
                self.exit = Some(status.code().unwrap_or(-1));
            }
        }
        self.exit
    }

    pub fn is_alive(&mut self) -> bool {
        self.try_exit().is_none()
    }

    /// Snapshot the rendered screen with a marker so failures are diagnosable
    /// without re-running.
    pub fn dump(&self) -> String {
        format!("--- screen ---\n{}\n--- end ---", self.screen_text())
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        if self.exit.is_none() {
            unsafe {
                libc::kill(self.child.id() as libc::pid_t, libc::SIGKILL);
            }
            let _ = self.child.wait();
        }
        // Best-effort: drain and close the master so the reader thread ends.
        let _ = self.master.flush();
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn pty_slave_name(fd: libc::c_int) -> io::Result<String> {
    let mut buf = [0i8; 128];
    let rc = unsafe { libc::ptsname_r(fd, buf.as_mut_ptr(), buf.len()) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as u8)
        .collect();
    String::from_utf8(bytes).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "pty name"))
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn pty_slave_name(fd: libc::c_int) -> io::Result<String> {
    // macOS/BSD have `ptsname` but not `ptsname_r`. It is called once during
    // spawn, before any other PTY work on this process.
    let ptr = unsafe { libc::ptsname(fd) };
    if ptr.is_null() {
        return Err(io::Error::last_os_error());
    }
    let name = unsafe { std::ffi::CStr::from_ptr(ptr) };
    name.to_str()
        .map(str::to_string)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "pty name"))
}
