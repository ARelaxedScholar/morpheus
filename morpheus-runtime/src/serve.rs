//! Local session host: an append-only turn-event log behind a loopback HTTP
//! server, plus the client the pane uses to attach.
//!
//! This is the first half of the supervisor slice: the session's operational
//! history no longer lives only inside the TUI process. It is deliberately
//! small (std TCP + JSONL, bearer token, loopback by default) rather than a
//! web app or an event-sourced database.
//!
//! Routes:
//! - `GET /health` — unauthenticated readiness (`status`, `version`, `pid`).
//! - `GET /events?after=<seq>&limit=<n>` — authenticated JSONL tail.
//! - `POST /events` — authenticated append; the server assigns `seq`/`ts_ms`.

use crate::error::{Result, RuntimeError};
use crate::hash::sha256_hex;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const EVENTS_FILE: &str = "events.jsonl";
pub const DEFAULT_TOKEN_ENV: &str = "MORPHEUS_SERVE_TOKEN";
const MAX_BODY_BYTES: usize = 256 * 1024;
const MAX_EVENTS_LIMIT: usize = 500;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// A local token holder can already run the CLI, but capping concurrent turns
/// keeps a runaway script from forking without bound.
const MAX_ACTIVE_TURNS: usize = 4;
const TURN_OUTPUT_CAP: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct ServeConfig {
    pub host: String,
    pub port: u16,
    pub token: String,
    pub workspace: PathBuf,
    /// True when the token was generated here and must be printed once so a
    /// human or supervisor can attach.
    pub print_token: bool,
}

/// Append-only operational event log for one workspace.
#[derive(Debug, Clone)]
pub struct EventLog {
    path: PathBuf,
    seq: Arc<Mutex<u64>>,
}

impl EventLog {
    pub fn open(workspace: impl AsRef<Path>) -> Result<Self> {
        let dir = workspace.as_ref().join(".morpheus");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(EVENTS_FILE);
        let last = last_seq(&path)?;
        Ok(Self {
            path,
            seq: Arc::new(Mutex::new(last)),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append an event, assigning the next sequence number and timestamp.
    pub fn append(&self, event: Value) -> Result<Value> {
        let mut event = match event {
            Value::Object(object) => Value::Object(object),
            _ => {
                return Err(RuntimeError::Adapter(
                    "event body must be a JSON object".into(),
                ))
            }
        };
        let seq = {
            let mut guard = self
                .seq
                .lock()
                .map_err(|_| RuntimeError::Adapter("event log poisoned".into()))?;
            *guard += 1;
            *guard
        };
        event["seq"] = json!(seq);
        event["ts_ms"] = json!(now_ms());
        let line = serde_json::to_string(&event)?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        file.flush()?;
        Ok(event)
    }

    pub fn read_after(&self, after: u64, limit: usize) -> Result<Vec<Value>> {
        let limit = limit.clamp(1, MAX_EVENTS_LIMIT);
        let file = match std::fs::File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut events = Vec::new();
        for line in BufReader::new(file).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let Ok(event) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let seq = event.get("seq").and_then(Value::as_u64).unwrap_or(0);
            if seq > after {
                events.push(event);
                if events.len() >= limit {
                    break;
                }
            }
        }
        Ok(events)
    }
}

fn last_seq(path: &Path) -> Result<u64> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    let mut last = 0u64;
    for line in BufReader::new(file).lines() {
        let line = line?;
        if let Ok(event) = serde_json::from_str::<Value>(&line) {
            last = event.get("seq").and_then(Value::as_u64).unwrap_or(last);
        }
    }
    Ok(last)
}

/// Bind the loopback listener without starting the accept loop. The caller
/// prints the ready line and then calls [`serve_on`].
pub fn bind(config: &ServeConfig) -> Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind((config.host.as_str(), config.port)).map_err(|error| {
        RuntimeError::Adapter(format!(
            "bind {}:{}: {error}",
            config.host, config.port
        ))
    })?;
    let addr = listener.local_addr()?;
    Ok((listener, addr))
}

pub fn serve_on(listener: TcpListener, config: ServeConfig) -> Result<()> {
    let log = EventLog::open(&config.workspace)?;
    let state = Arc::new(ServerState {
        token: config.token.clone(),
        log,
        started: Instant::now(),
        workspace: config.workspace.clone(),
        active_turns: Arc::new(Mutex::new(0)),
    });
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let state = Arc::clone(&state);
        std::thread::spawn(move || {
            let _ = handle_connection(stream, state);
        });
    }
    Ok(())
}

/// Blocking server. Prints one ready line (with the token only when generated
/// here) so a supervisor or a human can attach.
pub fn run(config: ServeConfig) -> Result<()> {
    let (listener, addr) = bind(&config)?;
    let mut ready = json!({
        "status": "ready",
        "url": format!("http://{addr}"),
        "pid": std::process::id(),
        "workspace": config.workspace.display().to_string(),
    });
    if config.print_token {
        ready["token"] = json!(config.token);
    }
    println!("{ready}");
    let _ = std::io::stdout().flush();
    serve_on(listener, config)
}

struct ServerState {
    token: String,
    log: EventLog,
    started: Instant,
    workspace: PathBuf,
    active_turns: Arc<Mutex<usize>>,
}

fn handle_connection(stream: TcpStream, state: Arc<ServerState>) -> Result<()> {
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    stream.set_write_timeout(Some(READ_TIMEOUT))?;
    let request = match read_request(&stream) {
        Ok(request) => request,
        Err((status, message)) => {
            return respond(stream, status, &json!({"status": "error", "error": message}));
        }
    };
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/health") => respond(
            stream,
            "200 OK",
            &json!({
                "status": "ok",
                "version": env!("CARGO_PKG_VERSION"),
                "pid": std::process::id(),
                "uptime_s": state.started.elapsed().as_secs(),
                "events": state.log.last_seq()?,
                "active_turns": *state.active_turns.lock().map_err(|_| RuntimeError::Adapter("turn counter poisoned".into()))?,
            }),
        ),
        ("GET", "/events") => {
            if !authorized(&request, &state.token) {
                return respond(stream, "401 Unauthorized", &json!({"status": "error", "error": "missing or invalid token"}));
            }
            let after = request
                .query
                .get("after")
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
            let limit = request
                .query
                .get("limit")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(100);
            let events = state.log.read_after(after, limit)?;
            respond(
                stream,
                "200 OK",
                &json!({"status": "ok", "events": events}),
            )
        }
        ("POST", "/events") => {
            if !authorized(&request, &state.token) {
                return respond(stream, "401 Unauthorized", &json!({"status": "error", "error": "missing or invalid token"}));
            }
            let body: Value = match serde_json::from_slice(&request.body) {
                Ok(value) => value,
                Err(error) => {
                    return respond(
                        stream,
                        "400 Bad Request",
                        &json!({"status": "error", "error": format!("invalid JSON: {error}")}),
                    )
                }
            };
            let event = state.log.append(body)?;
            respond(stream, "200 OK", &json!({"status": "ok", "event": event}))
        }
        ("POST", "/turns") => {
            if !authorized(&request, &state.token) {
                return respond(stream, "401 Unauthorized", &json!({"status": "error", "error": "missing or invalid token"}));
            }
            let body: Value = match serde_json::from_slice(&request.body) {
                Ok(value) => value,
                Err(error) => {
                    return respond(
                        stream,
                        "400 Bad Request",
                        &json!({"status": "error", "error": format!("invalid JSON: {error}")}),
                    )
                }
            };
            match start_turn(Arc::clone(&state), body) {
                Ok(turn_id) => respond(
                    stream,
                    "200 OK",
                    &json!({"status": "ok", "turn_id": turn_id}),
                ),
                Err((code, message)) => {
                    let status = if code == 429 {
                        "429 Too Many Requests"
                    } else {
                        "400 Bad Request"
                    };
                    respond(stream, status, &json!({"status": "error", "error": message}))
                }
            }
        }
        ("GET", _) | ("POST", _) => {
            respond(stream, "404 Not Found", &json!({"status": "error", "error": "unknown route"}))
        }
        _ => respond(
            stream,
            "405 Method Not Allowed",
            &json!({"status": "error", "error": "method not allowed"}),
        ),
    }
}

fn authorized(request: &HttpRequest, token: &str) -> bool {    let Some(header) = request.headers.get("authorization") else {
        return false;
    };
    let Some(candidate) = header.strip_prefix("Bearer ").or_else(|| header.strip_prefix("bearer ")) else {
        return false;
    };
    constant_time_eq(candidate.trim().as_bytes(), token.as_bytes())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right) {
        diff |= a ^ b;
    }
    diff == 0
}

struct HttpRequest {
    method: String,
    path: String,
    query: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn read_request(stream: &TcpStream) -> std::result::Result<HttpRequest, (&'static str, String)> {
    let mut reader = BufReader::new(stream);
    let mut head = Vec::new();
    let mut total = 0usize;
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .map_err(|error| ("400 Bad Request", error.to_string()))?;
        if read == 0 {
            return Err(("400 Bad Request", "empty request".into()));
        }
        total += read;
        if total > 64 * 1024 {
            return Err(("431 Request Header Fields Too Large", "headers too large".into()));
        }
        head.extend_from_slice(line.as_bytes());
        if line == "\r\n" || line == "\n" {
            break;
        }
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.lines();
    let Some(request_line) = lines.next() else {
        return Err(("400 Bad Request", "missing request line".into()));
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let (path, query) = split_target(&target);
    let mut headers = BTreeMap::new();
    for line in lines {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let length = headers
        .get("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    if length > MAX_BODY_BYTES {
        // Drain a bounded amount before answering so the client can actually
        // read the 413 instead of seeing a reset mid-write. Very large bodies
        // are still cut off (and the connection closed) to cap the work.
        let mut remaining = length.min(4 * 1024 * 1024);
        let mut sink = [0u8; 8192];
        while remaining > 0 {
            let want = remaining.min(sink.len());
            match reader.read(&mut sink[..want]) {
                Ok(0) => break,
                Ok(read) => remaining -= read,
                Err(_) => break,
            }
        }
        return Err(("413 Payload Too Large", "event body exceeds 256 KiB".into()));
    }
    let mut body = vec![0u8; length];
    if length > 0 {
        reader
            .read_exact(&mut body)
            .map_err(|error| ("400 Bad Request", error.to_string()))?;
    }
    Ok(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn split_target(target: &str) -> (String, BTreeMap<String, String>) {
    let (path, raw_query) = target.split_once('?').unwrap_or((target, ""));
    let mut query = BTreeMap::new();
    for pair in raw_query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        query.insert(key.to_string(), value.to_string());
    }
    (path.to_string(), query)
}

fn respond(mut stream: TcpStream, status: &str, body: &Value) -> Result<()> {
    let body = serde_json::to_vec(body)?;
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)?;
    stream.flush()?;
    Ok(())
}

/// Generate a bearer token without adding a dependency: 32 bytes from
/// `/dev/urandom`, with a hashed time/pid fallback where that is unavailable.
pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    #[cfg(unix)]
    {
        if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
            let _ = file.read_exact(&mut bytes);
        }
    }
    if bytes.iter().all(|byte| *byte == 0) {
        let seed = format!(
            "{}:{}:{}",
            std::process::id(),
            now_ms(),
            std::env::var("USER").unwrap_or_default()
        );
        let digest = sha256_hex(seed.as_bytes());
        bytes[..32].copy_from_slice(&digest.as_bytes()[..32]);
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Client side: readiness check.
pub fn health(base_url: &str) -> Result<Value> {
    let url = format!("{}/health", base_url.trim_end_matches('/'));
    let response = ureq::get(&url)
        .timeout(Duration::from_secs(3))
        .call()
        .map_err(|error| RuntimeError::Adapter(format!("GET {url}: {error}")))?;
    response
        .into_json()
        .map_err(|error| RuntimeError::Adapter(format!("GET {url}: {error}")))
}

pub fn events(base_url: &str, token: &str, after: u64, limit: usize) -> Result<Vec<Value>> {
    let url = format!(
        "{}/events?after={after}&limit={limit}",
        base_url.trim_end_matches('/')
    );
    let response = ureq::get(&url)
        .timeout(Duration::from_secs(3))
        .set("Authorization", &format!("Bearer {token}"))
        .call()
        .map_err(|error| RuntimeError::Adapter(format!("GET {url}: {error}")))?;
    let value: Value = response
        .into_json()
        .map_err(|error| RuntimeError::Adapter(format!("GET {url}: {error}")))?;
    Ok(value
        .get("events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

pub fn post_event(base_url: &str, token: &str, event: &Value) -> Result<Value> {
    let url = format!("{}/events", base_url.trim_end_matches('/'));
    let response = ureq::post(&url)
        .timeout(Duration::from_secs(3))
        .set("Authorization", &format!("Bearer {token}"))
        .send_json(event.clone())
        .map_err(|error| RuntimeError::Adapter(format!("POST {url}: {error}")))?;
    let value: Value = response
        .into_json()
        .map_err(|error| RuntimeError::Adapter(format!("POST {url}: {error}")))?;
    Ok(value.get("event").cloned().unwrap_or(Value::Null))
}

/// Ask the host to run a turn. The request returns as soon as the child is
/// spawned; completion arrives through `/events`.
pub fn post_turn(base_url: &str, token: &str, request: &Value) -> Result<Value> {
    let url = format!("{}/turns", base_url.trim_end_matches('/'));
    let response = ureq::post(&url)
        .timeout(Duration::from_secs(5))
        .set("Authorization", &format!("Bearer {token}"))
        .send_json(request.clone())
        .map_err(|error| RuntimeError::Adapter(format!("POST {url}: {error}")))?;
    response
        .into_json()
        .map_err(|error| RuntimeError::Adapter(format!("POST {url}: {error}")))
}

fn start_turn(
    state: Arc<ServerState>,
    body: Value,
) -> std::result::Result<String, (u16, String)> {
    let prompt = body
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty())
        .ok_or((400u16, "prompt is required".to_string()))?
        .to_string();
    if prompt.len() > 128 * 1024 {
        return Err((400, "prompt exceeds 128 KiB".into()));
    }
    let role = body
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("free")
        .to_string();
    let harness = body
        .get("harness")
        .and_then(Value::as_str)
        .map(str::to_string);
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string);
    let dry_run = body
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let tab = body
        .get("tab")
        .and_then(Value::as_str)
        .map(str::to_string);

    {
        let mut active = state
            .active_turns
            .lock()
            .map_err(|_| (500u16, "turn counter poisoned".to_string()))?;
        if *active >= MAX_ACTIVE_TURNS {
            return Err((
                429,
                format!("too many active turns (max {MAX_ACTIVE_TURNS})"),
            ));
        }
        *active += 1;
    }

    let (id_tx, id_rx) = std::sync::mpsc::channel();
    let turn_state = Arc::clone(&state);
    std::thread::spawn(move || {
        let turn_id = format!("turn-{}", &random_token()[..12]);
        match spawn_turn_child(
            &turn_state.workspace,
            &role,
            harness.as_deref(),
            model.as_deref(),
            tab.as_deref(),
            dry_run,
            &prompt,
        ) {
            Ok((mut child, pid)) => {
                let started = json!({
                    "kind": "turn_started",
                    "turn_id": turn_id,
                    "pid": pid,
                    "role": role,
                    "harness": harness,
                    "model": model,
                    "tab": tab,
                    "dry_run": dry_run,
                    "prompt": prompt.chars().take(200).collect::<String>(),
                });
                if let Err(error) = turn_state.log.append(started) {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Ok(mut active) = turn_state.active_turns.lock() {
                        *active = (*active).saturating_sub(1);
                    }
                    let _ = id_tx.send(Err((500u16, error.to_string())));
                    return;
                }
                let _ = id_tx.send(Ok(turn_id.clone()));
                // This thread must outlive the child: PR_SET_PDEATHSIG is tied
                // to the spawning *thread*, not just the process.
                finish_turn(turn_state, &turn_id, child);
            }
            Err(error) => {
                if let Ok(mut active) = turn_state.active_turns.lock() {
                    *active = (*active).saturating_sub(1);
                }
                let _ = id_tx.send(Err((500u16, error)));
            }
        }
    });

    match id_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(result) => result,
        Err(_) => Err((500, "turn did not start within 5s".into())),
    }
}

/// Spawn the headless turn. On Linux the child is tied to the calling thread's
/// lifetime, so the caller must also wait for it (see `finish_turn`).
fn spawn_turn_child(
    workspace: &Path,
    role: &str,
    harness: Option<&str>,
    model: Option<&str>,
    tab: Option<&str>,
    dry_run: bool,
    prompt: &str,
) -> std::result::Result<(Child, u32), String> {
    let binary = std::env::current_exe().map_err(|error| format!("locate binary: {error}"))?;
    let mut command = Command::new(binary);
    command
        .arg("--tab")
        .arg(tab.unwrap_or("main"))
        .arg("--dir")
        .arg(workspace)
        .arg("run")
        .arg("--role")
        .arg(role);
    if let Some(harness) = harness.filter(|value| !value.trim().is_empty()) {
        command.args(["--harness", harness]);
    }
    if let Some(model) = model.filter(|value| !value.trim().is_empty()) {
        command.args(["--model", model]);
    }
    if dry_run {
        command.arg("--dry-run");
    }
    command.arg("--").arg(prompt);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `prctl` is async-signal-safe, which is what `pre_exec`
        // requires.
        unsafe {
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let child = command
        .spawn()
        .map_err(|error| format!("spawn turn: {error}"))?;
    let pid = child.id();
    Ok((child, pid))
}

fn finish_turn(state: Arc<ServerState>, turn_id: &str, mut child: Child) {
    let stdout = child
        .stdout
        .take()
        .map(|reader| stream_output(Arc::clone(&state), turn_id.to_string(), reader));
    let stderr = child
        .stderr
        .take()
        .map(|reader| drain_capped(reader, TURN_OUTPUT_CAP));
    let status = child.wait();
    let stdout = stdout
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let stderr = stderr
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let (ok, code) = match status {
        Ok(status) => (status.success(), status.code().unwrap_or(-1)),
        Err(_) => (false, -1),
    };
    let _ = state.log.append(json!({
        "kind": "turn_finished",
        "turn_id": turn_id,
        "status": if ok { "ok" } else { "error" },
        "exit_code": code,
        "stdout_tail": stdout,
        "stderr_tail": stderr,
    }));
    if let Ok(mut active) = state.active_turns.lock() {
        *active = (*active).saturating_sub(1);
    }
}

/// Read a child's stdout line by line, append bounded `turn_output` events as
/// it arrives, and return the tail for the final `turn_finished` row. The pipe
/// is always drained even after the event cap, so the child cannot block.
fn stream_output<R: Read + Send + 'static>(
    state: Arc<ServerState>,
    turn_id: String,
    reader: R,
) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut tail = String::new();
        let mut emitted = 0usize;
        for line in BufReader::new(reader).lines() {
            let Ok(line) = line else { break };
            if emitted < 200 {
                let _ = state.log.append(json!({
                    "kind": "turn_output",
                    "turn_id": turn_id,
                    "stream": "stdout",
                    "line": line,
                }));
                emitted += 1;
            }
            tail.push_str(&line);
            tail.push('\n');
            if tail.len() > TURN_OUTPUT_CAP {
                let mut start = tail.len() - TURN_OUTPUT_CAP;
                while !tail.is_char_boundary(start) {
                    start += 1;
                }
                tail.drain(..start);
            }
        }
        tail
    })
}

/// Read a pipe completely but keep only the first `cap` bytes, so a chatty
/// child can never block on a full pipe or exhaust the server's memory.
fn drain_capped<R: Read + Send + 'static>(
    mut reader: R,
    cap: usize,
) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut kept = Vec::with_capacity(cap.min(8192));
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    if kept.len() < cap {
                        let take = (cap - kept.len()).min(read);
                        kept.extend_from_slice(&chunk[..take]);
                    }
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&kept).into_owned()
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|age| age.as_millis() as u64)
        .unwrap_or(0)
}

impl EventLog {
    pub fn last_seq(&self) -> Result<u64> {
        self.seq
            .lock()
            .map(|guard| *guard)
            .map_err(|_| RuntimeError::Adapter("event log poisoned".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "morpheus-serve-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn event_log_appends_monotonically_and_reloads_the_sequence() {
        let dir = temp_dir("log");
        let log = EventLog::open(&dir).unwrap();
        let first = log.append(json!({"kind": "turn", "status": "ok"})).unwrap();
        let second = log.append(json!({"kind": "turn", "status": "error"})).unwrap();
        assert_eq!(first["seq"], 1);
        assert_eq!(second["seq"], 2);
        assert_eq!(log.read_after(0, 10).unwrap().len(), 2);
        assert_eq!(log.read_after(1, 10).unwrap().len(), 1);

        let reopened = EventLog::open(&dir).unwrap();
        assert_eq!(reopened.last_seq().unwrap(), 2);
        let third = reopened.append(json!({"kind": "turn"})).unwrap();
        assert_eq!(third["seq"], 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn oversized_post_gets_a_readable_413() {
        let dir = temp_dir("http");
        let config = ServeConfig {
            host: "127.0.0.1".into(),
            port: 0,
            token: "test-token".into(),
            workspace: dir.clone(),
            print_token: false,
        };
        let (listener, addr) = bind(&config).unwrap();
        std::thread::spawn(move || {
            let _ = serve_on(listener, config);
        });
        let url = format!("http://{addr}");
        for _ in 0..100 {
            if health(&url).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(health(&url).is_ok(), "server never became ready");
        let stored = post_event(&url, "test-token", &json!({"kind": "turn"})).unwrap();
        assert_eq!(stored["seq"], 1);
        assert!(post_event(&url, "nope", &json!({"kind": "turn"})).is_err());
        let huge = json!({"payload": "a".repeat(300_000)});
        let error = post_event(&url, "test-token", &huge).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("413") || message.to_ascii_lowercase().contains("large"),
            "unexpected error: {message}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tokens_compare_in_constant_time_shape_and_reject_mismatches() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secre"));
        let token = random_token();
        assert_eq!(token.len(), 64);
        assert_ne!(token, random_token());
    }
}
