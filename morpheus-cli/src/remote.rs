//! Opt-in zero-`tokio` HTTP/1.1 + SSE phone bridge and embedded 4D Pentachoron PWA.
//!
//! Zero cost when unused: nothing binds a socket or spawns a thread until the
//! user explicitly runs `morpheus remote`.

use crate::cli::RemoteArgs;
use crate::commands::CliError;
use crate::App;
use morpheus_runtime::{
    create_worktree, get_session_turns, git_branch_label, git_diff, is_workspace_trusted,
    list_checkpoints, list_sessions_summary, resolve_stt_endpoint, snap_and_parse_intent,
    summarize_git_dirty, transcribe_wav, AgentStore, DiffMode, GitDirtySummary, RecallScope,
    RepoLexicon, SessionSummary, StashDraft, StashFilter, StashItem, StashSource, StashStore,
    StashTargetMode,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_REMOTE_PORT: u16 = 7742;
const MAX_HTTP_BODY_BYTES: usize = 12 * 1024 * 1024; // 12 MiB cap (fits ~5 min WAV)
const MAX_HTTP_HEADER_LINES: usize = 64;
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_CONCURRENT_CONNECTIONS: usize = 32;
const MAX_CONCURRENT_SSE: usize = 8;
const MAX_REMOTE_DIFF_BYTES: usize = 64 * 1024; // 64 KiB cap for mobile diff view
const SSE_POLL_INTERVAL: Duration = Duration::from_millis(1500);
const SESSIONS_CACHE_TTL: Duration = Duration::from_secs(15);

fn cached_sessions_summary(
    state_dir: &Path,
    host: &str,
    home_override: Option<&Path>,
    repo: &Path,
    limit: usize,
) -> Vec<SessionSummary> {
    if home_override.is_some() {
        return list_sessions_summary(
            state_dir,
            host,
            home_override,
            &RecallScope::CurrentRepo(repo.to_path_buf()),
            None,
            None,
            false,
            limit,
        )
        .unwrap_or_default();
    }
    type SessionsCacheMap = HashMap<PathBuf, (Instant, Vec<SessionSummary>)>;
    static CACHE: OnceLock<Mutex<SessionsCacheMap>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some((at, rows)) = guard.get(repo) {
            if at.elapsed() < SESSIONS_CACHE_TTL {
                return rows.iter().take(limit).cloned().collect();
            }
        }
    }
    let fresh = list_sessions_summary(
        state_dir,
        host,
        None,
        &RecallScope::CurrentRepo(repo.to_path_buf()),
        None,
        None,
        false,
        limit.max(30),
    )
    .unwrap_or_default();
    if let Ok(mut guard) = cache.lock() {
        guard.insert(repo.to_path_buf(), (Instant::now(), fresh.clone()));
    }
    fresh.into_iter().take(limit).collect()
}

struct ConnSlotGuard {
    active: Arc<AtomicUsize>,
}

impl ConnSlotGuard {
    fn try_acquire(active: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        active
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                (cur < limit).then_some(cur + 1)
            })
            .ok()
            .map(|_| Self {
                active: Arc::clone(active),
            })
    }
}

impl Drop for ConnSlotGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            return Some(percent_decode(v));
        }
    }
    None
}

fn parse_port_from_bind(bind: &str) -> u16 {
    if let Ok(addr) = bind.parse::<SocketAddr>() {
        return addr.port();
    }
    bind.rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .unwrap_or(DEFAULT_REMOTE_PORT)
}

fn replace_bind_port(bind: &str, port: u16) -> String {
    if let Ok(mut addr) = bind.parse::<SocketAddr>() {
        addr.set_port(port);
        return addr.to_string();
    }
    if let Some((host, _)) = bind.rsplit_once(':') {
        format!("{host}:{port}")
    } else {
        format!("{bind}:{port}")
    }
}

fn bind_host(bind: &str) -> &str {
    if let Some(rest) = bind.strip_prefix('[') {
        if let Some((host, _)) = rest.split_once(']') {
            return host;
        }
    }
    bind.rsplit_once(':').map(|(h, _)| h).unwrap_or(bind)
}

fn is_wildcard_bind(bind: &str) -> bool {
    matches!(bind_host(bind), "0.0.0.0" | "::" | "")
}

fn is_loopback_bind(bind: &str) -> bool {
    let host = bind_host(bind);
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Detect the primary non-loopback LAN IPv4 address using the OS routing table
/// via a non-transmitting UDP socket connect.
fn detect_lan_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    for target in ["1.1.1.1:80", "8.8.8.8:80", "192.0.2.1:80"] {
        if socket.connect(target).is_ok() {
            if let Ok(SocketAddr::V4(v4)) = socket.local_addr() {
                let ip = *v4.ip();
                if !ip.is_loopback() && !ip.is_unspecified() && !ip.is_link_local() {
                    return Some(ip);
                }
            }
        }
    }
    None
}

/// Detect the host's Tailscale IPv4 address via `tailscale ip -4`.
fn detect_tailscale_ipv4() -> Option<Ipv4Addr> {
    let out = Command::new("tailscale")
        .args(["ip", "-4"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Ok(ip) = trimmed.parse::<Ipv4Addr>() {
            if !ip.is_loopback() && !ip.is_unspecified() {
                return Some(ip);
            }
        }
    }
    None
}

/// Query `tailscale status --json` and extract `Self.DNSName` (trailing dot stripped).
fn detect_tailscale_dns_name() -> Option<String> {
    let out = Command::new("tailscale")
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val: Value = serde_json::from_slice(&out.stdout).ok()?;
    let dns = val
        .get("Self")
        .and_then(|s| s.get("DNSName"))
        .and_then(|v| v.as_str())?
        .trim()
        .trim_end_matches('.');
    if dns.is_empty() {
        None
    } else {
        Some(dns.to_string())
    }
}

/// Configure `tailscale serve --bg http://127.0.0.1:<port>` with explicit argv
/// and return the live MagicDNS hostname.
fn enable_tailscale_serve(port: u16) -> Result<String, String> {
    let target = format!("http://127.0.0.1:{port}");
    let out = Command::new("tailscale")
        .args(["serve", "--bg", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to run `tailscale serve`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("exit status {}", out.status)
        };
        return Err(detail);
    }
    detect_tailscale_dns_name().ok_or_else(|| {
        "tailscale serve enabled, but Self.DNSName was not found in `tailscale status --json`"
            .to_string()
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedRemoteEndpoints {
    bind: String,
    port: u16,
    url: String,
    urls: Vec<String>,
    lan_url: Option<String>,
    tailscale_url: Option<String>,
    https_url: Option<String>,
    qr_url: Option<String>,
    is_loopback_only: bool,
}

#[allow(clippy::too_many_arguments)]
fn resolve_remote_endpoints(
    bind_arg: &str,
    port_override: Option<u16>,
    lan: bool,
    tailscale: bool,
    tailscale_serve: bool,
    token: &str,
    lan_ip: Option<Ipv4Addr>,
    tailscale_ip: Option<Ipv4Addr>,
    https_dns: Option<&str>,
) -> Result<ResolvedRemoteEndpoints, String> {
    let port = port_override.unwrap_or_else(|| parse_port_from_bind(bind_arg));
    let bind = if tailscale_serve {
        format!("127.0.0.1:{port}")
    } else if tailscale {
        let Some(ip) = tailscale_ip else {
            return Err(
                "could not detect a Tailscale IPv4 address via `tailscale ip -4`; \
                 ensure Tailscale is running or use `--lan` / `--bind <ip>:<port>`"
                    .to_string(),
            );
        };
        format!("{ip}:{port}")
    } else if lan {
        format!("0.0.0.0:{port}")
    } else if let Some(p) = port_override {
        replace_bind_port(bind_arg, p)
    } else {
        bind_arg.to_string()
    };

    let wildcard = is_wildcard_bind(&bind);
    let loopback = is_loopback_bind(&bind);
    let host = bind_host(&bind);

    let https_url = https_dns
        .map(str::trim)
        .map(|s| s.trim_end_matches('.'))
        .filter(|s| !s.is_empty())
        .map(|dns| format!("https://{dns}/?token={token}"));

    let tailscale_url = tailscale_ip
        .filter(|ip| wildcard || host == ip.to_string())
        .map(|ip| format!("http://{ip}:{port}/?token={token}"));

    let lan_url = lan_ip
        .filter(|ip| wildcard || host == ip.to_string())
        .map(|ip| format!("http://{ip}:{port}/?token={token}"));

    let prefer_lan = lan && !tailscale && !tailscale_serve;

    let mut urls = Vec::new();
    let mut push_unique = |candidate: String| {
        if !urls.contains(&candidate) {
            urls.push(candidate);
        }
    };

    if let Some(ref u) = https_url {
        push_unique(u.clone());
    }
    if prefer_lan {
        if let Some(ref u) = lan_url {
            push_unique(u.clone());
        }
        if let Some(ref u) = tailscale_url {
            push_unique(u.clone());
        }
    } else {
        if let Some(ref u) = tailscale_url {
            push_unique(u.clone());
        }
        if let Some(ref u) = lan_url {
            push_unique(u.clone());
        }
    }
    if !wildcard && !loopback {
        push_unique(format!("http://{bind}/?token={token}"));
    }
    if urls.is_empty() {
        // Never advertise 0.0.0.0 as a clickable phone URL; fall back to loopback.
        urls.push(format!("http://127.0.0.1:{port}/?token={token}"));
    }

    let url = urls[0].clone();
    let is_loopback_only = https_url.is_none() && loopback;
    let preferred_qr = if prefer_lan {
        https_url
            .as_ref()
            .or(lan_url.as_ref())
            .or(tailscale_url.as_ref())
    } else {
        https_url
            .as_ref()
            .or(tailscale_url.as_ref())
            .or(lan_url.as_ref())
    };
    let qr_url = if is_loopback_only {
        None
    } else if let Some(u) = preferred_qr {
        Some(u.clone())
    } else if !wildcard {
        Some(url.clone())
    } else {
        None
    };

    Ok(ResolvedRemoteEndpoints {
        bind,
        port,
        url,
        urls,
        lan_url,
        tailscale_url,
        https_url,
        qr_url,
        is_loopback_only,
    })
}

fn configure_headless_stash_command_with_sandbox(
    mut cmd: Command,
    run_dir: &Path,
    item: &StashItem,
    sandbox_mode: morpheus_runtime::SandboxMode,
) -> Command {
    morpheus_runtime::strip_herdr_env(&mut cmd);
    cmd.arg("--dir").arg(run_dir).arg("--json");
    if sandbox_mode.is_enabled() {
        cmd.arg("--sandbox").arg(sandbox_mode.as_str());
        cmd.env("MORPHEUS_SANDBOX", sandbox_mode.as_str());
    }
    cmd.arg("run");
    if let Some(ref harness) = item.target_harness {
        cmd.arg("--harness").arg(harness);
    }
    cmd.arg("--").arg(&item.cleaned_text);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn configure_headless_stash_command(cmd: Command, run_dir: &Path, item: &StashItem) -> Command {
    configure_headless_stash_command_with_sandbox(
        cmd,
        run_dir,
        item,
        crate::cli::effective_sandbox_mode(),
    )
}

#[cfg(test)]
fn build_headless_stash_command(exe: &Path, run_dir: &Path, item: &StashItem) -> Command {
    configure_headless_stash_command(Command::new(exe), run_dir, item)
}

#[cfg(test)]
fn build_headless_stash_command_with_sandbox(
    exe: &Path,
    run_dir: &Path,
    item: &StashItem,
    sandbox_mode: morpheus_runtime::SandboxMode,
) -> Command {
    configure_headless_stash_command_with_sandbox(Command::new(exe), run_dir, item, sandbox_mode)
}

/// Execute a claimed stash item headlessly via `morpheus run` (optionally in a
/// fresh isolated Git worktree). Enforces `morpheus trust` before running.
pub fn execute_stash_item_headless(item: &StashItem) -> Result<String, String> {
    if !item.target_repo.is_dir() {
        return Err(format!(
            "target repo {} does not exist",
            item.target_repo.display()
        ));
    }
    if !is_workspace_trusted(&item.target_repo) {
        return Err("untrusted_workspace".into());
    }

    let mut run_dir = item.target_repo.clone();
    if item.target_mode.is_new_worktree() {
        let wt_name = item
            .target_worktree
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                let short: String = item.id.chars().take(10).collect();
                format!("stash-{short}")
            });
        let (_profile, state_dir) = crate::tui::resolve_cli_profile_state_dir(&item.target_repo);
        let info = create_worktree(&item.target_repo, &state_dir, &wt_name, None)
            .map_err(|e| format!("create_worktree({wt_name}): {e}"))?;
        run_dir = info.path;
    }

    let exe = morpheus_runtime::resolve_self_executable()
        .map_err(|e| format!("resolve current morpheus binary: {e}"))?;
    let mut cmd = configure_headless_stash_command(exe.command(), &run_dir, item);

    let out = cmd
        .output()
        .map_err(|e| format!("spawn headless morpheus run: {e}"))?;
    if out.status.success() {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let summary = serde_json::from_str::<Value>(&stdout)
            .ok()
            .and_then(|v| {
                v.get("reply")
                    .or_else(|| v.get("summary"))
                    .and_then(|s| s.as_str())
                    .map(|s| {
                        s.lines()
                            .next()
                            .unwrap_or("done")
                            .chars()
                            .take(120)
                            .collect()
                    })
            })
            .unwrap_or_else(|| format!("completed in {}", run_dir.display()));
        Ok(summary)
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let first_line = stderr
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("headless run failed");
        Err(format!("exit {:?}: {}", out.status.code(), first_line))
    }
}

/// Spawn a detached background thread that drains a single newly-stashed item
/// headlessly (used by `--spawn` and phone remote "spawn headless").
pub fn spawn_headless_stash_item(item_id: String, repo: PathBuf) {
    let _ = thread::Builder::new()
        .name("morpheus-stash-spawn".into())
        .spawn(move || {
            let Ok(mut store) = StashStore::open_default() else {
                return;
            };
            let Ok(Some(item)) = store.get(&item_id) else {
                return;
            };
            let _ = store.mark_running(&item.id);
            match execute_stash_item_headless(&item) {
                Ok(summary) => {
                    let _ = store.mark_done(&item.id, &summary);
                }
                Err(reason) => {
                    let _ = store.mark_failed(&item.id, &reason, true);
                }
            }
            let _ = repo;
        });
}

fn generate_token() -> String {
    let mut hasher = Sha256::new();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    hasher.update(now.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let mut buf = [0u8; 32];
        if f.read_exact(&mut buf).is_ok() {
            hasher.update(buf);
        }
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(48);
    for b in &digest[..24] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

pub fn run_remote_bridge(app: &App, args: RemoteArgs) -> Result<i32, CliError> {
    let token = Arc::new(args.token.unwrap_or_else(generate_token));
    let default_repo =
        Arc::new(std::fs::canonicalize(&app.dir).unwrap_or_else(|_| app.dir.clone()));

    let port = args
        .port
        .unwrap_or_else(|| parse_port_from_bind(&args.bind));
    let need_network_discovery =
        args.lan || args.tailscale || args.tailscale_serve || is_wildcard_bind(&args.bind);
    let lan_ip = if need_network_discovery {
        detect_lan_ipv4()
    } else {
        None
    };
    let tailscale_ip = if need_network_discovery {
        detect_tailscale_ipv4()
    } else {
        None
    };

    let mut tailscale_serve_err: Option<String> = None;
    let https_dns = if args.tailscale_serve {
        match enable_tailscale_serve(port) {
            Ok(dns) => Some(dns),
            Err(err) => {
                tailscale_serve_err = Some(err);
                None
            }
        }
    } else {
        None
    };

    let endpoints = resolve_remote_endpoints(
        &args.bind,
        args.port,
        args.lan,
        args.tailscale,
        args.tailscale_serve,
        &token,
        lan_ip,
        tailscale_ip,
        https_dns.as_deref(),
    )
    .map_err(CliError::Message)?;

    let listener = TcpListener::bind(&endpoints.bind)
        .map_err(|e| CliError::Message(format!("bind {}: {e}", endpoints.bind)))?;

    if app.json {
        println!(
            "{}",
            json!({
                "ok": true,
                "bind": endpoints.bind,
                "url": endpoints.url,
                "urls": endpoints.urls,
                "lan_url": endpoints.lan_url,
                "tailscale_url": endpoints.tailscale_url,
                "https_url": endpoints.https_url,
                "token": token.as_str(),
                "drain": args.drain,
                "default_repo": default_repo.as_ref(),
            })
        );
    } else {
        println!(
            "Morpheus Remote Bridge listening on http://{}",
            endpoints.bind
        );
        if let Some(ref err) = tailscale_serve_err {
            println!("  Warning: `tailscale serve --bg` failed: {err}");
            println!("  Fallback options:");
            println!("    morpheus remote --tailscale --port {}", endpoints.port);
            println!("    morpheus remote --lan --port {}", endpoints.port);
        }
        if let Some(ref u) = endpoints.https_url {
            println!("  HTTPS (Tailscale Serve, full iOS/Android mic): {u}");
        }
        if args.lan && !args.tailscale && !args.tailscale_serve {
            if let Some(ref u) = endpoints.lan_url {
                println!("  LAN (same Wi-Fi): {u}");
            }
            if let Some(ref u) = endpoints.tailscale_url {
                println!("  Tailscale: {u}");
            }
        } else {
            if let Some(ref u) = endpoints.tailscale_url {
                println!("  Tailscale: {u}");
            }
            if let Some(ref u) = endpoints.lan_url {
                println!("  LAN (same Wi-Fi): {u}");
            }
        }
        if endpoints.https_url.is_none()
            && endpoints.tailscale_url.is_none()
            && endpoints.lan_url.is_none()
        {
            println!("  URL: {}", endpoints.url);
        }
        if endpoints.is_loopback_only {
            println!(
                "  Note: 127.0.0.1 is loopback-only and cannot be reached directly from a phone."
            );
            println!("  Connect from a phone with one of:");
            println!(
                "    morpheus remote --tailscale-serve --port {}   # HTTPS + iOS/Android mic",
                endpoints.port
            );
            println!(
                "    morpheus remote --tailscale --port {}         # Tailscale IPv4",
                endpoints.port
            );
            println!(
                "    morpheus remote --lan --port {}               # Same Wi-Fi LAN",
                endpoints.port
            );
            println!(
                "    adb reverse tcp:{0} tcp:{0}                   # USB Android bridge",
                endpoints.port
            );
        } else if !args.no_qr {
            if let Some(ref qr_target) = endpoints.qr_url {
                if let Some(qr_art) = crate::qr::render_qr_unicode(qr_target) {
                    println!("\n  Scan on phone to pair ({qr_target}):\n");
                    for line in qr_art.lines() {
                        println!("  {line}");
                    }
                    println!();
                }
            }
        }
        if args.drain {
            println!("  Background stash drainer: ENABLED (trusted workspaces only)");
        }
        println!("  Press Ctrl+C to stop.");
    }

    if args.drain {
        let _ = thread::Builder::new()
            .name("morpheus-remote-drainer".into())
            .spawn(remote_drain_loop);
    }

    let active_conns = Arc::new(AtomicUsize::new(0));
    let active_sse = Arc::new(AtomicUsize::new(0));
    for mut stream in listener.incoming().flatten() {
        let Some(guard) = ConnSlotGuard::try_acquire(&active_conns, MAX_CONCURRENT_CONNECTIONS)
        else {
            let _ = send_json(
                &mut stream,
                "503 Service Unavailable",
                &json!({ "ok": false, "error": "too many concurrent connections" }),
            );
            continue;
        };
        let tok = Arc::clone(&token);
        let repo = Arc::clone(&default_repo);
        let sse_counter = Arc::clone(&active_sse);
        let _ = thread::Builder::new()
            .name("morpheus-remote-req".into())
            .spawn(move || {
                let _ =
                    handle_connection_with_guards(stream, &tok, &repo, Some(guard), sse_counter);
            });
    }
    Ok(0)
}

fn remote_drain_loop() {
    loop {
        thread::sleep(Duration::from_secs(3));
        let Ok(mut store) = StashStore::open_default() else {
            continue;
        };
        let Ok(repos) = store.recent_repos(32) else {
            continue;
        };
        for repo in repos {
            if !is_workspace_trusted(&repo) {
                continue;
            }
            if let Ok(Some(item)) = store.claim_next(&repo, None, true, true) {
                let _ = store.mark_running(&item.id);
                match execute_stash_item_headless(&item) {
                    Ok(summary) => {
                        let _ = store.mark_done(&item.id, &summary);
                    }
                    Err(reason) => {
                        let _ = store.mark_failed(&item.id, &reason, true);
                    }
                }
            }
        }
    }
}

struct HttpHead {
    method: String,
    path: String,
    query: String,
    auth_token: Option<String>,
    headers: Vec<(String, String)>,
    content_len: usize,
}

fn read_http_headers(reader: &mut BufReader<TcpStream>) -> std::io::Result<Option<HttpHead>> {
    let mut first_line = String::new();
    let first_n = reader
        .by_ref()
        .take((MAX_HTTP_HEADER_BYTES + 1) as u64)
        .read_line(&mut first_line)?;
    if first_n == 0 || first_line.len() > MAX_HTTP_HEADER_BYTES || !first_line.ends_with('\n') {
        return Ok(None);
    }
    let parts: Vec<&str> = first_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(None);
    }
    let method = parts[0].to_string();
    let (path, query) = match parts[1].split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (parts[1].to_string(), String::new()),
    };

    let mut headers = Vec::new();
    let mut content_len = 0usize;
    let mut auth_token = None;
    let mut header_bytes = first_line.len();
    for _ in 0..MAX_HTTP_HEADER_LINES {
        let remaining = MAX_HTTP_HEADER_BYTES.saturating_sub(header_bytes);
        let mut line = String::new();
        let n = reader
            .by_ref()
            .take((remaining + 1) as u64)
            .read_line(&mut line)?;
        if n == 0 {
            break;
        }
        header_bytes = header_bytes.saturating_add(line.len());
        if header_bytes > MAX_HTTP_HEADER_BYTES {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if kl == "content-length" {
                content_len = val.parse().unwrap_or(0);
            } else if kl == "authorization" {
                if let Some(tok) = val.strip_prefix("Bearer ") {
                    auth_token = Some(tok.trim().to_string());
                }
            }
            headers.push((kl, val));
        }
    }

    if auth_token.is_none() {
        auth_token = query_param(&query, "token");
    }

    Ok(Some(HttpHead {
        method,
        path,
        query,
        auth_token,
        headers,
        content_len,
    }))
}

fn read_http_body(
    reader: &mut BufReader<TcpStream>,
    content_len: usize,
) -> std::io::Result<Vec<u8>> {
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader.read_exact(&mut body)?;
    }
    Ok(body)
}

fn send_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn send_json(stream: &mut TcpStream, status: &str, val: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec());
    send_response(stream, status, "application/json; charset=utf-8", &bytes)
}

fn has_unsafe_path_component(raw: &str) -> bool {
    raw.contains('\0')
        || Path::new(raw)
            .components()
            .any(|c| matches!(c, Component::ParentDir))
}

fn resolve_trusted_voice_repo_with(
    headers: &[(String, String)],
    default_repo: &Path,
    trust_check: impl Fn(&Path) -> bool,
) -> PathBuf {
    let default_canon =
        std::fs::canonicalize(default_repo).unwrap_or_else(|_| default_repo.to_path_buf());
    headers
        .iter()
        .find(|(k, _)| k == "x-morpheus-repo")
        .map(|(_, v)| PathBuf::from(v))
        .filter(|p| p.is_dir())
        .filter(|p| {
            let canon = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
            canon == default_canon || trust_check(p)
        })
        .unwrap_or_else(|| default_repo.to_path_buf())
}

fn resolve_strict_trusted_repo_with(
    raw_repo: Option<&str>,
    default_repo: &Path,
    trust_check: impl Fn(&Path) -> bool,
) -> Result<PathBuf, &'static str> {
    let candidate = match raw_repo.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            if has_unsafe_path_component(raw) {
                return Err("untrusted_workspace");
            }
            PathBuf::from(raw)
        }
        None => default_repo.to_path_buf(),
    };
    if !candidate.is_dir() {
        return Err("repo_not_found");
    }
    let canon = std::fs::canonicalize(&candidate).unwrap_or(candidate);
    if !trust_check(&canon) {
        return Err("untrusted_workspace");
    }
    Ok(canon)
}

fn dirty_summary_json(dirty: Option<GitDirtySummary>) -> Value {
    match dirty {
        Some(d) => json!({
            "changed_files": d.changed_files,
            "added": d.added,
            "deleted": d.deleted,
            "is_dirty": d.is_dirty(),
            "badge": d.compact_badge(),
        }),
        None => Value::Null,
    }
}

fn cap_utf8_bytes(mut text: String, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    text.push_str("\n\n... [diff truncated at 64 KiB]");
    (text, true)
}

fn open_stash_store(stash_db_override: Option<&Path>) -> morpheus_runtime::Result<StashStore> {
    match stash_db_override {
        Some(path) => StashStore::open(path),
        None => StashStore::open_default(),
    }
}

fn build_state_snapshot_with_options(
    requested_repo: Option<&str>,
    default_repo: &Path,
    home_override: Option<&Path>,
    stash_db_override: Option<&Path>,
    trust_check: &dyn Fn(&Path) -> bool,
) -> Result<Value, String> {
    let store = open_stash_store(stash_db_override).map_err(|e| e.to_string())?;
    let _ = store.reap_stale_claims();
    let items = store
        .list(&StashFilter {
            repo: None,
            include_terminal: true,
            limit: Some(50),
        })
        .unwrap_or_default();
    let mut repos = store.recent_repos(16).unwrap_or_default();
    if !repos.iter().any(|r| r == default_repo) {
        repos.insert(0, default_repo.to_path_buf());
    }

    let active_repo = requested_repo
        .map(str::trim)
        .filter(|s| !s.is_empty() && !has_unsafe_path_component(s))
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
        .unwrap_or_else(|| {
            std::fs::canonicalize(default_repo).unwrap_or_else(|_| default_repo.to_path_buf())
        });

    let trusted = trust_check(&active_repo);
    let stt_ready = resolve_stt_endpoint().map(|e| e.label).ok();

    let (git_val, agents_val, sessions_val) = if trusted {
        let branch = git_branch_label(&active_repo);
        let dirty = summarize_git_dirty(&active_repo);
        let tab = crate::default_tab_for(&active_repo);
        let checkpoints = list_checkpoints(&active_repo, &tab)
            .map(|c| c.len())
            .unwrap_or(0);
        let git_info = json!({
            "branch": branch,
            "dirty": dirty_summary_json(dirty),
            "checkpoints": checkpoints,
        });

        let (_profile, state_dir) = crate::tui::resolve_cli_profile_state_dir(&active_repo);
        let agents: Vec<_> = AgentStore::new(&state_dir)
            .list()
            .unwrap_or_default()
            .into_iter()
            .take(30)
            .collect();
        let host = crate::sanitize_segment(&crate::host_name(), "local");
        let sessions = cached_sessions_summary(&state_dir, &host, home_override, &active_repo, 20);

        (git_info, json!(agents), json!(sessions))
    } else {
        (Value::Null, json!([]), json!([]))
    };

    Ok(json!({
        "ok": true,
        "default_repo": default_repo,
        "active_repo": active_repo,
        "trusted": trusted,
        "repos": repos,
        "items": items,
        "stt_backend": stt_ready,
        "git": git_val,
        "agents": agents_val,
        "sessions": sessions_val,
    }))
}

#[allow(clippy::too_many_arguments)]
fn handle_sse_events_with_options(
    mut stream: TcpStream,
    query: &str,
    default_repo: &Path,
    home_override: Option<&Path>,
    stash_db_override: Option<&Path>,
    trust_check: &dyn Fn(&Path) -> bool,
    poll_interval: Duration,
    max_ticks: Option<usize>,
) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let requested_repo = query_param(query, "repo");

    let headers = "HTTP/1.1 200 OK\r\n\
Content-Type: text/event-stream; charset=utf-8\r\n\
Cache-Control: no-cache, no-store\r\n\
Connection: keep-alive\r\n\
X-Accel-Buffering: no\r\n\r\n";
    stream.write_all(headers.as_bytes())?;
    stream.flush()?;

    let mut last_payload = String::new();
    let mut ticks = 0usize;
    loop {
        let snapshot = build_state_snapshot_with_options(
            requested_repo.as_deref(),
            default_repo,
            home_override,
            stash_db_override,
            trust_check,
        )
        .unwrap_or_else(|e| json!({ "ok": false, "error": e }));
        let serialized = serde_json::to_string(&snapshot).unwrap_or_else(|_| "{}".to_string());
        if serialized != last_payload {
            let frame = format!("event: state\ndata: {serialized}\n\n");
            if stream.write_all(frame.as_bytes()).is_err() || stream.flush().is_err() {
                return Ok(());
            }
            last_payload = serialized;
        } else if stream.write_all(b": ping\n\n").is_err() || stream.flush().is_err() {
            return Ok(());
        }

        ticks += 1;
        if max_ticks.is_some_and(|limit| ticks >= limit) {
            return Ok(());
        }
        thread::sleep(poll_interval);
    }
}

#[cfg(test)]
fn handle_connection(
    stream: TcpStream,
    expected_token: &str,
    default_repo: &Path,
) -> std::io::Result<()> {
    let active_sse = Arc::new(AtomicUsize::new(0));
    handle_connection_with_guards(stream, expected_token, default_repo, None, active_sse)
}

fn handle_connection_with_guards(
    stream: TcpStream,
    expected_token: &str,
    default_repo: &Path,
    conn_guard: Option<ConnSlotGuard>,
    active_sse: Arc<AtomicUsize>,
) -> std::io::Result<()> {
    handle_connection_with_options(
        stream,
        expected_token,
        default_repo,
        conn_guard,
        active_sse,
        None,
        None,
        &is_workspace_trusted,
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_connection_with_options(
    mut stream: TcpStream,
    expected_token: &str,
    default_repo: &Path,
    conn_guard: Option<ConnSlotGuard>,
    active_sse: Arc<AtomicUsize>,
    home_override: Option<&Path>,
    stash_db_override: Option<&Path>,
    trust_check: &dyn Fn(&Path) -> bool,
) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let mut reader = BufReader::new(stream.try_clone()?);
    let Some(head) = read_http_headers(&mut reader)? else {
        return Ok(());
    };

    // Public routes: ONLY /, /index.html, /manifest.webmanifest, /icon.svg.
    if head.method == "GET" {
        match head.path.as_str() {
            "/" | "/index.html" => {
                return send_response(
                    &mut stream,
                    "200 OK",
                    "text/html; charset=utf-8",
                    MOBILE_PWA_HTML.as_bytes(),
                );
            }
            "/manifest.webmanifest" => {
                return send_response(
                    &mut stream,
                    "200 OK",
                    "application/manifest+json; charset=utf-8",
                    PWA_MANIFEST_JSON.as_bytes(),
                );
            }
            "/icon.svg" => {
                return send_response(
                    &mut stream,
                    "200 OK",
                    "image/svg+xml; charset=utf-8",
                    PWA_ICON_SVG.as_bytes(),
                );
            }
            _ => {}
        }
    }

    // All /api/* endpoints require constant-time bearer/query token authentication BEFORE
    // allocating or reading any request body (prevents pre-auth memory/slowloris DoS).
    let authorized = head
        .auth_token
        .as_deref()
        .is_some_and(|tok| constant_time_eq(tok.as_bytes(), expected_token.as_bytes()));
    if !authorized {
        return send_json(
            &mut stream,
            "401 Unauthorized",
            &json!({ "ok": false, "error": "unauthorized" }),
        );
    }

    // Dedicated bounded SSE guard so live streams never starve regular API calls.
    if head.method == "GET" && head.path == "/api/events" {
        if query_param(&head.query, "repo")
            .as_deref()
            .is_some_and(has_unsafe_path_component)
        {
            return send_json(
                &mut stream,
                "400 Bad Request",
                &json!({ "ok": false, "error": "invalid_repo_path" }),
            );
        }
        let Some(_sse_guard) = ConnSlotGuard::try_acquire(&active_sse, MAX_CONCURRENT_SSE) else {
            return send_json(
                &mut stream,
                "503 Service Unavailable",
                &json!({ "ok": false, "error": "too many concurrent SSE streams" }),
            );
        };
        drop(conn_guard);
        return handle_sse_events_with_options(
            stream,
            &head.query,
            default_repo,
            home_override,
            stash_db_override,
            trust_check,
            SSE_POLL_INTERVAL,
            None,
        );
    }

    if head.content_len > MAX_HTTP_BODY_BYTES {
        return send_json(
            &mut stream,
            "413 Payload Too Large",
            &json!({ "ok": false, "error": "payload too large" }),
        );
    }
    let body = read_http_body(&mut reader, head.content_len)?;

    match (head.method.as_str(), head.path.as_str()) {
        ("GET", "/api/state") => {
            let requested_repo = query_param(&head.query, "repo");
            if requested_repo
                .as_deref()
                .is_some_and(has_unsafe_path_component)
            {
                return send_json(
                    &mut stream,
                    "400 Bad Request",
                    &json!({ "ok": false, "error": "invalid_repo_path" }),
                );
            }
            match build_state_snapshot_with_options(
                requested_repo.as_deref(),
                default_repo,
                home_override,
                stash_db_override,
                trust_check,
            ) {
                Ok(snapshot) => send_json(&mut stream, "200 OK", &snapshot),
                Err(e) => send_json(
                    &mut stream,
                    "500 Internal Server Error",
                    &json!({ "ok": false, "error": e }),
                ),
            }
        }
        ("GET", "/api/diff") => {
            let requested_repo = query_param(&head.query, "repo");
            let repo = match resolve_strict_trusted_repo_with(
                requested_repo.as_deref(),
                default_repo,
                trust_check,
            ) {
                Ok(r) => r,
                Err("repo_not_found") => {
                    return send_json(
                        &mut stream,
                        "404 Not Found",
                        &json!({ "ok": false, "error": "repo_not_found" }),
                    );
                }
                Err(err) => {
                    return send_json(
                        &mut stream,
                        "403 Forbidden",
                        &json!({ "ok": false, "error": err }),
                    );
                }
            };
            let branch = git_branch_label(&repo);
            let dirty = summarize_git_dirty(&repo);
            let tab = crate::default_tab_for(&repo);
            match git_diff(&repo, &tab, DiffMode::WorkingTree) {
                Ok(report) => {
                    let (body, capped) = cap_utf8_bytes(report.body, MAX_REMOTE_DIFF_BYTES);
                    send_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "ok": true,
                            "repo": repo,
                            "branch": branch,
                            "dirty": dirty_summary_json(dirty),
                            "title": report.title,
                            "diff": body,
                            "truncated": report.truncated || capped,
                            "empty": report.empty,
                        }),
                    )
                }
                Err(e) => send_json(
                    &mut stream,
                    "200 OK",
                    &json!({
                        "ok": true,
                        "repo": repo,
                        "branch": branch,
                        "dirty": dirty_summary_json(dirty),
                        "title": "git diff (working tree)",
                        "diff": "",
                        "truncated": false,
                        "empty": true,
                        "note": e.to_string(),
                    }),
                ),
            }
        }
        ("GET", "/api/sessions") => {
            let requested_repo = query_param(&head.query, "repo");
            let repo = match resolve_strict_trusted_repo_with(
                requested_repo.as_deref(),
                default_repo,
                trust_check,
            ) {
                Ok(r) => r,
                Err("repo_not_found") => {
                    return send_json(
                        &mut stream,
                        "404 Not Found",
                        &json!({ "ok": false, "error": "repo_not_found" }),
                    );
                }
                Err(err) => {
                    return send_json(
                        &mut stream,
                        "403 Forbidden",
                        &json!({ "ok": false, "error": err }),
                    );
                }
            };
            let (_profile, state_dir) = crate::tui::resolve_cli_profile_state_dir(&repo);
            let host = crate::sanitize_segment(&crate::host_name(), "local");
            let sessions = cached_sessions_summary(&state_dir, &host, home_override, &repo, 30);
            send_json(
                &mut stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "repo": repo,
                    "sessions": sessions,
                }),
            )
        }
        ("GET", "/api/session") => {
            let requested_repo = query_param(&head.query, "repo");
            let repo = match resolve_strict_trusted_repo_with(
                requested_repo.as_deref(),
                default_repo,
                trust_check,
            ) {
                Ok(r) => r,
                Err("repo_not_found") => {
                    return send_json(
                        &mut stream,
                        "404 Not Found",
                        &json!({ "ok": false, "error": "repo_not_found" }),
                    );
                }
                Err(err) => {
                    return send_json(
                        &mut stream,
                        "403 Forbidden",
                        &json!({ "ok": false, "error": err }),
                    );
                }
            };
            let Some(id) = query_param(&head.query, "id").filter(|s| !s.trim().is_empty()) else {
                return send_json(
                    &mut stream,
                    "400 Bad Request",
                    &json!({ "ok": false, "error": "missing session id" }),
                );
            };
            let from = query_param(&head.query, "from")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1)
                .max(1);
            let to = query_param(&head.query, "to")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(from.saturating_add(39))
                .max(from);
            let max_chars = query_param(&head.query, "max_chars")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(32_000)
                .clamp(1000, 64_000);
            let (_profile, state_dir) = crate::tui::resolve_cli_profile_state_dir(&repo);
            let host = crate::sanitize_segment(&crate::host_name(), "local");
            match get_session_turns(
                &state_dir,
                &host,
                home_override,
                &repo,
                false,
                &id,
                from,
                to,
                true,
                false,
                max_chars,
            ) {
                Ok(view) => send_json(
                    &mut stream,
                    "200 OK",
                    &json!({
                        "ok": true,
                        "repo": repo,
                        "session": view,
                    }),
                ),
                Err(e) => send_json(
                    &mut stream,
                    "404 Not Found",
                    &json!({ "ok": false, "error": e.to_string() }),
                ),
            }
        }
        ("GET", "/api/agents") => {
            let requested_repo = query_param(&head.query, "repo");
            let repo = match resolve_strict_trusted_repo_with(
                requested_repo.as_deref(),
                default_repo,
                trust_check,
            ) {
                Ok(r) => r,
                Err("repo_not_found") => {
                    return send_json(
                        &mut stream,
                        "404 Not Found",
                        &json!({ "ok": false, "error": "repo_not_found" }),
                    );
                }
                Err(err) => {
                    return send_json(
                        &mut stream,
                        "403 Forbidden",
                        &json!({ "ok": false, "error": err }),
                    );
                }
            };
            let (_profile, state_dir) = crate::tui::resolve_cli_profile_state_dir(&repo);
            match AgentStore::new(&state_dir).list() {
                Ok(agents) => send_json(
                    &mut stream,
                    "200 OK",
                    &json!({
                        "ok": true,
                        "repo": repo,
                        "agents": agents,
                    }),
                ),
                Err(e) => send_json(
                    &mut stream,
                    "500 Internal Server Error",
                    &json!({ "ok": false, "error": e.to_string() }),
                ),
            }
        }
        ("GET", "/api/agent") => {
            let requested_repo = query_param(&head.query, "repo");
            let repo = match resolve_strict_trusted_repo_with(
                requested_repo.as_deref(),
                default_repo,
                trust_check,
            ) {
                Ok(r) => r,
                Err("repo_not_found") => {
                    return send_json(
                        &mut stream,
                        "404 Not Found",
                        &json!({ "ok": false, "error": "repo_not_found" }),
                    );
                }
                Err(err) => {
                    return send_json(
                        &mut stream,
                        "403 Forbidden",
                        &json!({ "ok": false, "error": err }),
                    );
                }
            };
            let Some(id) = query_param(&head.query, "id").filter(|s| !s.trim().is_empty()) else {
                return send_json(
                    &mut stream,
                    "400 Bad Request",
                    &json!({ "ok": false, "error": "missing agent id" }),
                );
            };
            let (_profile, state_dir) = crate::tui::resolve_cli_profile_state_dir(&repo);
            let store = AgentStore::new(&state_dir);
            let agent = match store.inspect(&id) {
                Ok(a) => a,
                Err(e) => {
                    return send_json(
                        &mut stream,
                        "404 Not Found",
                        &json!({ "ok": false, "error": e.to_string() }),
                    );
                }
            };
            let steer_mode = store.steer_mode(&id).unwrap_or("unsupported");
            let mut events = Vec::new();
            let _ = store.watch(&id, false, |ev| {
                events.push(ev);
                Ok(())
            });
            if events.len() > 100 {
                let start = events.len() - 100;
                events.drain(0..start);
            }
            send_json(
                &mut stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "repo": repo,
                    "agent": agent,
                    "steer_mode": steer_mode,
                    "events": events,
                }),
            )
        }
        ("POST", "/api/agent/steer") => {
            let payload: Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    return send_json(
                        &mut stream,
                        "400 Bad Request",
                        &json!({ "ok": false, "error": format!("invalid json: {e}") }),
                    );
                }
            };
            let requested_repo = payload.get("repo").and_then(|v| v.as_str());
            let repo =
                match resolve_strict_trusted_repo_with(requested_repo, default_repo, trust_check) {
                    Ok(r) => r,
                    Err("repo_not_found") => {
                        return send_json(
                            &mut stream,
                            "404 Not Found",
                            &json!({ "ok": false, "error": "repo_not_found" }),
                        );
                    }
                    Err(err) => {
                        return send_json(
                            &mut stream,
                            "403 Forbidden",
                            &json!({ "ok": false, "error": err }),
                        );
                    }
                };
            let id = payload
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let instruction = payload
                .get("instruction")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if id.is_empty() || instruction.is_empty() {
                return send_json(
                    &mut stream,
                    "400 Bad Request",
                    &json!({ "ok": false, "error": "id and instruction are required" }),
                );
            }
            let (_profile, state_dir) = crate::tui::resolve_cli_profile_state_dir(&repo);
            let store = AgentStore::new(&state_dir);
            match store.steer(id, instruction) {
                Ok(state) => send_json(
                    &mut stream,
                    "200 OK",
                    &json!({
                        "ok": true,
                        "id": id,
                        "state": state,
                    }),
                ),
                Err(e) => send_json(
                    &mut stream,
                    "409 Conflict",
                    &json!({ "ok": false, "error": e.to_string() }),
                ),
            }
        }
        ("POST", "/api/voice") => {
            let target_repo =
                resolve_trusted_voice_repo_with(&head.headers, default_repo, trust_check);
            let endpoint = match resolve_stt_endpoint() {
                Ok(ep) => ep,
                Err(e) => {
                    return send_json(
                        &mut stream,
                        "503 Service Unavailable",
                        &json!({ "ok": false, "error": e.to_string() }),
                    );
                }
            };
            let lexicon = RepoLexicon::build(&target_repo, &[]);
            match transcribe_wav(&endpoint, &body, &lexicon) {
                Ok(raw) => {
                    let intent = snap_and_parse_intent(&raw, &lexicon);
                    send_json(
                        &mut stream,
                        "200 OK",
                        &json!({
                            "ok": true,
                            "backend": endpoint.label,
                            "raw_text": intent.raw_text,
                            "cleaned_text": intent.cleaned_text,
                            "action_preview": intent.action_preview(),
                            "intent": intent,
                        }),
                    )
                }
                Err(e) => send_json(
                    &mut stream,
                    "502 Bad Gateway",
                    &json!({ "ok": false, "error": e.to_string() }),
                ),
            }
        }
        ("POST", "/api/stash") => {
            let payload: Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    return send_json(
                        &mut stream,
                        "400 Bad Request",
                        &json!({ "ok": false, "error": format!("invalid json: {e}") }),
                    );
                }
            };
            let text = payload
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                return send_json(
                    &mut stream,
                    "400 Bad Request",
                    &json!({ "ok": false, "error": "empty text" }),
                );
            }
            let requested_repo = payload.get("repo").and_then(|v| v.as_str());
            let repo =
                match resolve_strict_trusted_repo_with(requested_repo, default_repo, trust_check) {
                    Ok(r) => r,
                    Err("repo_not_found") => {
                        return send_json(
                            &mut stream,
                            "404 Not Found",
                            &json!({ "ok": false, "error": "repo_not_found" }),
                        );
                    }
                    Err(err) => {
                        return send_json(
                            &mut stream,
                            "403 Forbidden",
                            &json!({ "ok": false, "error": err }),
                        );
                    }
                };
            let new_wt = payload
                .get("new_worktree")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let wt_name = payload
                .get("worktree_name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let harness = payload
                .get("harness")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let spawn = payload
                .get("spawn_headless")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            let lexicon = RepoLexicon::build(&repo, &[]);
            let intent = snap_and_parse_intent(text, &lexicon);
            let target_mode =
                if new_wt || intent.target_mode_override == Some(StashTargetMode::NewWorktree) {
                    StashTargetMode::NewWorktree
                } else {
                    StashTargetMode::CurrentSession
                };

            let draft = StashDraft {
                source: StashSource::Phone,
                target_repo: repo.clone(),
                target_mode,
                target_worktree: wt_name.or(intent.worktree_name),
                target_harness: harness.or(intent.harness_override),
                spawn_headless: spawn,
                raw_text: intent.raw_text,
                cleaned_text: intent.cleaned_text,
                actions: intent.actions,
            };

            let store = match open_stash_store(stash_db_override) {
                Ok(s) => s,
                Err(e) => {
                    return send_json(
                        &mut stream,
                        "500 Internal Server Error",
                        &json!({ "ok": false, "error": e.to_string() }),
                    );
                }
            };
            match store.enqueue(draft) {
                Ok(item) => {
                    if spawn {
                        spawn_headless_stash_item(item.id.clone(), repo);
                    }
                    send_json(&mut stream, "200 OK", &json!({ "ok": true, "item": item }))
                }
                Err(e) => send_json(
                    &mut stream,
                    "500 Internal Server Error",
                    &json!({ "ok": false, "error": e.to_string() }),
                ),
            }
        }
        ("POST", "/api/stash/action") => {
            let payload: Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(e) => {
                    return send_json(
                        &mut stream,
                        "400 Bad Request",
                        &json!({ "ok": false, "error": format!("invalid json: {e}") }),
                    );
                }
            };
            let id = payload
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let op = payload
                .get("op")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if id.is_empty()
                || id.len() > 128
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                return send_json(
                    &mut stream,
                    "400 Bad Request",
                    &json!({ "ok": false, "error": "invalid stash id" }),
                );
            }
            if !matches!(op, "resume" | "cancel" | "promote") {
                return send_json(
                    &mut stream,
                    "400 Bad Request",
                    &json!({ "ok": false, "error": "invalid stash op" }),
                );
            }
            let store = match open_stash_store(stash_db_override) {
                Ok(s) => s,
                Err(e) => {
                    return send_json(
                        &mut stream,
                        "500 Internal Server Error",
                        &json!({ "ok": false, "error": e.to_string() }),
                    );
                }
            };
            let item = match store.get(id) {
                Ok(Some(item)) => item,
                Ok(None) => {
                    return send_json(
                        &mut stream,
                        "404 Not Found",
                        &json!({ "ok": false, "error": "stash_not_found" }),
                    );
                }
                Err(e) => {
                    return send_json(
                        &mut stream,
                        "500 Internal Server Error",
                        &json!({ "ok": false, "error": e.to_string() }),
                    );
                }
            };
            if matches!(op, "resume" | "promote") && !trust_check(&item.target_repo) {
                return send_json(
                    &mut stream,
                    "403 Forbidden",
                    &json!({ "ok": false, "error": "untrusted_workspace" }),
                );
            }
            let ok = match op {
                "resume" => store.resume(id).unwrap_or(false),
                "cancel" => store.cancel(id).unwrap_or(false),
                "promote" => store.promote(id).unwrap_or(false),
                _ => false,
            };
            send_json(&mut stream, "200 OK", &json!({ "ok": ok }))
        }
        _ => send_json(
            &mut stream,
            "404 Not Found",
            &json!({ "ok": false, "error": "not found", "query": head.query }),
        ),
    }
}

const PWA_MANIFEST_JSON: &str = r##"{
  "name": "Morpheus Remote",
  "short_name": "Morpheus",
  "description": "Mobile control plane for Morpheus coding agents",
  "start_url": "/",
  "display": "standalone",
  "orientation": "portrait",
  "background_color": "#07080d",
  "theme_color": "#07080d",
  "icons": [
    {
      "src": "/icon.svg",
      "sizes": "any",
      "type": "image/svg+xml",
      "purpose": "any maskable"
    }
  ]
}"##;

const PWA_ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 192 192">
  <rect width="192" height="192" rx="40" fill="#07080d"/>
  <rect x="6" y="6" width="180" height="180" rx="34" fill="none" stroke="#1e2438" stroke-width="3"/>
  <g stroke-linecap="round" stroke-linejoin="round" fill="none">
    <line x1="96" y1="30" x2="156" y2="78" stroke="#7aa2f7" stroke-width="3.5"/>
    <line x1="156" y1="78" x2="132" y2="152" stroke="#7aa2f7" stroke-width="3.5"/>
    <line x1="132" y1="152" x2="60" y2="152" stroke="#7aa2f7" stroke-width="3.5"/>
    <line x1="60" y1="152" x2="36" y2="78" stroke="#7aa2f7" stroke-width="3.5"/>
    <line x1="36" y1="78" x2="96" y2="30" stroke="#7aa2f7" stroke-width="3.5"/>
    <line x1="96" y1="30" x2="132" y2="152" stroke="#b4c6ff" stroke-width="2.4" opacity="0.85"/>
    <line x1="96" y1="30" x2="60" y2="152" stroke="#b4c6ff" stroke-width="2.4" opacity="0.85"/>
    <line x1="36" y1="78" x2="156" y2="78" stroke="#5a6bff" stroke-width="2.2" opacity="0.75"/>
    <line x1="36" y1="78" x2="132" y2="152" stroke="#5a6bff" stroke-width="2.0" opacity="0.6"/>
    <line x1="156" y1="78" x2="60" y2="152" stroke="#5a6bff" stroke-width="2.0" opacity="0.6"/>
  </g>
  <g fill="#c0caf5">
    <circle cx="96" cy="30" r="7"/>
    <circle cx="156" cy="78" r="6"/>
    <circle cx="132" cy="152" r="6"/>
    <circle cx="60" cy="152" r="6"/>
    <circle cx="36" cy="78" r="6"/>
  </g>
</svg>"##;

/// Embedded single-file mobile-first PWA featuring the 4D Pentachoron audio-reactive
/// canvas, 16 kHz WAV capture, live SSE updates, two-way agent steering, stash queue
/// controls, session turn viewer, and unified git diff viewer.
/// Strictly uses safe DOM APIs (`createElement` + `textContent`) with zero HTML string injection.
const MOBILE_PWA_HTML: &str = r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no,viewport-fit=cover" />
<meta name="theme-color" content="#07080d" />
<meta name="apple-mobile-web-app-capable" content="yes" />
<meta name="apple-mobile-web-app-status-bar-style" content="black-translucent" />
<meta name="apple-mobile-web-app-title" content="Morpheus" />
<link rel="manifest" href="/manifest.webmanifest" />
<link rel="icon" type="image/svg+xml" href="/icon.svg" />
<link rel="apple-touch-icon" href="/icon.svg" />
<title>Morpheus Remote</title>
<style>
  :root {
    color-scheme: dark;
    --bg: #07080d;
    --surface: #0d1019;
    --surface-2: #121625;
    --border: #1f253a;
    --text: #e6e9f2;
    --muted: #8892b0;
    --accent: #7aa2f7;
    --accent-hi: #5a6bff;
    --green: #9ece6a;
    --amber: #e0af68;
    --red: #f7768e;
    --cyan: #7dcfff;
  }
  * { box-sizing: border-box; -webkit-tap-highlight-color: transparent; }
  html, body {
    margin: 0; padding: 0; background: var(--bg); color: var(--text);
    font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    min-height: 100dvh; overflow-x: hidden;
  }
  body {
    display: flex; flex-direction: column;
    padding-top: env(safe-area-inset-top, 0px);
    padding-bottom: calc(64px + env(safe-area-inset-bottom, 0px));
  }
  header {
    position: sticky; top: 0; z-index: 20;
    background: rgba(7, 8, 13, 0.94); backdrop-filter: blur(10px);
    border-bottom: 1px solid var(--border);
    padding: 10px 12px; display: flex; flex-direction: column; gap: 8px;
  }
  .hdr-top { display: flex; align-items: center; justify-content: space-between; gap: 8px; }
  .brand { display: flex; align-items: center; gap: 7px; font-size: 12px; font-weight: 700; letter-spacing: 0.06em; color: #c0caf5; }
  .dot { width: 8px; height: 8px; border-radius: 50%; background: var(--amber); flex-shrink: 0; }
  .dot.live { background: var(--green); box-shadow: 0 0 8px rgba(158, 206, 106, 0.65); }
  .dot.err { background: var(--red); }
  .badges { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; justify-content: flex-end; }
  .pill {
    background: var(--surface-2); border: 1px solid var(--border); border-radius: 999px;
    padding: 4px 9px; color: #c9d2eb; font-size: 11px; white-space: nowrap;
  }
  .pill.dirty { border-color: rgba(224, 175, 104, 0.45); color: var(--amber); }
  .pill.untrusted { border-color: rgba(247, 118, 142, 0.5); color: var(--red); }
  .hdr-repo { display: flex; gap: 6px; align-items: center; }
  select, input[type="text"], textarea, button {
    font-family: inherit; font-size: 13px; border-radius: 10px;
    border: 1px solid var(--border); background: var(--surface); color: var(--text);
    padding: 9px 10px;
  }
  select { flex: 1; min-width: 0; }
  textarea { width: 100%; min-height: 76px; resize: vertical; line-height: 1.4; }
  button { cursor: pointer; min-height: 38px; font-weight: 600; }
  button.primary { background: var(--accent-hi); border-color: #7987ff; color: #fff; }
  button.secondary { background: var(--surface-2); color: #c9d2eb; }
  button.mini { min-height: 30px; padding: 4px 9px; font-size: 11px; border-radius: 8px; }
  button.danger { background: rgba(247, 118, 142, 0.14); border-color: rgba(247, 118, 142, 0.4); color: var(--red); }
  main { flex: 1; width: 100%; max-width: 640px; margin: 0 auto; padding: 12px; }
  .panel { display: none; flex-direction: column; gap: 12px; }
  .panel.active { display: flex; }
  .penta-wrap { display: flex; flex-direction: column; align-items: center; gap: 8px; }
  canvas { width: min(260px, 68vw); height: min(260px, 68vw); touch-action: none; cursor: pointer; }
  .hint { font-size: 12px; color: var(--muted); text-align: center; line-height: 1.4; }
  .banner {
    background: rgba(224, 175, 104, 0.1); border: 1px solid rgba(224, 175, 104, 0.4);
    color: var(--amber); border-radius: 10px; padding: 9px 11px; font-size: 12px; line-height: 1.4;
  }
  .banner.hidden { display: none; }
  .row { display: flex; gap: 8px; flex-wrap: wrap; align-items: center; }
  .row > .grow { flex: 1; min-width: 0; }
  label.toggle {
    display: inline-flex; align-items: center; gap: 6px;
    background: var(--surface-2); border: 1px solid var(--border);
    border-radius: 10px; padding: 7px 10px; font-size: 12px; color: #c9d2eb;
  }
  .section-title {
    font-size: 11px; letter-spacing: 0.08em; text-transform: uppercase;
    color: var(--muted); margin: 4px 0 0 2px; display: flex; justify-content: space-between; align-items: center;
  }
  .stack { display: flex; flex-direction: column; gap: 8px; }
  .card {
    background: var(--surface); border: 1px solid var(--border);
    border-radius: 12px; padding: 10px 12px; display: flex; flex-direction: column; gap: 7px;
    font-size: 12px;
  }
  .card-meta { display: flex; justify-content: space-between; align-items: center; gap: 8px; color: var(--muted); font-size: 11px; }
  .card-body { color: var(--text); white-space: pre-wrap; word-break: break-word; line-height: 1.45; }
  .card-detail {
    background: #090b12; border: 1px solid #1a2033; border-radius: 8px;
    padding: 8px; color: #a9b1d6; font-size: 11px; white-space: pre-wrap; word-break: break-word;
  }
  .card-actions { display: flex; gap: 6px; flex-wrap: wrap; }
  .steer-row { display: flex; gap: 6px; margin-top: 2px; }
  .steer-row input { flex: 1; min-width: 0; padding: 7px 9px; font-size: 12px; }
  .state-queued, .state-pending { color: var(--accent); }
  .state-running { color: var(--amber); }
  .state-done, .state-completed { color: var(--green); }
  .state-paused, .state-failed, .state-cancelled { color: var(--red); }
  .turn-box { border-left: 2px solid var(--accent); padding-left: 9px; display: flex; flex-direction: column; gap: 5px; }
  .turn-role { font-size: 10px; text-transform: uppercase; letter-spacing: 0.08em; color: var(--muted); }
  .turn-user { color: #c0caf5; white-space: pre-wrap; word-break: break-word; }
  .turn-assistant { color: #a9b1d6; white-space: pre-wrap; word-break: break-word; }
  .turn-tools { color: var(--cyan); font-size: 11px; white-space: pre-wrap; word-break: break-word; }
  .diff-box {
    background: #090b12; border: 1px solid var(--border); border-radius: 10px;
    padding: 8px 0; overflow-x: auto; font-size: 11px; line-height: 1.45;
  }
  .diff-line { padding: 0 10px; white-space: pre; min-width: max-content; }
  .diff-add { background: rgba(158, 206, 106, 0.14); color: var(--green); }
  .diff-del { background: rgba(247, 118, 142, 0.14); color: var(--red); }
  .diff-hunk { background: rgba(125, 207, 255, 0.12); color: var(--cyan); }
  .diff-hdr { color: #c0caf5; font-weight: 700; padding-top: 4px; }
  .diff-ctx { color: #9aa5ce; }
  nav.tabs {
    position: fixed; bottom: 0; left: 0; right: 0; z-index: 25;
    background: rgba(10, 12, 20, 0.96); backdrop-filter: blur(12px);
    border-top: 1px solid var(--border);
    padding: 6px 8px calc(6px + env(safe-area-inset-bottom, 0px));
    display: grid; grid-template-columns: repeat(4, 1fr); gap: 6px;
  }
  nav.tabs button {
    min-height: 44px; padding: 6px 4px; font-size: 11px;
    background: transparent; border: 1px solid transparent; color: var(--muted);
    display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 2px;
  }
  nav.tabs button.active {
    background: var(--surface-2); border-color: var(--border); color: var(--accent);
  }
  .hidden { display: none !important; }
</style>
</head>
<body>
<header>
  <div class="hdr-top">
    <div class="brand">
      <span id="sseDot" class="dot" title="SSE status"></span>
      <span>MORPHEUS</span>
    </div>
    <div class="badges">
      <span id="gitBadge" class="pill hidden"></span>
      <span id="trustBadge" class="pill untrusted hidden">untrusted</span>
      <span id="sttBadge" class="pill">connecting...</span>
    </div>
  </div>
  <div class="hdr-repo">
    <select id="repo" aria-label="Active repository"></select>
    <button id="refreshBtn" class="secondary mini" type="button">Sync</button>
  </div>
</header>

<main>
  <section id="tab-voice" class="panel active">
    <div class="penta-wrap">
      <canvas id="penta" width="420" height="420"></canvas>
      <div id="status" class="hint">Hold or tap the Pentachoron to speak, or type below</div>
    </div>
    <div id="httpsHint" class="banner hidden"></div>
    <textarea id="prompt" placeholder="Spoken or typed intent..."></textarea>
    <div class="row">
      <select id="harness" class="grow" aria-label="Target harness">
        <option value="">Harness: auto</option>
        <option value="morpheus">morpheus</option>
        <option value="claude">claude</option>
        <option value="codex">codex</option>
        <option value="opencode">opencode</option>
        <option value="agy">agy</option>
      </select>
      <label class="toggle"><input id="newWt" type="checkbox" /> worktree</label>
      <label class="toggle"><input id="spawn" type="checkbox" /> spawn</label>
    </div>
    <input id="wtName" type="text" class="hidden" placeholder="Optional worktree name (e.g. fix-auth)" />
    <div class="row">
      <button id="stashBtn" class="primary grow" type="button">Stash to Queue</button>
    </div>
  </section>

  <section id="tab-live" class="panel">
    <div class="section-title">
      <span>Active Workers</span>
      <span id="agentsCount">0</span>
    </div>
    <div id="agentsList" class="stack"></div>
    <div class="section-title">
      <span>Stash Queue</span>
      <span id="queueCount">0</span>
    </div>
    <div id="list" class="stack"></div>
  </section>

  <section id="tab-sessions" class="panel">
    <div id="sessionsListWrap" class="stack">
      <div class="section-title">
        <span>Recent Sessions</span>
        <button id="reloadSessionsBtn" class="secondary mini" type="button">Reload</button>
      </div>
      <div id="sessionsList" class="stack"></div>
    </div>
    <div id="sessionDetailWrap" class="stack hidden">
      <div class="row">
        <button id="sessionsBackBtn" class="secondary mini" type="button">Back</button>
        <span id="sessionDetailTitle" class="hint grow"></span>
      </div>
      <div id="sessionTurns" class="stack"></div>
    </div>
  </section>

  <section id="tab-diff" class="panel">
    <div class="row">
      <span id="diffSummary" class="hint grow">Working tree diff</span>
      <button id="reloadDiffBtn" class="secondary mini" type="button">Refresh Diff</button>
    </div>
    <div id="diffView" class="diff-box"></div>
  </section>
</main>

<nav class="tabs" aria-label="Navigation">
  <button type="button" id="navVoice" class="active">Voice</button>
  <button type="button" id="navLive">Live</button>
  <button type="button" id="navSessions">Sessions</button>
  <button type="button" id="navDiff">Diff</button>
</nav>

<script>
const params = new URLSearchParams(location.search);
const token = params.get('token') || localStorage.getItem('morpheus_token') || '';
if (params.get('token')) localStorage.setItem('morpheus_token', token);

let activeTab = 'voice';
let latestState = null;
let lastReposKey = '';
let sse = null;
let sseRetryMs = 1500;
let sseTimer = null;
const expandedItems = new Set();
const expandedAgents = new Set();

function setHidden(el, hidden) {
  if (!el) return;
  if (el.classList) {
    if (hidden) el.classList.add('hidden');
    else el.classList.remove('hidden');
  } else {
    const cur = String(el.className || '').replace(/\bhidden\b/g, '').trim();
    el.className = hidden ? (cur ? cur + ' hidden' : 'hidden') : cur;
  }
}

function authHeaders(extra) {
  return Object.assign({ 'Authorization': 'Bearer ' + token }, extra || {});
}

function activeRepo() {
  const sel = document.getElementById('repo');
  return (sel && sel.value) || (latestState && latestState.active_repo) || '';
}

function setSseState(mode) {
  const dot = document.getElementById('sseDot');
  if (dot) dot.className = 'dot' + (mode === 'live' ? ' live' : mode === 'err' ? ' err' : '');
}

function formatApiError(err, fallback) {
  if (err === 'untrusted_workspace') {
    return 'Workspace is untrusted. Run `morpheus trust` on desktop to enable this action.';
  }
  if (err === 'repo_not_found') {
    return 'Repository directory not found on host.';
  }
  return String(err || fallback || 'error');
}

// 4D Pentachoron audio-reactive renderer
const S = Math.sqrt(5) / 4;
const VERTS = [
  [S, S, S, -0.25], [S, -S, -S, -0.25], [-S, S, -S, -0.25], [-S, -S, S, -0.25], [0, 0, 0, 1.0]
];
const canvas = document.getElementById('penta');
const ctx = canvas && canvas.getContext ? canvas.getContext('2d') : null;
let rms = 0, low = 0, mid = 0, high = 0, recording = false;
let starting = false, releasedWhileStarting = false, canceledWhileStarting = false;
let audioCtx = null, analyser = null, proc = null, mediaStream = null, pcmChunks = [];
let pointerDownAt = 0, toggleModeActive = false;

function checkMicSupport() {
  const hint = document.getElementById('httpsHint');
  const hasMic = typeof navigator !== 'undefined' && navigator.mediaDevices && navigator.mediaDevices.getUserMedia;
  if (!hasMic) {
    if (hint) {
      hint.textContent = 'Microphone requires HTTPS on phones (blocked on plain HTTP). Restart with: morpheus remote --tailscale-serve — or type below.';
      setHidden(hint, false);
    }
    return false;
  }
  setHidden(hint, true);
  return true;
}
checkMicSupport();

function drawPentachoron(ts) {
  if (!ctx) return;
  const t = ts * 0.001;
  ctx.clearRect(0, 0, canvas.width, canvas.height);
  const s_xw = Math.sin(t * 0.62 + mid * 0.8), c_xw = Math.cos(t * 0.62 + mid * 0.8);
  const s_yw = Math.sin(t * 0.39 + rms * 0.6), c_yw = Math.cos(t * 0.39 + rms * 0.6);
  const s_xz = Math.sin(t * 0.47 + low * 0.5), c_xz = Math.cos(t * 0.47 + low * 0.5);
  const scale = 115 * (1 + low * 0.18 + rms * 0.1);
  const cx = canvas.width / 2, cy = canvas.height / 2;

  const pts = VERTS.map((v, idx) => {
    let [x, y, z, w] = v;
    if (recording) {
      const wave = Math.sin(t * 9.5 + idx * 1.2566);
      const r = 1 + wave * (rms * 0.16 + high * 0.18);
      x *= r; y *= r; z *= r;
      w = Math.max(-1.35, Math.min(1.35, w + wave * high * 0.28));
    }
    let nx = x * c_xw - w * s_xw, nw = x * s_xw + w * c_xw; x = nx; w = nw;
    let ny = y * c_yw - w * s_yw; nw = y * s_yw + w * c_yw; y = ny; w = nw;
    nx = x * c_xz - z * s_xz; let nz = x * s_xz + z * c_xz; x = nx; z = nz;
    const p4 = 2.6 / (2.6 - w);
    const x3 = x * p4, y3 = y * p4, z3 = z * p4;
    const p3 = 4.2 / (4.2 - z3 * 0.55);
    return [cx + x3 * scale * p3, cy - y3 * scale * p3, w * 0.7 + z * 0.3];
  });

  for (let i = 0; i < 5; i++) {
    for (let j = i + 1; j < 5; j++) {
      const d = (pts[i][2] + pts[j][2]) * 0.5 + (recording ? rms * 0.3 : 0);
      ctx.beginPath();
      ctx.moveTo(pts[i][0], pts[i][1]);
      ctx.lineTo(pts[j][0], pts[j][1]);
      ctx.lineWidth = d > 0.15 ? 2.6 : 1.4;
      ctx.strokeStyle = recording
        ? (d > 0.22 ? '#c0caf5' : d > -0.05 ? '#9ece6a' : '#4a6b52')
        : (d > 0.22 ? '#b4c6ff' : d > -0.05 ? '#7aa2f7' : '#3b456b');
      ctx.stroke();
    }
  }
  for (const [x, y, d] of pts) {
    ctx.beginPath();
    ctx.arc(x, y, d > 0.1 ? 4.4 : 2.8, 0, Math.PI * 2);
    ctx.fillStyle = recording ? '#9ece6a' : '#7aa2f7';
    ctx.fill();
  }
  if (!recording) { rms *= 0.9; low *= 0.9; mid *= 0.9; high *= 0.9; }
  requestAnimationFrame(drawPentachoron);
}
requestAnimationFrame(drawPentachoron);

function encodeWav16k(chunks, srcRate) {
  let total = chunks.reduce((a, b) => a + b.length, 0);
  let merged = new Float32Array(total);
  let off = 0;
  for (const c of chunks) { merged.set(c, off); off += c.length; }
  const ratio = srcRate / 16000;
  const outLen = Math.max(1, Math.floor(merged.length / ratio));
  const buf = new ArrayBuffer(44 + outLen * 2);
  const v = new DataView(buf);
  const w = (o, s) => { for (let i = 0; i < s.length; i++) v.setUint8(o + i, s.charCodeAt(i)); };
  w(0, 'RIFF'); v.setUint32(4, 36 + outLen * 2, true); w(8, 'WAVE'); w(12, 'fmt ');
  v.setUint32(16, 16, true); v.setUint16(20, 1, true); v.setUint16(22, 1, true);
  v.setUint32(24, 16000, true); v.setUint32(28, 32000, true); v.setUint16(32, 2, true); v.setUint16(34, 16, true);
  w(36, 'data'); v.setUint32(40, outLen * 2, true);
  for (let i = 0; i < outLen; i++) {
    const s = Math.max(-1, Math.min(1, merged[Math.floor(i * ratio)] || 0));
    v.setInt16(44 + i * 2, s < 0 ? s * 0x8000 : s * 0x7fff, true);
  }
  return new Blob([buf], { type: 'audio/wav' });
}

async function startRec() {
  if (recording || starting) return;
  if (!checkMicSupport()) {
    document.getElementById('status').textContent = 'HTTPS required for mic — use --tailscale-serve';
    return;
  }
  starting = true;
  let pendingStream = null;
  try {
    // Create and resume AudioContext synchronously inside user gesture for iOS Safari.
    const Ctx = window.AudioContext || window.webkitAudioContext;
    if (!audioCtx || audioCtx.state === 'closed') audioCtx = new Ctx();
    if (audioCtx.state === 'suspended') { await audioCtx.resume(); }
    pendingStream = await navigator.mediaDevices.getUserMedia({ audio: true });
    if (canceledWhileStarting) {
      pendingStream.getTracks().forEach(t => t.stop());
      pendingStream = null;
      starting = false;
      releasedWhileStarting = false;
      canceledWhileStarting = false;
      toggleModeActive = false;
      return;
    }
    // Re-check AudioContext state after getUserMedia resolves (iOS Safari may suspend during prompt).
    if (audioCtx.state === 'suspended') { await audioCtx.resume(); }
    if (canceledWhileStarting) {
      pendingStream.getTracks().forEach(t => t.stop());
      pendingStream = null;
      starting = false;
      releasedWhileStarting = false;
      canceledWhileStarting = false;
      toggleModeActive = false;
      return;
    }
    mediaStream = pendingStream;
    pendingStream = null;
    const src = audioCtx.createMediaStreamSource(mediaStream);
    analyser = audioCtx.createAnalyser(); analyser.fftSize = 256;
    proc = audioCtx.createScriptProcessor(2048, 1, 1);
    pcmChunks = [];
    const bins = new Uint8Array(analyser.frequencyBinCount);
    proc.onaudioprocess = (e) => {
      if (!recording) return;
      pcmChunks.push(new Float32Array(e.inputBuffer.getChannelData(0)));
      analyser.getByteFrequencyData(bins);
      const avg = (a, b) => bins.slice(a, b).reduce((x, y) => x + y, 0) / Math.max(1, (b - a) * 255);
      low = avg(0, 8); mid = avg(8, 32); high = avg(32, 96); rms = Math.min(1, (low + mid + high) * 0.9);
    };
    src.connect(analyser); analyser.connect(proc); proc.connect(audioCtx.destination);
    recording = true;
    starting = false;
    if (releasedWhileStarting) {
      releasedWhileStarting = false;
      toggleModeActive = true;
      document.getElementById('status').textContent = 'Recording (tap Pentachoron again to stop)';
    } else {
      document.getElementById('status').textContent = 'Listening... release or tap again to transcribe';
    }
  } catch (e) {
    if (pendingStream) { try { pendingStream.getTracks().forEach(t => t.stop()); } catch {} }
    starting = false;
    recording = false;
    toggleModeActive = false;
    releasedWhileStarting = false;
    canceledWhileStarting = false;
    document.getElementById('status').textContent = 'Mic error: ' + (e && e.message ? e.message : String(e));
  }
}

async function stopRec() {
  if (!recording) return;
  recording = false;
  starting = false;
  toggleModeActive = false;
  releasedWhileStarting = false;
  canceledWhileStarting = false;
  const sr = audioCtx ? audioCtx.sampleRate : 48000;
  try {
    if (proc) { proc.disconnect(); proc = null; }
    if (mediaStream) { mediaStream.getTracks().forEach(t => t.stop()); mediaStream = null; }
  } catch {}
  document.getElementById('status').textContent = 'Transcribing with repo lexicon...';
  const wav = encodeWav16k(pcmChunks, sr);
  try {
    const res = await fetch('/api/voice', {
      method: 'POST',
      headers: authHeaders({ 'X-Morpheus-Repo': activeRepo(), 'Content-Type': 'audio/wav' }),
      body: wav,
    });
    const data = await res.json();
    if (data.ok) {
      document.getElementById('prompt').value = data.cleaned_text || data.raw_text || '';
      document.getElementById('status').textContent = data.action_preview || ('Transcribed via ' + data.backend);
    } else {
      document.getElementById('status').textContent = 'STT: ' + formatApiError(data.error, 'failed');
    }
  } catch (e) {
    document.getElementById('status').textContent = 'Upload failed: ' + e.message;
  }
}

canvas.addEventListener('pointerdown', (e) => {
  e.preventDefault();
  if (starting) {
    canceledWhileStarting = true;
    releasedWhileStarting = false;
    toggleModeActive = false;
    document.getElementById('status').textContent = 'Recording canceled';
    return;
  }
  if (recording && toggleModeActive) {
    stopRec();
    return;
  }
  if (recording) return;
  pointerDownAt = Date.now();
  toggleModeActive = false;
  releasedWhileStarting = false;
  canceledWhileStarting = false;
  startRec();
});

window.addEventListener('pointerup', () => {
  if (starting) {
    if (canceledWhileStarting) return;
    const heldMs = Date.now() - pointerDownAt;
    if (heldMs < 280) {
      releasedWhileStarting = true;
    } else {
      canceledWhileStarting = true;
      releasedWhileStarting = false;
      document.getElementById('status').textContent = 'Recording canceled';
    }
    return;
  }
  if (!recording || toggleModeActive) return;
  const heldMs = Date.now() - pointerDownAt;
  if (heldMs < 280) {
    toggleModeActive = true;
    document.getElementById('status').textContent = 'Recording (tap Pentachoron again to stop)';
  } else {
    stopRec();
  }
});

window.addEventListener('pointercancel', () => {
  if (starting) {
    canceledWhileStarting = true;
    releasedWhileStarting = false;
    toggleModeActive = false;
    document.getElementById('status').textContent = 'Recording canceled';
    return;
  }
  if (recording && !toggleModeActive) {
    stopRec();
  }
});

function safeClassToken(v) {
  const s = String(v || '');
  return /^[a-z0-9_-]+$/i.test(s) ? s : 'unknown';
}

function repoBaseName(p) {
  return String(p || '').split('/').filter(Boolean).pop() || String(p || '');
}

function renderState(data) {
  latestState = data;
  if (!data || !data.ok) {
    document.getElementById('sttBadge').textContent = 'auth error';
    setSseState('err');
    return;
  }
  document.getElementById('sttBadge').textContent = data.stt_backend ? ('STT: ' + data.stt_backend) : 'STT: off';

  const trustBadge = document.getElementById('trustBadge');
  setHidden(trustBadge, data.trusted !== false);

  const gitBadge = document.getElementById('gitBadge');
  if (gitBadge) {
    if (data.git && data.git.branch) {
      const dirty = data.git.dirty && data.git.dirty.badge ? (' ' + data.git.dirty.badge) : '';
      gitBadge.textContent = data.git.branch + dirty;
      gitBadge.className = 'pill' + (dirty ? ' dirty' : '');
    } else {
      setHidden(gitBadge, true);
    }
  }

  const sel = document.getElementById('repo');
  const prev = sel ? sel.value : '';
  const repos = Array.isArray(data.repos) ? data.repos : [];
  if (sel && repos.length > 0) {
    const key = repos.join('\n');
    if (key !== lastReposKey) {
      lastReposKey = key;
      sel.replaceChildren();
      for (const r of repos) {
        const opt = document.createElement('option');
        opt.value = r;
        opt.textContent = repoBaseName(r);
        sel.appendChild(opt);
      }
      if (prev && repos.includes(prev)) sel.value = prev;
      else if (data.active_repo && repos.includes(data.active_repo)) sel.value = data.active_repo;
    }
  }

  const agents = Array.isArray(data.agents) ? data.agents : [];
  const items = Array.isArray(data.items) ? data.items : [];
  const runningCount = agents.filter(a => a.status === 'running').length;
  const queuedCount = items.filter(i => i.state === 'queued' || i.state === 'running').length;
  const navLive = document.getElementById('navLive');
  if (navLive) {
    navLive.textContent = (runningCount + queuedCount) > 0
      ? ('Live (' + (runningCount + queuedCount) + ')')
      : 'Live';
  }

  renderAgents(agents);
  renderQueue(items);
  if (Array.isArray(data.sessions)) {
    renderSessionsList(data.sessions);
  }
}

function renderAgents(agents) {
  const cnt = document.getElementById('agentsCount');
  if (cnt) cnt.textContent = String(agents.length);
  const host = document.getElementById('agentsList');
  if (!host) return;
  // Preserve focus if user is currently typing inside a steer input.
  if (host.contains && document.activeElement && host.contains(document.activeElement) && document.activeElement.tagName === 'INPUT') {
    return;
  }
  host.replaceChildren();
  if (agents.length === 0) {
    const empty = document.createElement('div');
    empty.className = 'hint';
    empty.textContent = latestState && !latestState.trusted
      ? 'Trust this repo on desktop (`morpheus trust`) to inspect workers.'
      : 'No recorded workers in this profile.';
    host.appendChild(empty);
    return;
  }
  for (const ag of agents) {
    const card = document.createElement('div');
    card.className = 'card';
    const meta = document.createElement('div');
    meta.className = 'card-meta';
    const left = document.createElement('span');
    left.textContent = (ag.role || 'worker') + ' · ' + (ag.harness || 'morpheus') + (ag.model ? (' (' + ag.model + ')') : '');
    const right = document.createElement('span');
    right.className = 'state-' + safeClassToken(ag.status);
    right.textContent = String(ag.status || 'unknown');
    meta.appendChild(left);
    meta.appendChild(right);
    card.appendChild(meta);

    const idRow = document.createElement('div');
    idRow.className = 'card-body';
    idRow.textContent = String(ag.id || '');
    card.appendChild(idRow);

    if (ag.status === 'running') {
      const steerRow = document.createElement('div');
      steerRow.className = 'steer-row';
      const inp = document.createElement('input');
      inp.type = 'text';
      inp.placeholder = 'Steer running worker...';
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'primary mini';
      btn.textContent = 'Steer';
      btn.onclick = async () => {
        const text = inp.value.trim();
        if (!text) return;
        btn.disabled = true;
        try {
          const res = await fetch('/api/agent/steer', {
            method: 'POST',
            headers: authHeaders({ 'Content-Type': 'application/json' }),
            body: JSON.stringify({ repo: activeRepo(), id: ag.id, instruction: text }),
          });
          const out = await res.json();
          if (out.ok) {
            inp.value = '';
            btn.textContent = 'Sent';
            setTimeout(() => { btn.textContent = 'Steer'; btn.disabled = false; }, 1200);
          } else {
            btn.textContent = 'Err';
            btn.disabled = false;
            alert(formatApiError(out.error, 'Steer failed'));
          }
        } catch {
          btn.disabled = false;
        }
      };
      steerRow.appendChild(inp);
      steerRow.appendChild(btn);
      card.appendChild(steerRow);
    }

    const actions = document.createElement('div');
    actions.className = 'card-actions';
    const inspectBtn = document.createElement('button');
    inspectBtn.type = 'button';
    inspectBtn.className = 'secondary mini';
    inspectBtn.textContent = expandedAgents.has(ag.id) ? 'Hide Output' : 'Inspect';
    const detail = document.createElement('div');
    detail.className = 'card-detail' + (expandedAgents.has(ag.id) ? '' : ' hidden');
    inspectBtn.onclick = async () => {
      if (expandedAgents.has(ag.id)) {
        expandedAgents.delete(ag.id);
        setHidden(detail, true);
        inspectBtn.textContent = 'Inspect';
      } else {
        expandedAgents.add(ag.id);
        detail.textContent = 'Loading worker events...';
        setHidden(detail, false);
        inspectBtn.textContent = 'Hide Output';
        await loadAgentDetail(ag.id, detail);
      }
    };
    actions.appendChild(inspectBtn);
    card.appendChild(actions);
    card.appendChild(detail);
    if (expandedAgents.has(ag.id)) {
      loadAgentDetail(ag.id, detail);
    }
    host.appendChild(card);
  }
}

async function loadAgentDetail(id, container) {
  try {
    const q = new URLSearchParams({ repo: activeRepo(), id });
    const res = await fetch('/api/agent?' + q.toString(), { headers: authHeaders() });
    const data = await res.json();
    if (!data.ok) {
      container.textContent = 'Error: ' + formatApiError(data.error, 'unavailable');
      return;
    }
    const lines = [];
    if (data.agent && data.agent.task) lines.push('Task: ' + data.agent.task);
    if (data.steer_mode) lines.push('Steer mode: ' + data.steer_mode);
    if (data.agent && data.agent.output) lines.push('Output:\n' + data.agent.output);
    if (Array.isArray(data.events) && data.events.length > 0) {
      lines.push('Recent events (' + data.events.length + '):');
      for (const ev of data.events.slice(-8)) {
        lines.push('  #' + ev.sequence + ' ' + JSON.stringify(ev.kind));
      }
    }
    container.textContent = lines.join('\n') || 'No output recorded yet.';
  } catch (e) {
    container.textContent = 'Failed to load worker: ' + e.message;
  }
}

async function stashAction(id, op) {
  try {
    const res = await fetch('/api/stash/action', {
      method: 'POST',
      headers: authHeaders({ 'Content-Type': 'application/json' }),
      body: JSON.stringify({ id, op }),
    });
    const data = await res.json();
    if (!data.ok && data.error) {
      alert(formatApiError(data.error, 'Stash action failed'));
    }
  } catch (e) {
    alert('Stash action failed: ' + (e && e.message ? e.message : String(e)));
  }
  refresh();
}

function renderQueue(items) {
  const cnt = document.getElementById('queueCount');
  if (cnt) cnt.textContent = String(items.length);
  const host = document.getElementById('list');
  if (!host) return;
  host.replaceChildren();
  if (items.length === 0) {
    const empty = document.createElement('div');
    empty.className = 'hint';
    empty.textContent = 'Stash queue is empty.';
    host.appendChild(empty);
    return;
  }
  for (const it of items.slice().reverse().slice(0, 25)) {
    const card = document.createElement('div');
    card.className = 'card';
    const meta = document.createElement('div');
    meta.className = 'card-meta';
    const left = document.createElement('span');
    const modeLabel = String(it.target_mode || '');
    const harnessLabel = it.target_harness ? (' · ' + it.target_harness) : '';
    left.textContent = repoBaseName(it.target_repo) + ' · ' + modeLabel + harnessLabel;
    const right = document.createElement('span');
    right.className = 'state-' + safeClassToken(it.state);
    right.textContent = String(it.state || '');
    meta.appendChild(left);
    meta.appendChild(right);
    card.appendChild(meta);

    const body = document.createElement('div');
    body.className = 'card-body';
    body.textContent = String(it.cleaned_text || it.raw_text || '');
    card.appendChild(body);

    const actions = document.createElement('div');
    actions.className = 'card-actions';
    if (it.state === 'queued') {
      const promoteBtn = document.createElement('button');
      promoteBtn.type = 'button';
      promoteBtn.className = 'secondary mini';
      promoteBtn.textContent = 'Promote';
      promoteBtn.onclick = () => stashAction(it.id, 'promote');
      actions.appendChild(promoteBtn);
    }
    if (it.state === 'paused' || it.state === 'failed') {
      const resumeBtn = document.createElement('button');
      resumeBtn.type = 'button';
      resumeBtn.className = 'primary mini';
      resumeBtn.textContent = 'Resume';
      resumeBtn.onclick = () => stashAction(it.id, 'resume');
      actions.appendChild(resumeBtn);
    }
    if (it.state === 'queued' || it.state === 'paused' || it.state === 'running') {
      const cancelBtn = document.createElement('button');
      cancelBtn.type = 'button';
      cancelBtn.className = 'danger mini';
      cancelBtn.textContent = 'Cancel';
      cancelBtn.onclick = () => stashAction(it.id, 'cancel');
      actions.appendChild(cancelBtn);
    }
    if (it.result_summary || it.pause_reason) {
      const toggleBtn = document.createElement('button');
      toggleBtn.type = 'button';
      toggleBtn.className = 'secondary mini';
      toggleBtn.textContent = expandedItems.has(it.id) ? 'Hide Summary' : 'Summary';
      const detail = document.createElement('div');
      detail.className = 'card-detail' + (expandedItems.has(it.id) ? '' : ' hidden');
      const parts = [];
      if (it.result_summary) parts.push('Result: ' + it.result_summary);
      if (it.pause_reason) parts.push('Reason: ' + it.pause_reason);
      detail.textContent = parts.join('\n');
      toggleBtn.onclick = () => {
        if (expandedItems.has(it.id)) {
          expandedItems.delete(it.id);
          setHidden(detail, true);
          toggleBtn.textContent = 'Summary';
        } else {
          expandedItems.add(it.id);
          setHidden(detail, false);
          toggleBtn.textContent = 'Hide Summary';
        }
      };
      actions.appendChild(toggleBtn);
      card.appendChild(actions);
      card.appendChild(detail);
    } else {
      card.appendChild(actions);
    }
    host.appendChild(card);
  }
}

function renderSessionsList(sessions) {
  const host = document.getElementById('sessionsList');
  host.replaceChildren();
  if (!sessions || sessions.length === 0) {
    const empty = document.createElement('div');
    empty.className = 'hint';
    empty.textContent = latestState && !latestState.trusted
      ? 'Trust this repo on desktop (`morpheus trust`) to browse sessions.'
      : 'No sessions found for this repository.';
    host.appendChild(empty);
    return;
  }
  for (const s of sessions) {
    const card = document.createElement('div');
    card.className = 'card';
    card.style.cursor = 'pointer';
    const meta = document.createElement('div');
    meta.className = 'card-meta';
    const left = document.createElement('span');
    left.textContent = String(s.full_label || s.id || '');
    const right = document.createElement('span');
    const marks = s.verified_marks > 0 ? (' · ' + s.verified_marks + ' marks') : '';
    right.textContent = String(s.turns || 0) + ' turns' + marks;
    meta.appendChild(left);
    meta.appendChild(right);
    const title = document.createElement('div');
    title.className = 'card-body';
    title.textContent = String(s.title || s.opening_prompt || '(untitled)');
    card.appendChild(meta);
    card.appendChild(title);
    card.onclick = () => openSession(s.id, s.title || s.full_label || s.id);
    host.appendChild(card);
  }
}

async function loadSessions() {
  const q = new URLSearchParams({ repo: activeRepo() });
  const res = await fetch('/api/sessions?' + q.toString(), { headers: authHeaders() });
  const data = await res.json();
  if (data.ok) {
    renderSessionsList(data.sessions || []);
  } else {
    const host = document.getElementById('sessionsList');
    host.replaceChildren();
    const err = document.createElement('div');
    err.className = 'hint';
    err.textContent = 'Sessions unavailable: ' + formatApiError(data.error, 'error');
    host.appendChild(err);
  }
}

async function openSession(id, label) {
  setHidden(document.getElementById('sessionsListWrap'), true);
  setHidden(document.getElementById('sessionDetailWrap'), false);
  document.getElementById('sessionDetailTitle').textContent = String(label || id);
  const host = document.getElementById('sessionTurns');
  host.replaceChildren();
  const loading = document.createElement('div');
  loading.className = 'hint';
  loading.textContent = 'Loading turns...';
  host.appendChild(loading);

  try {
    const q = new URLSearchParams({ repo: activeRepo(), id, from: '1', to: '40' });
    const res = await fetch('/api/session?' + q.toString(), { headers: authHeaders() });
    const data = await res.json();
    host.replaceChildren();
    if (!data.ok || !data.session) {
      const err = document.createElement('div');
      err.className = 'hint';
      err.textContent = 'Error: ' + formatApiError(data.error, 'unable to read session');
      host.appendChild(err);
      return;
    }
    const exchanges = data.session.exchanges || [];
    if (exchanges.length === 0) {
      const empty = document.createElement('div');
      empty.className = 'hint';
      empty.textContent = 'No turns recorded in this session.';
      host.appendChild(empty);
      return;
    }
    for (const ex of exchanges) {
      const card = document.createElement('div');
      card.className = 'card';
      const box = document.createElement('div');
      box.className = 'turn-box';
      const hdr = document.createElement('div');
      hdr.className = 'turn-role';
      hdr.textContent = 'Turn ' + ex.turn_index + (ex.has_error ? ' [err]' : '');
      box.appendChild(hdr);
      if (ex.user_text) {
        const u = document.createElement('div');
        u.className = 'turn-user';
        u.textContent = 'User: ' + ex.user_text;
        box.appendChild(u);
      }
      if (ex.tools_summary) {
        const t = document.createElement('div');
        t.className = 'turn-tools';
        t.textContent = 'Tools: ' + ex.tools_summary;
        box.appendChild(t);
      }
      if (ex.assistant_text) {
        const a = document.createElement('div');
        a.className = 'turn-assistant';
        a.textContent = ex.assistant_text;
        box.appendChild(a);
      }
      card.appendChild(box);
      host.appendChild(card);
    }
  } catch (e) {
    host.replaceChildren();
    const err = document.createElement('div');
    err.className = 'hint';
    err.textContent = 'Failed to load turns: ' + e.message;
    host.appendChild(err);
  }
}

async function loadDiff() {
  const view = document.getElementById('diffView');
  const summary = document.getElementById('diffSummary');
  view.replaceChildren();
  const loading = document.createElement('div');
  loading.className = 'diff-line diff-ctx';
  loading.textContent = 'Loading git diff...';
  view.appendChild(loading);

  try {
    const q = new URLSearchParams({ repo: activeRepo() });
    const res = await fetch('/api/diff?' + q.toString(), { headers: authHeaders() });
    const data = await res.json();
    view.replaceChildren();
    if (!data.ok) {
      summary.textContent = 'Diff unavailable: ' + (data.error || 'forbidden');
      const line = document.createElement('div');
      line.className = 'diff-line diff-del';
      line.textContent = formatApiError(data.error, 'error');
      view.appendChild(line);
      return;
    }
    const br = data.branch ? ('branch ' + data.branch) : 'working tree';
    const dirty = data.dirty && data.dirty.badge ? (' · ' + data.dirty.badge) : ' · clean';
    summary.textContent = br + dirty + (data.truncated ? ' (capped 64 KiB)' : '');
    if (data.empty || !data.diff) {
      const line = document.createElement('div');
      line.className = 'diff-line diff-ctx';
      line.textContent = data.note || 'Working tree is clean.';
      view.appendChild(line);
      return;
    }
    for (const raw of String(data.diff).split('\n')) {
      const div = document.createElement('div');
      let cls = 'diff-ctx';
      if (raw.startsWith('+++') || raw.startsWith('---') || raw.startsWith('diff --git')) cls = 'diff-hdr';
      else if (raw.startsWith('@@')) cls = 'diff-hunk';
      else if (raw.startsWith('+')) cls = 'diff-add';
      else if (raw.startsWith('-')) cls = 'diff-del';
      div.className = 'diff-line ' + cls;
      div.textContent = raw;
      view.appendChild(div);
    }
  } catch (e) {
    view.replaceChildren();
    const line = document.createElement('div');
    line.className = 'diff-line diff-del';
    line.textContent = 'Diff error: ' + e.message;
    view.appendChild(line);
  }
}

async function refresh() {
  try {
    const q = activeRepo() ? ('?' + new URLSearchParams({ repo: activeRepo() }).toString()) : '';
    const res = await fetch('/api/state' + q, { headers: authHeaders() });
    const data = await res.json();
    renderState(data);
    if (activeTab === 'diff') loadDiff();
  } catch {
    setSseState('err');
  }
}

function connectSse() {
  if (sseTimer) { clearTimeout(sseTimer); sseTimer = null; }
  if (sse) { try { sse.close(); } catch {} sse = null; }
  if (!token || typeof EventSource !== 'function') { return; }

  const q = new URLSearchParams({ token });
  const r = activeRepo();
  if (r) q.set('repo', r);
  setSseState('connecting');

  sse = new EventSource('/api/events?' + q.toString());
  sse.addEventListener('state', (ev) => {
    setSseState('live');
    sseRetryMs = 1500;
    try { renderState(JSON.parse(ev.data)); } catch {}
  });
  sse.onopen = () => { setSseState('live'); sseRetryMs = 1500; };
  sse.onerror = () => {
    setSseState('err');
    try { sse.close(); } catch {}
    sse = null;
    const delay = sseRetryMs;
    sseRetryMs = Math.min(10000, Math.floor(sseRetryMs * 1.8));
    sseTimer = setTimeout(connectSse, delay);
  };
}

const TAB_MAP = [
  ['voice', 'tab-voice', 'navVoice'],
  ['live', 'tab-live', 'navLive'],
  ['sessions', 'tab-sessions', 'navSessions'],
  ['diff', 'tab-diff', 'navDiff'],
];

function switchTab(name) {
  activeTab = name;
  for (const [tabName, panelId, btnId] of TAB_MAP) {
    const p = document.getElementById(panelId);
    if (p) p.className = 'panel' + (tabName === name ? ' active' : '');
    const b = document.getElementById(btnId);
    if (b) b.className = tabName === name ? 'active' : '';
  }
  if (name === 'diff') loadDiff();
  if (name === 'sessions') loadSessions();
}

for (const [tabName, , btnId] of TAB_MAP) {
  const btn = document.getElementById(btnId);
  if (btn) btn.onclick = () => switchTab(tabName);
}

const newWtEl = document.getElementById('newWt');
if (newWtEl) {
  newWtEl.onchange = (e) => {
    setHidden(document.getElementById('wtName'), !(e && e.target && e.target.checked));
  };
}

const repoEl = document.getElementById('repo');
if (repoEl) {
  repoEl.onchange = () => {
    connectSse();
    refresh();
    if (activeTab === 'sessions') loadSessions();
    if (activeTab === 'diff') loadDiff();
  };
}

const stashBtnEl = document.getElementById('stashBtn');
if (stashBtnEl) {
  stashBtnEl.onclick = async () => {
    const promptEl = document.getElementById('prompt');
    const text = promptEl ? promptEl.value.trim() : '';
    if (!text) return;
    const newWt = !!(newWtEl && newWtEl.checked);
    const harnessEl = document.getElementById('harness');
    const wtNameEl = document.getElementById('wtName');
    const spawnEl = document.getElementById('spawn');
    const res = await fetch('/api/stash', {
      method: 'POST',
      headers: authHeaders({ 'Content-Type': 'application/json' }),
      body: JSON.stringify({
        text,
        repo: activeRepo(),
        harness: (harnessEl && harnessEl.value) || null,
        new_worktree: newWt,
        worktree_name: newWt && wtNameEl ? (wtNameEl.value.trim() || null) : null,
        spawn_headless: !!(spawnEl && spawnEl.checked),
      }),
    });
    const data = await res.json();
    if (data.ok) {
      if (promptEl) promptEl.value = '';
      if (wtNameEl) wtNameEl.value = '';
      document.getElementById('status').textContent = 'Stashed ' + String(data.item.id || '').slice(0, 8);
      refresh();
    } else {
      document.getElementById('status').textContent = 'Stash failed: ' + formatApiError(data.error, 'error');
    }
  };
}

const refreshBtnEl = document.getElementById('refreshBtn');
if (refreshBtnEl) refreshBtnEl.onclick = refresh;
const reloadDiffBtnEl = document.getElementById('reloadDiffBtn');
if (reloadDiffBtnEl) reloadDiffBtnEl.onclick = loadDiff;
const reloadSessionsBtnEl = document.getElementById('reloadSessionsBtn');
if (reloadSessionsBtnEl) reloadSessionsBtnEl.onclick = loadSessions;
const sessionsBackBtnEl = document.getElementById('sessionsBackBtn');
if (sessionsBackBtnEl) {
  sessionsBackBtnEl.onclick = () => {
    setHidden(document.getElementById('sessionDetailWrap'), true);
    setHidden(document.getElementById('sessionsListWrap'), false);
  };
}

refresh().then(connectSse);
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use super::*;

    fn http_round_trip_with_options(
        req: &[u8],
        expected_token: &str,
        default_repo: &Path,
        home_override: Option<&Path>,
        stash_db_override: Option<&Path>,
        trust_check: impl Fn(&Path) -> bool + Send + 'static,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let addr = listener.local_addr().expect("local addr");
        let tok = expected_token.to_string();
        let repo = default_repo.to_path_buf();
        let home = home_override.map(Path::to_path_buf);
        let stash_db = stash_db_override.map(Path::to_path_buf);
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let active_sse = Arc::new(AtomicUsize::new(0));
            handle_connection_with_options(
                stream,
                &tok,
                &repo,
                None,
                active_sse,
                home.as_deref(),
                stash_db.as_deref(),
                &trust_check,
            )
            .expect("handle_connection");
        });
        let mut client = TcpStream::connect(addr).expect("connect");
        client
            .set_read_timeout(Some(Duration::from_secs(30)))
            .expect("set timeout");
        client.write_all(req).expect("write req");
        client.flush().expect("flush");
        let mut resp = String::new();
        client.read_to_string(&mut resp).expect("read resp");
        server.join().expect("server join");
        resp
    }

    fn http_round_trip(req: &[u8], expected_token: &str, default_repo: &Path) -> String {
        http_round_trip_with_options(
            req,
            expected_token,
            default_repo,
            None,
            None,
            is_workspace_trusted,
        )
    }

    #[test]
    fn inv_remote_xss_pwa_never_uses_inner_html() {
        assert!(
            !MOBILE_PWA_HTML.contains("innerHTML"),
            "MOBILE_PWA_HTML must not use innerHTML to render untrusted stash/repo fields"
        );
        assert!(
            MOBILE_PWA_HTML.contains("textContent"),
            "MOBILE_PWA_HTML must render untrusted fields via DOM textContent"
        );
    }

    #[test]
    fn inv_remote_dos_pre_auth_large_content_length_returns_401_immediately() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let addr = listener.local_addr().expect("local addr");
        let repo = std::env::temp_dir();

        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            handle_connection(stream, "super-secret-token", &repo).expect("handle_connection");
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set timeout");
        // Claim 10 MiB body with zero body bytes and NO Authorization header.
        client
            .write_all(
                b"POST /api/voice HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 10485760\r\n\r\n",
            )
            .expect("write headers");
        client.flush().expect("flush");

        let mut resp = String::new();
        client
            .read_to_string(&mut resp)
            .expect("read immediate 401");
        assert!(
            resp.starts_with("HTTP/1.1 401 Unauthorized"),
            "expected immediate 401 without waiting for body, got: {resp}"
        );
        server.join().expect("server thread join");
    }

    #[test]
    fn inv_remote_dos_connection_slot_guard_enforces_cap_and_releases_on_drop() {
        let active = Arc::new(AtomicUsize::new(0));
        let g1 = ConnSlotGuard::try_acquire(&active, 2).expect("slot 1");
        let g2 = ConnSlotGuard::try_acquire(&active, 2).expect("slot 2");
        assert!(
            ConnSlotGuard::try_acquire(&active, 2).is_none(),
            "third concurrent connection must be rejected at cap=2"
        );
        assert_eq!(active.load(Ordering::Acquire), 2);
        drop(g1);
        assert_eq!(active.load(Ordering::Acquire), 1);
        let g3 = ConnSlotGuard::try_acquire(&active, 2).expect("slot freed after drop");
        drop(g2);
        drop(g3);
        assert_eq!(active.load(Ordering::Acquire), 0);
    }

    #[test]
    fn inv_voice_trust_8_untrusted_x_morpheus_repo_falls_back_to_default() {
        let base =
            std::env::temp_dir().join(format!("morpheus-remote-trust-8-{}", std::process::id()));
        let default_repo = base.join("default-repo");
        let untrusted_repo = base.join("untrusted-repo");
        let _ = std::fs::create_dir_all(&default_repo);
        let _ = std::fs::create_dir_all(&untrusted_repo);

        let headers = vec![(
            "x-morpheus-repo".to_string(),
            untrusted_repo.display().to_string(),
        )];
        let resolved = resolve_trusted_voice_repo_with(&headers, &default_repo, |_| false);
        assert_eq!(
            resolved, default_repo,
            "untrusted X-Morpheus-Repo must fall back to default_repo"
        );

        let trusted_resolved =
            resolve_trusted_voice_repo_with(&headers, &default_repo, |p| p == untrusted_repo);
        assert_eq!(trusted_resolved, untrusted_repo);

        let same_headers = vec![(
            "x-morpheus-repo".to_string(),
            default_repo.display().to_string(),
        )];
        let resolved_same =
            resolve_trusted_voice_repo_with(&same_headers, &default_repo, |_| false);
        assert_eq!(resolved_same, default_repo);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn inv_herdr_strip_complete_headless_stash_command_strips_herdr_env() {
        let item = StashItem {
            id: "stash-test-1".into(),
            sort_order: 1,
            created_at_ms: 0,
            source: StashSource::Phone,
            target_repo: PathBuf::from("/tmp/repo"),
            target_mode: StashTargetMode::CurrentSession,
            target_worktree: None,
            target_harness: Some("agy".into()),
            spawn_headless: true,
            raw_text: "fix bug".into(),
            cleaned_text: "fix bug".into(),
            actions: vec![],
            state: morpheus_runtime::StashState::Queued,
            claimed_by_pid: None,
            claimed_at_ms: None,
            pause_reason: None,
            completed_at_ms: None,
            result_summary: None,
        };
        let cmd = build_headless_stash_command(
            Path::new("/usr/bin/morpheus"),
            Path::new("/tmp/repo"),
            &item,
        );
        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|s| s.to_string_lossy().into_owned()),
                )
            })
            .collect();
        for key in [
            "HERDR_ENV",
            "HERDR_PANE_ID",
            "HERDR_SOCKET_PATH",
            "HERDR_TAB_ID",
            "HERDR_WORKSPACE_ID",
            "HERDR_SESSION_NAME",
            "HERDR_BIN_PATH",
            "HERDR_STARTUP_CWD",
        ] {
            assert_eq!(
                envs.get(key),
                Some(&None),
                "headless stash command must strip {key}"
            );
        }
    }

    #[test]
    fn configure_headless_stash_command_propagates_sandbox_and_parses_in_cli() {
        use clap::Parser;

        let make_item = |text: &str| StashItem {
            id: "stash-sandbox-1".into(),
            sort_order: 1,
            created_at_ms: 0,
            source: StashSource::Phone,
            target_repo: PathBuf::from("/tmp/repo"),
            target_mode: StashTargetMode::CurrentSession,
            target_worktree: None,
            target_harness: Some("morpheus".into()),
            spawn_headless: true,
            raw_text: text.into(),
            cleaned_text: text.into(),
            actions: vec![],
            state: morpheus_runtime::StashState::Queued,
            claimed_by_pid: None,
            claimed_at_ms: None,
            pause_reason: None,
            completed_at_ms: None,
            result_summary: None,
        };

        let item = make_item("--leading-dash-prompt fix bug");

        for (mode, expected_arg) in [
            (
                morpheus_runtime::SandboxMode::Strict,
                Some(crate::cli::SandboxArg::Strict),
            ),
            (
                morpheus_runtime::SandboxMode::Auto,
                Some(crate::cli::SandboxArg::Auto),
            ),
            (morpheus_runtime::SandboxMode::Off, None),
        ] {
            let cmd = build_headless_stash_command_with_sandbox(
                Path::new("/usr/bin/morpheus"),
                Path::new("/tmp/repo"),
                &item,
                mode,
            );
            let argv: Vec<String> = std::iter::once("morpheus".to_string())
                .chain(cmd.get_args().map(|a| a.to_string_lossy().into_owned()))
                .collect();

            if mode.is_enabled() {
                let pos = argv
                    .iter()
                    .position(|a| a == "--sandbox")
                    .expect("expected --sandbox flag in headless stash argv");
                assert_eq!(argv.get(pos + 1).map(String::as_str), Some(mode.as_str()));
                let env_val = cmd
                    .get_envs()
                    .find(|(k, _)| *k == "MORPHEUS_SANDBOX")
                    .and_then(|(_, v)| v)
                    .map(|v| v.to_string_lossy().into_owned());
                assert_eq!(env_val.as_deref(), Some(mode.as_str()));
            } else {
                assert!(
                    !argv.iter().any(|a| a == "--sandbox"),
                    "SandboxMode::Off should not emit --sandbox: {argv:?}"
                );
            }

            let parsed = crate::cli::Cli::try_parse_from(&argv)
                .unwrap_or_else(|e| panic!("CLI must parse generated stash argv {argv:?}: {e}"));
            assert_eq!(parsed.sandbox, expected_arg);
        }
    }

    #[test]
    fn remote_url_resolution_never_advertises_zero_bind_and_handles_all_modes() {
        let lan = Some(Ipv4Addr::new(192, 168, 1, 42));
        let ts = Some(Ipv4Addr::new(100, 77, 12, 5));

        // --bind 0.0.0.0:7742 must advertise real Tailscale & LAN URLs, never 0.0.0.0
        let wild = resolve_remote_endpoints(
            "0.0.0.0:7742",
            None,
            false,
            false,
            false,
            "tok1",
            lan,
            ts,
            None,
        )
        .expect("wildcard");
        assert_eq!(wild.bind, "0.0.0.0:7742");
        assert!(!wild.url.contains("0.0.0.0"));
        assert!(wild.urls.iter().all(|u| !u.contains("0.0.0.0")));
        assert_eq!(
            wild.tailscale_url.as_deref(),
            Some("http://100.77.12.5:7742/?token=tok1")
        );
        assert_eq!(
            wild.lan_url.as_deref(),
            Some("http://192.168.1.42:7742/?token=tok1")
        );
        assert_eq!(wild.qr_url.as_deref(), wild.tailscale_url.as_deref());

        // --lan with --port 8888 (even when Tailscale is active, --lan prioritizes lan_url first)
        let lan_ep = resolve_remote_endpoints(
            "127.0.0.1:7742",
            Some(8888),
            true,
            false,
            false,
            "tok2",
            lan,
            ts,
            None,
        )
        .expect("lan");
        assert_eq!(lan_ep.bind, "0.0.0.0:8888");
        assert_eq!(lan_ep.url, "http://192.168.1.42:8888/?token=tok2");
        assert_eq!(
            lan_ep.urls.first().map(String::as_str),
            Some("http://192.168.1.42:8888/?token=tok2")
        );
        assert_eq!(
            lan_ep.qr_url.as_deref(),
            Some("http://192.168.1.42:8888/?token=tok2")
        );
        assert_eq!(
            lan_ep.tailscale_url.as_deref(),
            Some("http://100.77.12.5:8888/?token=tok2")
        );
        assert!(!lan_ep.is_loopback_only);

        // --tailscale binds directly to Tailscale IP
        let ts_ep = resolve_remote_endpoints(
            "127.0.0.1:7742",
            None,
            false,
            true,
            false,
            "tok3",
            lan,
            ts,
            None,
        )
        .expect("tailscale");
        assert_eq!(ts_ep.bind, "100.77.12.5:7742");
        assert_eq!(ts_ep.url, "http://100.77.12.5:7742/?token=tok3");

        // --tailscale-serve binds 127.0.0.1 and advertises https://<dns>/?token=...
        let serve_ep = resolve_remote_endpoints(
            "127.0.0.1:7742",
            Some(7743),
            false,
            false,
            true,
            "tok4",
            lan,
            ts,
            Some("devbox.tail99.ts.net."),
        )
        .expect("tailscale-serve");
        assert_eq!(serve_ep.bind, "127.0.0.1:7743");
        assert_eq!(
            serve_ep.https_url.as_deref(),
            Some("https://devbox.tail99.ts.net/?token=tok4")
        );
        assert_eq!(serve_ep.url, "https://devbox.tail99.ts.net/?token=tok4");
        assert!(!serve_ep.is_loopback_only);

        // Default loopback-only marks is_loopback_only and suppresses QR
        let lo = resolve_remote_endpoints(
            "127.0.0.1:7742",
            None,
            false,
            false,
            false,
            "tok5",
            lan,
            ts,
            None,
        )
        .expect("loopback");
        assert!(lo.is_loopback_only);
        assert!(lo.qr_url.is_none());
    }

    #[test]
    fn constant_time_auth_and_pre_auth_401_on_new_endpoints() {
        assert!(constant_time_eq(b"secret123", b"secret123"));
        assert!(!constant_time_eq(b"secret123", b"secret124"));
        assert!(!constant_time_eq(b"secret123", b"short"));

        let repo = std::env::temp_dir();
        for req in [
            "GET /api/diff HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "GET /api/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "GET /api/session?id=abc HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "GET /api/agents HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "GET /api/agent?id=abc HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "GET /api/events HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "POST /api/agent/steer HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 9999999\r\n\r\n",
        ] {
            let resp = http_round_trip(req.as_bytes(), "valid-tok", &repo);
            assert!(
                resp.starts_with("HTTP/1.1 401 Unauthorized"),
                "expected 401 for unauthenticated `{req}`, got: {resp}"
            );
        }
    }

    #[test]
    fn public_pwa_manifest_and_icon_svg_are_served_without_auth() {
        let repo = std::env::temp_dir();
        let manifest_resp = http_round_trip(
            b"GET /manifest.webmanifest HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "tok",
            &repo,
        );
        assert!(
            manifest_resp.starts_with("HTTP/1.1 200 OK"),
            "{manifest_resp}"
        );
        assert!(manifest_resp.contains("application/manifest+json"));
        assert!(manifest_resp.contains("Morpheus Remote"));

        let icon_resp = http_round_trip(
            b"GET /icon.svg HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "tok",
            &repo,
        );
        assert!(icon_resp.starts_with("HTTP/1.1 200 OK"), "{icon_resp}");
        assert!(icon_resp.contains("image/svg+xml"));
        assert!(icon_resp.contains("<svg"));
    }

    #[test]
    fn untrusted_repo_returns_403_on_diff_sessions_and_agent_steer() {
        let base = std::env::temp_dir().join(format!(
            "morpheus-remote-untrusted-403-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&base);
        let encoded_repo = base.display().to_string().replace('/', "%2F");

        for req in [
            format!(
                "GET /api/diff?repo={encoded_repo} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok\r\n\r\n"
            ),
            format!(
                "GET /api/sessions?repo={encoded_repo} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok\r\n\r\n"
            ),
            format!(
                "GET /api/agents?repo={encoded_repo} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok\r\n\r\n"
            ),
        ] {
            let resp = http_round_trip(req.as_bytes(), "tok", &base);
            assert!(
                resp.starts_with("HTTP/1.1 403 Forbidden"),
                "expected 403 for untrusted repo on `{req}`, got: {resp}"
            );
            assert!(resp.contains("untrusted_workspace"), "{resp}");
        }

        let steer_body = json!({
            "repo": base,
            "id": "agent-1",
            "instruction": "do something"
        })
        .to_string();
        let steer_req = format!(
            "POST /api/agent/steer HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok\r\nContent-Length: {}\r\n\r\n{}",
            steer_body.len(),
            steer_body
        );
        let steer_resp = http_round_trip(steer_req.as_bytes(), "tok", &base);
        assert!(
            steer_resp.starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 on untrusted /api/agent/steer, got: {steer_resp}"
        );

        // Path traversal must also be rejected
        assert!(resolve_strict_trusted_repo_with(Some("/tmp/../etc"), &base, |_| true).is_err());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sse_emits_initial_state_frame_and_enforces_sse_slot_cap() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let addr = listener.local_addr().expect("local addr");
        let repo = std::env::temp_dir();

        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            handle_sse_events_with_options(
                stream,
                "",
                &repo,
                Some(&repo),
                None,
                &|_| false,
                Duration::from_millis(10),
                Some(1),
            )
            .expect("sse");
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        client
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("timeout");
        let mut resp = String::new();
        client.read_to_string(&mut resp).expect("read sse");
        server.join().expect("join");

        assert!(
            resp.starts_with("HTTP/1.1 200 OK"),
            "expected 200 SSE response, got: {resp}"
        );
        assert!(resp.contains("text/event-stream"), "{resp}");
        assert!(resp.contains("event: state\ndata: {"), "{resp}");

        // Verify SSE slot cap returns 503 when MAX_CONCURRENT_SSE slots are occupied
        let active_sse = Arc::new(AtomicUsize::new(MAX_CONCURRENT_SSE));
        let listener2 = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let addr2 = listener2.local_addr().expect("local addr");
        let repo2 = std::env::temp_dir();
        let active_sse_clone = Arc::clone(&active_sse);
        let server2 = thread::spawn(move || {
            let (stream, _) = listener2.accept().expect("accept");
            handle_connection_with_guards(stream, "tok", &repo2, None, active_sse_clone)
                .expect("handle");
        });
        let mut client2 = TcpStream::connect(addr2).expect("connect");
        client2
            .write_all(b"GET /api/events?token=tok HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .expect("write");
        let mut resp2 = String::new();
        client2.read_to_string(&mut resp2).expect("read 503");
        server2.join().expect("join");
        assert!(
            resp2.starts_with("HTTP/1.1 503 Service Unavailable"),
            "expected 503 when SSE slots full, got: {resp2}"
        );
    }

    #[test]
    fn state_and_stash_round_trip_and_query_percent_decode() {
        assert_eq!(
            query_param("repo=%2Fhome%2Fuser%2Fmy+repo&id=sess%3A1", "repo").as_deref(),
            Some("/home/user/my repo")
        );
        assert_eq!(
            query_param("repo=%2Fhome%2Fuser%2Fmy+repo&id=sess%3A1", "id").as_deref(),
            Some("sess:1")
        );

        let repo = std::env::temp_dir();
        let state_resp = http_round_trip(
            b"GET /api/state HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok\r\n\r\n",
            "tok",
            &repo,
        );
        assert!(state_resp.starts_with("HTTP/1.1 200 OK"), "{state_resp}");
        let body = state_resp
            .split_once("\r\n\r\n")
            .map(|(_, b)| b)
            .expect("http body");
        let parsed: Value = serde_json::from_str(body).expect("valid state json");
        assert_eq!(parsed["ok"], json!(true));
        assert!(parsed.get("default_repo").is_some());
        assert!(parsed.get("repos").is_some());
        assert!(parsed.get("items").is_some());
        assert!(parsed.get("trusted").is_some());
        assert!(parsed.get("agents").is_some());
        assert!(parsed.get("sessions").is_some());
    }

    #[test]
    fn trusted_repo_diff_sessions_and_stash_action_round_trip() {
        let base =
            std::env::temp_dir().join(format!("morpheus-remote-roundtrip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("create temp repo");
        let stash_db = base.join("stash.sqlite");

        // Initialize a tiny git repo with one committed file and one working-tree edit
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&base)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "test@morpheus.local"]);
        git(&["config", "user.name", "Morpheus Test"]);
        std::fs::write(base.join("hello.txt"), "line1\n").expect("write");
        git(&["add", "hello.txt"]);
        git(&["commit", "-q", "-m", "init"]);
        std::fs::write(base.join("hello.txt"), "line1\nline2\n").expect("modify");

        let canon = std::fs::canonicalize(&base).expect("canon");
        let encoded_repo = canon.display().to_string().replace('/', "%2F");

        // Hermetic trust predicate: NEVER mutates ~/.config/morpheus/trusted-workspaces.toml
        let make_trust = || {
            let trusted = canon.clone();
            move |p: &Path| p == trusted
        };

        // 1. /api/diff returns working-tree diff + branch + dirty summary
        let diff_req = format!(
            "GET /api/diff?repo={encoded_repo} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok\r\n\r\n"
        );
        let diff_resp = http_round_trip_with_options(
            diff_req.as_bytes(),
            "tok",
            &canon,
            Some(&canon),
            Some(&stash_db),
            make_trust(),
        );
        assert!(diff_resp.starts_with("HTTP/1.1 200 OK"), "{diff_resp}");
        let diff_body: Value =
            serde_json::from_str(diff_resp.split_once("\r\n\r\n").unwrap().1).expect("diff json");
        assert_eq!(diff_body["ok"], json!(true));
        assert_eq!(diff_body["empty"], json!(false));
        assert!(
            diff_body["diff"].as_str().unwrap_or("").contains("+line2"),
            "expected diff to include +line2, got: {diff_body}"
        );

        // 2. /api/sessions returns 200 OK with sessions array (hermetic home_override)
        let sess_req = format!(
            "GET /api/sessions?repo={encoded_repo} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok\r\n\r\n"
        );
        let sess_resp = http_round_trip_with_options(
            sess_req.as_bytes(),
            "tok",
            &canon,
            Some(&canon),
            Some(&stash_db),
            make_trust(),
        );
        assert!(sess_resp.starts_with("HTTP/1.1 200 OK"), "{sess_resp}");
        let sess_body: Value =
            serde_json::from_str(sess_resp.split_once("\r\n\r\n").unwrap().1).expect("sess json");
        assert_eq!(sess_body["ok"], json!(true));
        assert!(sess_body["sessions"].is_array());

        // 3. /api/agents returns 200 OK with agents array
        let ag_req = format!(
            "GET /api/agents?repo={encoded_repo} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok\r\n\r\n"
        );
        let ag_resp = http_round_trip_with_options(
            ag_req.as_bytes(),
            "tok",
            &canon,
            Some(&canon),
            Some(&stash_db),
            make_trust(),
        );
        assert!(ag_resp.starts_with("HTTP/1.1 200 OK"), "{ag_resp}");
        let ag_body: Value =
            serde_json::from_str(ag_resp.split_once("\r\n\r\n").unwrap().1).expect("ag json");
        assert_eq!(ag_body["ok"], json!(true));
        assert!(ag_body["agents"].is_array());

        // 4. /api/stash enqueue + /api/stash/action promote + cancel on trusted repo
        let stash_payload = json!({
            "repo": canon,
            "text": "fix hello.txt",
        })
        .to_string();
        let stash_req = format!(
            "POST /api/stash HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok\r\nContent-Length: {}\r\n\r\n{}",
            stash_payload.len(),
            stash_payload
        );
        let stash_resp = http_round_trip_with_options(
            stash_req.as_bytes(),
            "tok",
            &canon,
            Some(&canon),
            Some(&stash_db),
            make_trust(),
        );
        assert!(stash_resp.starts_with("HTTP/1.1 200 OK"), "{stash_resp}");
        let stash_body: Value =
            serde_json::from_str(stash_resp.split_once("\r\n\r\n").unwrap().1).expect("stash json");
        assert_eq!(stash_body["ok"], json!(true));
        let item_id = stash_body["item"]["id"]
            .as_str()
            .expect("item id")
            .to_string();

        let promote_payload = json!({ "id": item_id, "op": "promote" }).to_string();
        let promote_req = format!(
            "POST /api/stash/action HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok\r\nContent-Length: {}\r\n\r\n{}",
            promote_payload.len(),
            promote_payload
        );
        let promote_resp = http_round_trip_with_options(
            promote_req.as_bytes(),
            "tok",
            &canon,
            Some(&canon),
            Some(&stash_db),
            make_trust(),
        );
        assert!(
            promote_resp.starts_with("HTTP/1.1 200 OK"),
            "{promote_resp}"
        );
        assert!(promote_resp.contains(r#""ok":true"#), "{promote_resp}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn post_stash_rejects_untrusted_traversal_and_missing_repo() {
        let base = std::env::temp_dir().join(format!(
            "morpheus-remote-stash-trust-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("create temp dir");
        let stash_db = base.join("stash.sqlite");
        let missing = base.join("does-not-exist");

        let post_stash = |repo_val: &str| {
            let body = json!({ "repo": repo_val, "text": "check status" }).to_string();
            let req = format!(
                "POST /api/stash HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            http_round_trip_with_options(
                req.as_bytes(),
                "tok",
                &base,
                Some(&base),
                Some(&stash_db),
                |_| false,
            )
        };

        // 1. Untrusted existing directory -> 403 Forbidden (untrusted_workspace)
        let untrusted_resp = post_stash(&base.display().to_string());
        assert!(
            untrusted_resp.starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 on untrusted /api/stash, got: {untrusted_resp}"
        );
        assert!(
            untrusted_resp.contains("untrusted_workspace"),
            "{untrusted_resp}"
        );

        // 2. Path traversal (..) -> 403 Forbidden (untrusted_workspace)
        let trav_resp = post_stash("/tmp/../etc");
        assert!(
            trav_resp.starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 on traversal /api/stash, got: {trav_resp}"
        );
        assert!(trav_resp.contains("untrusted_workspace"), "{trav_resp}");

        // 3. NUL byte in repo -> 403 Forbidden (untrusted_workspace)
        let nul_resp = post_stash("/tmp/bad\0repo");
        assert!(
            nul_resp.starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 on NUL /api/stash, got: {nul_resp}"
        );
        assert!(nul_resp.contains("untrusted_workspace"), "{nul_resp}");

        // 4. Missing directory -> 404 Not Found (repo_not_found)
        let missing_resp = post_stash(&missing.display().to_string());
        assert!(
            missing_resp.starts_with("HTTP/1.1 404 Not Found"),
            "expected 404 on missing repo /api/stash, got: {missing_resp}"
        );
        assert!(missing_resp.contains("repo_not_found"), "{missing_resp}");

        // Ensure nothing was enqueued into the isolated stash DB
        assert!(
            !stash_db.exists(),
            "rejected /api/stash calls must not create or write the stash DB"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pre_auth_unbounded_header_line_without_newline_is_capped_and_closed() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral");
        let addr = listener.local_addr().expect("local addr");
        let repo = std::env::temp_dir();

        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            handle_connection(stream, "super-secret", &repo).expect("handle_connection");
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set read timeout");
        client
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("set write timeout");

        // Stream 64 KiB of 'A' with NO newline and NO auth header (4x MAX_HTTP_HEADER_BYTES).
        // Server must cap the line read at MAX_HTTP_HEADER_BYTES + 1 and close immediately.
        let payload = vec![b'A'; MAX_HTTP_HEADER_BYTES * 4];
        let _ = client.write_all(&payload);
        let _ = client.flush();

        let mut resp = Vec::new();
        let _ = client.read_to_end(&mut resp);
        server.join().expect("server thread must exit cleanly");
        assert!(
            resp.is_empty(),
            "oversized pre-auth header line must close without allocating or responding 200"
        );
    }

    #[test]
    fn state_and_events_reject_repo_traversal_and_nul_with_400() {
        let repo = std::env::temp_dir();
        for req in [
            "GET /api/state?repo=%2Ftmp%2F..%2Fetc HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok\r\n\r\n",
            "GET /api/state?repo=%2Ftmp%2Fbad%00repo HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok\r\n\r\n",
            "GET /api/events?token=tok&repo=%2Ftmp%2F..%2Fetc HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            "GET /api/events?token=tok&repo=%2Ftmp%2Fbad%00repo HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        ] {
            let resp = http_round_trip(req.as_bytes(), "tok", &repo);
            assert!(
                resp.starts_with("HTTP/1.1 400 Bad Request"),
                "expected 400 Bad Request for `{req}`, got: {resp}"
            );
            assert!(resp.contains("invalid_repo_path"), "{resp}");
        }
    }

    #[test]
    fn stash_action_validates_id_checks_404_and_enforces_trust_on_resume_and_promote() {
        let base = std::env::temp_dir().join(format!(
            "morpheus-remote-stash-action-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("create temp dir");
        let stash_db = base.join("stash.sqlite");

        // Enqueue an item directly into the isolated stash DB and pause it
        let store = StashStore::open(&stash_db).expect("open stash db");
        let item = store
            .enqueue(StashDraft {
                source: StashSource::Phone,
                target_repo: base.clone(),
                target_mode: StashTargetMode::CurrentSession,
                target_worktree: None,
                target_harness: None,
                spawn_headless: false,
                raw_text: "run tests".into(),
                cleaned_text: "run tests".into(),
                actions: vec![],
            })
            .expect("enqueue");
        store.pause(&item.id, "paused for test").expect("pause");
        drop(store);

        let send_action = |id: &str, op: &str, trusted: bool| {
            let body = json!({ "id": id, "op": op }).to_string();
            let req = format!(
                "POST /api/stash/action HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            http_round_trip_with_options(
                req.as_bytes(),
                "tok",
                &base,
                Some(&base),
                Some(&stash_db),
                move |_| trusted,
            )
        };

        // 1. Empty or unsafe id -> 400 Bad Request
        let empty_resp = send_action("", "cancel", true);
        assert!(
            empty_resp.starts_with("HTTP/1.1 400 Bad Request"),
            "{empty_resp}"
        );
        let unsafe_resp = send_action("../evil", "cancel", true);
        assert!(
            unsafe_resp.starts_with("HTTP/1.1 400 Bad Request"),
            "{unsafe_resp}"
        );

        // 2. Non-existent id -> 404 Not Found
        let missing_resp = send_action("deadbeef-0000-0000", "resume", true);
        assert!(
            missing_resp.starts_with("HTTP/1.1 404 Not Found"),
            "{missing_resp}"
        );

        // 3. Untrusted item: resume and promote -> 403 Forbidden (untrusted_workspace)
        let resume_403 = send_action(&item.id, "resume", false);
        assert!(
            resume_403.starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 on untrusted resume, got: {resume_403}"
        );
        assert!(resume_403.contains("untrusted_workspace"), "{resume_403}");

        let promote_403 = send_action(&item.id, "promote", false);
        assert!(
            promote_403.starts_with("HTTP/1.1 403 Forbidden"),
            "expected 403 on untrusted promote, got: {promote_403}"
        );
        assert!(promote_403.contains("untrusted_workspace"), "{promote_403}");

        // 4. Untrusted item: cancel is still allowed -> 200 OK
        let cancel_200 = send_action(&item.id, "cancel", false);
        assert!(
            cancel_200.starts_with("HTTP/1.1 200 OK"),
            "expected 200 on untrusted cancel, got: {cancel_200}"
        );
        assert!(cancel_200.contains(r#""ok":true"#), "{cancel_200}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pwa_voice_state_machine_error_helper_and_dom_safety_invariants() {
        assert!(!MOBILE_PWA_HTML.contains("innerHTML"));
        assert!(!MOBILE_PWA_HTML.contains("querySelectorAll"));

        // Voice capture async state-machine guards & iOS Safari post-getUserMedia resume
        assert!(MOBILE_PWA_HTML.contains(
            "let starting = false, releasedWhileStarting = false, canceledWhileStarting = false;"
        ));
        assert!(MOBILE_PWA_HTML.contains("if (canceledWhileStarting)"));
        assert!(MOBILE_PWA_HTML.contains("if (releasedWhileStarting)"));
        assert!(MOBILE_PWA_HTML.contains("addEventListener('pointercancel'"));
        let gum_pos = MOBILE_PWA_HTML
            .find("await navigator.mediaDevices.getUserMedia")
            .expect("getUserMedia call");
        let after_gum = &MOBILE_PWA_HTML[gum_pos..];
        assert!(
            after_gum.contains("audioCtx.state === 'suspended'")
                && after_gum.contains("await audioCtx.resume()"),
            "PWA must re-check audioCtx.state === 'suspended' and await audioCtx.resume() after getUserMedia"
        );

        // Consistent untrusted_workspace error messaging helper across Sessions, Diff, Stash, Steer
        assert!(MOBILE_PWA_HTML.contains("function formatApiError("));
        assert!(MOBILE_PWA_HTML.contains("morpheus trust"));
        assert!(
            MOBILE_PWA_HTML.matches("formatApiError(").count() >= 6,
            "formatApiError must be wired into Sessions, Diff, Stash, and Steer"
        );
    }
}
