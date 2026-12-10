//! Local server supervisor: reserve a loopback port, spawn `morpheus serve`,
//! wait for readiness, restart on unexpected exit, and stop it with the pane.
//!
//! This is the t1code-style supervisor shape, kept local-first: no browser, no
//! service manager, no relay. The server owns the event log; the pane attaches
//! to it and uploads turn events.

use crate::error::{Result, RuntimeError};
use crate::serve::{health, random_token, DEFAULT_TOKEN_ENV};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_RESTARTS: u32 = 3;
const READY_TIMEOUT: Duration = Duration::from_secs(8);
const POLL_EVERY: Duration = Duration::from_millis(60);

/// A supervised `morpheus serve` child. Dropping it stops the child.
pub struct RunningServer {
    url: String,
    token: String,
    stop: Arc<AtomicBool>,
    pid: Arc<AtomicU32>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl RunningServer {
    /// Start a server using `binary` (normally the current executable) and wait
    /// until `/health` answers. Restarts up to [`MAX_RESTARTS`] times if the
    /// child exits while the pane is still attached.
    pub fn start_with(binary: &Path, workspace: &Path) -> Result<Self> {
        let port = reserve_port()?;
        let token = random_token();
        let url = format!("http://127.0.0.1:{port}");
        let stop = Arc::new(AtomicBool::new(false));
        let pid = Arc::new(AtomicU32::new(0));
        let (ready_tx, ready_rx) = mpsc::channel();

        let handle = {
            let binary = binary.to_path_buf();
            let workspace = workspace.to_path_buf();
            let token = token.clone();
            let url = url.clone();
            let stop = Arc::clone(&stop);
            let pid = Arc::clone(&pid);
            std::thread::spawn(move || {
                supervise(
                    binary,
                    workspace,
                    port,
                    token,
                    url,
                    stop,
                    pid,
                    ready_tx,
                )
            })
        };

        match ready_rx.recv_timeout(READY_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                url,
                token,
                stop,
                pid,
                handle: Some(handle),
            }),
            Ok(Err(error)) => {
                stop.store(true, Ordering::SeqCst);
                let _ = handle.join();
                Err(RuntimeError::Adapter(error))
            }
            Err(_) => {
                stop.store(true, Ordering::SeqCst);
                let _ = handle.join();
                Err(RuntimeError::Adapter(format!(
                    "session host did not become ready within {}s",
                    READY_TIMEOUT.as_secs()
                )))
            }
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Pid of the current child (0 before the first spawn or after it exits).
    pub fn pid(&self) -> u32 {
        self.pid.load(Ordering::SeqCst)
    }

    /// Stop the child and wait for the supervisor loop to exit.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn supervise(
    binary: PathBuf,
    workspace: PathBuf,
    port: u16,
    token: String,
    url: String,
    stop: Arc<AtomicBool>,
    pid: Arc<AtomicU32>,
    ready: mpsc::Sender<std::result::Result<(), String>>,
) {
    let mut child = match spawn_server(&binary, &workspace, port, &token) {
        Ok(child) => child,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    pid.store(child.id(), Ordering::SeqCst);
    if let Err(error) = wait_ready(&url, &mut child, stop.as_ref()) {
        let _ = child.kill();
        let _ = child.wait();
        let _ = ready.send(Err(error));
        return;
    }
    let _ = ready.send(Ok(()));

    let mut restarts = 0u32;
    loop {
        if stop.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        match child.try_wait() {
            Ok(Some(_)) => {
                restarts += 1;
                if restarts > MAX_RESTARTS {
                    return;
                }
                std::thread::sleep(Duration::from_millis(400));
                match spawn_server(&binary, &workspace, port, &token) {
                    Ok(next) => {
                        pid.store(next.id(), Ordering::SeqCst);
                        child = next;
                        // A failed re-warm is not fatal to the loop; the next
                        // crash still counts against the restart budget.
                        let _ = wait_ready(&url, &mut child, stop.as_ref());
                    }
                    Err(_) => return,
                }
            }
            Ok(None) => std::thread::sleep(POLL_EVERY),
            Err(_) => return,
        }
    }
}

fn spawn_server(
    binary: &Path,
    workspace: &Path,
    port: u16,
    token: &str,
) -> std::result::Result<Child, String> {
    Command::new(binary)
        .arg("--dir")
        .arg(workspace)
        .args(["serve", "--host", "127.0.0.1", "--port", &port.to_string()])
        .env(DEFAULT_TOKEN_ENV, token)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("spawn {}: {error}", binary.display()))
}

fn wait_ready(url: &str, child: &mut Child, stop: &AtomicBool) -> std::result::Result<(), String> {
    let deadline = Instant::now() + READY_TIMEOUT;
    while Instant::now() < deadline {
        if stop.load(Ordering::SeqCst) {
            return Err("supervisor stopped before readiness".into());
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(format!("session host exited before readiness ({status})"));
        }
        if health(url).is_ok() {
            return Ok(());
        }
        std::thread::sleep(POLL_EVERY);
    }
    Err(format!(
        "session host did not answer /health within {}s",
        READY_TIMEOUT.as_secs()
    ))
}

fn reserve_port() -> Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|error| RuntimeError::Adapter(format!("reserve loopback port: {error}")))?;
    let port = listener
        .local_addr()
        .map_err(|error| RuntimeError::Adapter(format!("reserve loopback port: {error}")))?
        .port();
    drop(listener);
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_port_returns_a_bindable_loopback_port() {
        let port = reserve_port().unwrap();
        let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
        assert_eq!(listener.local_addr().unwrap().port(), port);
    }
}
