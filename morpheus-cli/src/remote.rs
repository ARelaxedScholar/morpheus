//! Opt-in zero-`tokio` HTTP/1.1 + SSE phone bridge and embedded 4D Pentachoron PWA.
//!
//! Zero cost when unused: nothing binds a socket or spawns a thread until the
//! user explicitly runs `morpheus remote`.

use crate::cli::RemoteArgs;
use crate::commands::CliError;
use crate::App;
use morpheus_runtime::{
    create_worktree, is_workspace_trusted, resolve_stt_endpoint, snap_and_parse_intent,
    transcribe_wav, RepoLexicon, StashDraft, StashFilter, StashItem, StashSource, StashStore,
    StashTargetMode,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_HTTP_BODY_BYTES: usize = 12 * 1024 * 1024; // 12 MiB cap (fits ~5 min WAV)
const MAX_HTTP_HEADER_LINES: usize = 64;
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_CONCURRENT_CONNECTIONS: usize = 32;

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
    let listener = TcpListener::bind(&args.bind)
        .map_err(|e| CliError::Message(format!("bind {}: {e}", args.bind)))?;

    let url = format!("http://{}/?token={}", args.bind, token);
    if app.json {
        println!(
            "{}",
            json!({
                "ok": true,
                "bind": args.bind,
                "url": url,
                "token": token.as_str(),
                "drain": args.drain,
                "default_repo": default_repo.as_ref(),
            })
        );
    } else {
        println!("Morpheus Remote Bridge listening on http://{}", args.bind);
        println!("  Open on phone (over Tailscale/WireGuard/SSH tunnel):");
        println!("  {url}");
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
        let _ = thread::Builder::new()
            .name("morpheus-remote-req".into())
            .spawn(move || {
                let _guard = guard;
                let _ = handle_connection(stream, &tok, &repo);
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
    if reader.read_line(&mut first_line)? == 0 {
        return Ok(None);
    }
    if first_line.len() > MAX_HTTP_HEADER_BYTES {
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
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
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
        for pair in query.split('&') {
            if let Some(tok) = pair.strip_prefix("token=") {
                auth_token = Some(tok.to_string());
            }
        }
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

fn resolve_trusted_voice_repo(headers: &[(String, String)], default_repo: &Path) -> PathBuf {
    resolve_trusted_voice_repo_with(headers, default_repo, is_workspace_trusted)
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

fn send_json(stream: &mut TcpStream, status: &str, val: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec());
    send_response(stream, status, "application/json; charset=utf-8", &bytes)
}

fn handle_connection(
    mut stream: TcpStream,
    expected_token: &str,
    default_repo: &Path,
) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let mut reader = BufReader::new(stream.try_clone()?);
    let Some(head) = read_http_headers(&mut reader)? else {
        return Ok(());
    };

    if head.method == "GET" && (head.path == "/" || head.path == "/index.html") {
        return send_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            MOBILE_PWA_HTML.as_bytes(),
        );
    }

    // All /api/* endpoints require bearer token authentication BEFORE
    // allocating or reading any request body (prevents pre-auth memory/slowloris DoS).
    if head.auth_token.as_deref() != Some(expected_token) {
        return send_json(
            &mut stream,
            "401 Unauthorized",
            &json!({ "ok": false, "error": "unauthorized" }),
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
            let store = match StashStore::open_default() {
                Ok(s) => s,
                Err(e) => {
                    return send_json(
                        &mut stream,
                        "500 Internal Server Error",
                        &json!({ "ok": false, "error": e.to_string() }),
                    );
                }
            };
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
            let stt_ready = resolve_stt_endpoint().map(|e| e.label).ok();
            send_json(
                &mut stream,
                "200 OK",
                &json!({
                    "ok": true,
                    "default_repo": default_repo,
                    "repos": repos,
                    "items": items,
                    "stt_backend": stt_ready,
                }),
            )
        }
        ("POST", "/api/voice") => {
            let target_repo = resolve_trusted_voice_repo(&head.headers, default_repo);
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
            let repo = payload
                .get("repo")
                .and_then(|v| v.as_str())
                .map(PathBuf::from)
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| default_repo.to_path_buf());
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

            let store = match StashStore::open_default() {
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
            let payload: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let id = payload.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let op = payload.get("op").and_then(|v| v.as_str()).unwrap_or("");
            let store = match StashStore::open_default() {
                Ok(s) => s,
                Err(e) => {
                    return send_json(
                        &mut stream,
                        "500 Internal Server Error",
                        &json!({ "ok": false, "error": e.to_string() }),
                    );
                }
            };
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

/// Embedded single-file mobile PWA featuring the exact 4D Pentachoron audio-reactive
/// canvas, 16 kHz WAV capture, codebase-aware transcription, and durable stash stacking.
const MOBILE_PWA_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1,user-scalable=no" />
<title>Morpheus Remote</title>
<style>
  :root { color-scheme: dark; }
  * { box-sizing: border-box; -webkit-tap-highlight-color: transparent; }
  body {
    margin: 0; background: #07080d; color: #e6e9f2;
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    display: flex; flex-direction: column; min-height: 100dvh; padding: 14px;
  }
  header { display: flex; justify-content: space-between; align-items: center; font-size: 12px; color: #8c96b0; }
  .pill { background: #121521; border: 1px solid #262c42; border-radius: 999px; padding: 6px 10px; color: #c9d2eb; font-size: 12px; }
  main { flex: 1; display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 12px; }
  canvas { width: min(300px, 78vw); height: min(300px, 78vw); touch-action: none; cursor: pointer; }
  .hint { font-size: 12px; color: #7c86a3; text-align: center; }
  .controls { width: 100%; max-width: 520px; display: flex; flex-direction: column; gap: 8px; }
  .row { display: flex; gap: 8px; flex-wrap: wrap; }
  select, textarea, button {
    font-family: inherit; font-size: 13px; border-radius: 10px;
    border: 1px solid #262c42; background: #10131e; color: #e6e9f2; padding: 10px;
  }
  select { flex: 1; }
  textarea { width: 100%; min-height: 68px; resize: vertical; }
  button.primary { background: #5a6bff; border-color: #7987ff; color: #fff; font-weight: 600; flex: 1; }
  button.secondary { background: #171c2d; flex: 1; }
  .list { width: 100%; max-width: 520px; margin-top: 12px; display: flex; flex-direction: column; gap: 6px; }
  .item { background: #0d1019; border: 1px solid #1e2336; border-radius: 10px; padding: 9px 11px; font-size: 12px; }
  .item .meta { color: #7c86a3; display: flex; justify-content: space-between; margin-bottom: 4px; }
  .state-queued { color: #7aa2f7; } .state-running { color: #e0af68; }
  .state-done { color: #9ece6a; } .state-paused, .state-failed { color: #f7768e; }
</style>
</head>
<body>
<header>
  <span>MORPHEUS · REMOTE</span>
  <span id="sttBadge" class="pill">connecting...</span>
</header>
<main>
  <canvas id="penta" width="420" height="420"></canvas>
  <div id="status" class="hint">Hold the Pentachoron to speak, or type below</div>
  <div class="controls">
    <div class="row">
      <select id="repo"></select>
      <label class="pill"><input id="newWt" type="checkbox" /> new worktree</label>
      <label class="pill"><input id="spawn" type="checkbox" /> spawn now</label>
    </div>
    <textarea id="prompt" placeholder="Spoken or typed intent..."></textarea>
    <div class="row">
      <button id="stashBtn" class="primary">Stash to Queue</button>
      <button id="refreshBtn" class="secondary">Refresh</button>
    </div>
  </div>
  <div id="list" class="list"></div>
</main>
<script>
const params = new URLSearchParams(location.search);
const token = params.get('token') || localStorage.getItem('morpheus_token') || '';
if (params.get('token')) localStorage.setItem('morpheus_token', token);

const S = Math.sqrt(5) / 4;
const VERTS = [
  [S, S, S, -0.25], [S, -S, -S, -0.25], [-S, S, -S, -0.25], [-S, -S, S, -0.25], [0, 0, 0, 1.0]
];
const canvas = document.getElementById('penta');
const ctx = canvas.getContext('2d');
let rms = 0, low = 0, mid = 0, high = 0, recording = false;
let audioCtx, analyser, proc, stream, pcmChunks = [];

function drawPentachoron(ts) {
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
      ctx.strokeStyle = d > 0.22 ? '#b4c6ff' : d > -0.05 ? '#7aa2f7' : '#3b456b';
      ctx.stroke();
    }
  }
  for (const [x, y, d] of pts) {
    ctx.beginPath();
    ctx.arc(x, y, d > 0.1 ? 4.2 : 2.8, 0, Math.PI * 2);
    ctx.fillStyle = recording ? '#c0caf5' : '#7aa2f7';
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
  if (recording) return;
  try {
    stream = await navigator.mediaDevices.getUserMedia({ audio: true });
    audioCtx = new (window.AudioContext || window.webkitAudioContext)();
    const src = audioCtx.createMediaStreamSource(stream);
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
    document.getElementById('status').textContent = 'Listening... release to transcribe';
  } catch (e) {
    document.getElementById('status').textContent = 'Mic error: ' + e.message;
  }
}

async function stopRec() {
  if (!recording) return;
  recording = false;
  const sr = audioCtx ? audioCtx.sampleRate : 48000;
  try { proc.disconnect(); stream.getTracks().forEach(t => t.stop()); audioCtx.close(); } catch {}
  document.getElementById('status').textContent = 'Transcribing with repo lexicon...';
  const wav = encodeWav16k(pcmChunks, sr);
  const repo = document.getElementById('repo').value;
  const res = await fetch('/api/voice', {
    method: 'POST',
    headers: { 'Authorization': 'Bearer ' + token, 'X-Morpheus-Repo': repo, 'Content-Type': 'audio/wav' },
    body: wav,
  });
  const data = await res.json();
  if (data.ok) {
    document.getElementById('prompt').value = data.cleaned_text || data.raw_text || '';
    document.getElementById('status').textContent = data.action_preview || ('Transcribed via ' + data.backend);
  } else {
    document.getElementById('status').textContent = 'STT: ' + (data.error || 'failed');
  }
}

canvas.addEventListener('pointerdown', (e) => { e.preventDefault(); startRec(); });
window.addEventListener('pointerup', () => { if (recording) stopRec(); });

async function refresh() {
  const res = await fetch('/api/state', { headers: { 'Authorization': 'Bearer ' + token } });
  const data = await res.json();
  if (!data.ok) { document.getElementById('sttBadge').textContent = 'auth error'; return; }
  document.getElementById('sttBadge').textContent = data.stt_backend ? ('STT: ' + data.stt_backend) : 'STT: unconfigured';
  const sel = document.getElementById('repo');
  const prev = sel.value;
  sel.replaceChildren();
  for (const r of data.repos) {
    const opt = document.createElement('option'); opt.value = r; opt.textContent = r.split('/').pop() || r;
    sel.appendChild(opt);
  }
  if (prev) sel.value = prev;
  const list = document.getElementById('list');
  list.replaceChildren();
  for (const it of data.items.slice().reverse().slice(0, 15)) {
    const div = document.createElement('div'); div.className = 'item';
    const meta = document.createElement('div'); meta.className = 'meta';
    const left = document.createElement('span');
    const repoLabel = String(it.target_repo || '').split('/').pop() || '';
    left.textContent = repoLabel + ' \u00b7 ' + String(it.target_mode || '');
    const right = document.createElement('span');
    const stateStr = String(it.state || '');
    const safeState = /^[a-z0-9_-]+$/i.test(stateStr) ? stateStr : 'unknown';
    right.className = 'state-' + safeState;
    right.textContent = stateStr;
    meta.appendChild(left);
    meta.appendChild(right);
    const body = document.createElement('div');
    body.textContent = String(it.cleaned_text || '');
    div.appendChild(meta);
    div.appendChild(body);
    list.appendChild(div);
  }
}

document.getElementById('stashBtn').onclick = async () => {
  const text = document.getElementById('prompt').value.trim();
  if (!text) return;
  const res = await fetch('/api/stash', {
    method: 'POST',
    headers: { 'Authorization': 'Bearer ' + token, 'Content-Type': 'application/json' },
    body: JSON.stringify({
      text,
      repo: document.getElementById('repo').value,
      new_worktree: document.getElementById('newWt').checked,
      spawn_headless: document.getElementById('spawn').checked,
    }),
  });
  const data = await res.json();
  if (data.ok) {
    document.getElementById('prompt').value = '';
    document.getElementById('status').textContent = 'Stashed ' + data.item.id.slice(0, 8);
    refresh();
  }
};
document.getElementById('refreshBtn').onclick = refresh;
refresh();
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;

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
}
