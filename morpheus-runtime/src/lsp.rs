//! Opt-in lazy post-edit stdio LSP diagnostics.
//!
//! Strictly opt-in and zero-cost when disabled: [`LazyLspManager::new`] spawns
//! zero subprocesses. When enabled, a language server is lazily started only
//! on the first workspace `write` or `edit` of a supported file type, hardened
//! with stripped sensitive environment variables and process-group isolation,
//! and unconditionally torn down via [`crate::hooks::kill_process_tree`] on
//! [`LazyLspManager::shutdown`] or [`Drop`].

use crate::advisor::sanitize_single_line;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Hard cap on a single JSON-RPC frame read from an LSP server's stdout
/// (2 MiB) to prevent OOM on corrupt or hostile output.
pub const MAX_LSP_FRAME_BYTES: usize = 2 * 1024 * 1024;

/// Maximum bytes allowed in a single JSON-RPC header line before failing closed.
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;

/// Maximum number of JSON-RPC header lines allowed before failing closed.
const MAX_HEADER_LINES: usize = 64;

/// Maximum characters preserved in a single sanitized LSP diagnostic message.
pub const MAX_LSP_MESSAGE_CHARS: usize = 200;

/// Supported languages for lazy stdio LSP diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LspLanguage {
    Rust,
    TypeScript,
    Python,
    Go,
    Cpp,
}

impl LspLanguage {
    /// Detect the LSP language from a file path's extension.
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "rs" => Some(Self::Rust),
            "ts" | "tsx" | "js" | "jsx" | "mts" | "cts" | "mjs" | "cjs" => Some(Self::TypeScript),
            "py" | "pyi" => Some(Self::Python),
            "go" => Some(Self::Go),
            "c" | "cc" | "cpp" | "cxx" | "h" | "hh" | "hpp" | "hxx" => Some(Self::Cpp),
            _ => None,
        }
    }

    /// LSP `languageId` string sent in `textDocument/didOpen`.
    pub fn language_id(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::TypeScript => "typescript",
            Self::Python => "python",
            Self::Go => "go",
            Self::Cpp => "cpp",
        }
    }

    /// Default stdio language server command and arguments.
    pub fn default_command(self) -> &'static [&'static str] {
        match self {
            Self::Rust => &["rust-analyzer"],
            Self::TypeScript => &["typescript-language-server", "--stdio"],
            Self::Python => &["pyright-langserver", "--stdio"],
            Self::Go => &["gopls"],
            Self::Cpp => &["clangd"],
        }
    }
}

/// Configuration for [`LazyLspManager`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspConfig {
    /// Master switch. Default `false` (zero spawns, zero allocations on hot path).
    pub enabled: bool,
    /// Maximum time to wait for the `initialize` response when lazily starting
    /// a language server.
    pub startup_timeout: Duration,
    /// Maximum time to wait for `textDocument/publishDiagnostics` after a
    /// workspace `write` or `edit`.
    pub diagnostic_timeout: Duration,
    /// Maximum number of diagnostics returned per file edit.
    pub max_diagnostics: usize,
    /// Optional custom server command override `[program, arg1, ...]` (for
    /// deterministic testing or operator-configured custom servers).
    pub server_override: Option<Vec<String>>,
}

impl Default for LspConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            startup_timeout: Duration::from_secs(2),
            diagnostic_timeout: Duration::from_millis(400),
            max_diagnostics: 10,
            server_override: None,
        }
    }
}

/// One sanitized, 1-based LSP diagnostic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspDiagnostic {
    pub line: u32,
    pub col: u32,
    pub severity: &'static str,
    pub message: String,
}

/// Format diagnostics as concise `[lsp] <rel>:<line>:<col> [<severity>]: <message>` lines.
pub fn format_lsp_diagnostics(rel_path: &str, diags: &[LspDiagnostic]) -> String {
    let clean_path = sanitize_single_line(rel_path, 256);
    let mut out = String::new();
    for (idx, d) in diags.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&format!(
            "[lsp] {}:{}:{} [{}]: {}",
            clean_path, d.line, d.col, d.severity, d.message
        ));
    }
    out
}

/// Percent-encode a canonical filesystem path into an RFC 8089 `file://` URI.
pub(crate) fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(7 + bytes.len());
    out.push_str("file://");
    let has_leading_slash = bytes.starts_with(b"/");
    if !has_leading_slash {
        out.push('/');
    }
    for (idx, &byte) in bytes.iter().enumerate() {
        let is_windows_drive_colon = byte == b':'
            && idx == 1
            && !has_leading_slash
            && bytes.first().is_some_and(u8::is_ascii_alphabetic);
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                out.push(byte as char)
            }
            b':' if is_windows_drive_colon => out.push(':'),
            other => {
                out.push('%');
                out.push(hex_upper(other >> 4));
                out.push(hex_upper(other & 0x0F));
            }
        }
    }
    out
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => '0',
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_file_uri_path(uri: &str) -> Option<Vec<u8>> {
    if uri.len() < 7 || !uri.is_char_boundary(7) || !uri[..7].eq_ignore_ascii_case("file://") {
        return None;
    }
    let mut rest = &uri[7..];
    if rest.len() >= 10
        && rest.is_char_boundary(10)
        && rest[..10].eq_ignore_ascii_case("localhost/")
    {
        rest = &rest[9..];
    }
    if !rest.starts_with('/') {
        return None;
    }
    // Reject URIs containing raw unencoded query ('?') or fragment ('#')
    // delimiters so e.g. `file:///repo/a#L1` never matches `file:///repo/a%23L1`.
    if rest.contains('#') || rest.contains('?') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) else {
                return None;
            };
            let byte = (hi << 4) | lo;
            if byte == 0 {
                return None;
            }
            decoded.push(byte);
            i += 3;
            continue;
        }
        if bytes[i] == 0 {
            return None;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    Some(decoded)
}

/// Compare two `file://` URIs after normalizing percent-encoding (uppercase vs
/// lowercase `%xx` and RFC 8089 sub-delims such as `+`, `@`, `(`, `)`, `:`).
pub(crate) fn file_uri_matches(received_uri: &str, expected_uri: &str) -> bool {
    if received_uri == expected_uri {
        return true;
    }
    match (
        decode_file_uri_path(received_uri),
        decode_file_uri_path(expected_uri),
    ) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

#[cfg(unix)]
fn set_nonblocking_fd(fd: std::os::unix::io::RawFd) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let res = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if res < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn write_all_with_deadline(
    stdin: &mut ChildStdin,
    mut buf: &[u8],
    deadline: Instant,
) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let fd = stdin.as_raw_fd();
    while !buf.is_empty() {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "LSP stdin write timed out",
            ));
        };
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        let poll_rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if poll_rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if poll_rc == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "LSP stdin write timed out",
            ));
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "LSP stdin pipe closed or errored",
            ));
        }
        let written = unsafe { libc::write(fd, buf.as_ptr().cast::<libc::c_void>(), buf.len()) };
        if written < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted
                || err.kind() == std::io::ErrorKind::WouldBlock
            {
                continue;
            }
            return Err(err);
        }
        if written == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "LSP stdin write returned 0 bytes",
            ));
        }
        buf = &buf[written as usize..];
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_all_with_deadline(
    stdin: &mut ChildStdin,
    buf: &[u8],
    _deadline: Instant,
) -> std::io::Result<()> {
    stdin.write_all(buf)?;
    stdin.flush()
}

fn write_jsonrpc_message_with_deadline(
    stdin: &mut ChildStdin,
    payload: &Value,
    deadline: Instant,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let mut frame = Vec::with_capacity(32 + body.len());
    let _ = write!(&mut frame, "Content-Length: {}\r\n\r\n", body.len());
    frame.extend_from_slice(&body);
    write_all_with_deadline(stdin, &frame, deadline)
}

fn read_bounded_header_line<R: BufRead>(reader: &mut R, out: &mut Vec<u8>) -> Option<usize> {
    out.clear();
    loop {
        let available = reader.fill_buf().ok()?;
        if available.is_empty() {
            return if out.is_empty() { Some(0) } else { None };
        }
        if let Some(newline_idx) = available.iter().position(|&b| b == b'\n') {
            let take = newline_idx + 1;
            if out.len().saturating_add(take) > MAX_HEADER_LINE_BYTES {
                return None;
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Some(out.len());
        }
        let take = available.len();
        if out.len().saturating_add(take) > MAX_HEADER_LINE_BYTES {
            return None;
        }
        out.extend_from_slice(available);
        reader.consume(take);
    }
}

fn read_jsonrpc_message<R: BufRead>(reader: &mut R) -> Option<Value> {
    let mut content_length: Option<usize> = None;
    let mut line_buf = Vec::new();
    let mut header_lines = 0usize;
    loop {
        let n = read_bounded_header_line(reader, &mut line_buf)?;
        if n == 0 {
            return None;
        }
        let line = std::str::from_utf8(&line_buf).ok()?;
        if !line.ends_with("\r\n") {
            return None;
        }
        let trimmed = &line[..line.len() - 2];
        if trimmed.contains('\r') {
            return None;
        }
        if trimmed.is_empty() {
            break;
        }
        header_lines += 1;
        if header_lines > MAX_HEADER_LINES {
            return None;
        }
        let (name, val) = trimmed.split_once(':')?;
        if name.is_empty() || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return None;
        }
        if name.eq_ignore_ascii_case("content-length") {
            let raw = val.trim_matches(|c| c == ' ' || c == '\t');
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let parsed = raw.parse::<usize>().ok()?;
            if let Some(prev) = content_length {
                if prev != parsed {
                    return None;
                }
            }
            content_length = Some(parsed);
        }
    }
    let len = content_length?;
    if len == 0 || len > MAX_LSP_FRAME_BYTES {
        return None;
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

fn severity_str(code: Option<u64>) -> &'static str {
    match code {
        Some(1) => "error",
        Some(2) => "warning",
        Some(3) => "info",
        Some(4) => "hint",
        _ => "info",
    }
}

fn severity_rank(sev: &str) -> u8 {
    match sev {
        "error" => 0,
        "warning" => 1,
        "info" => 2,
        "hint" => 3,
        _ => 4,
    }
}

fn parse_publish_diagnostics(
    msg: &Value,
    expected_uri: &str,
    expected_version: i64,
    max_diagnostics: usize,
) -> Option<Vec<LspDiagnostic>> {
    if msg.get("method").and_then(Value::as_str) != Some("textDocument/publishDiagnostics") {
        return None;
    }
    let params = msg.get("params")?;
    let uri = params.get("uri").and_then(Value::as_str)?;
    if !file_uri_matches(uri, expected_uri) {
        return None;
    }
    match params.get("version") {
        None | Some(Value::Null) => {}
        Some(v) => {
            if v.as_i64() != Some(expected_version) {
                return None;
            }
        }
    }
    let items = params.get("diagnostics").and_then(Value::as_array)?;
    let mut diags = Vec::with_capacity(items.len().min(max_diagnostics));
    for item in items {
        let start = item.get("range").and_then(|r| r.get("start"));
        let line0 = start
            .and_then(|s| s.get("line"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let col0 = start
            .and_then(|s| s.get("character"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let sev = severity_str(item.get("severity").and_then(Value::as_u64));
        let raw_msg = item.get("message").and_then(Value::as_str).unwrap_or("");
        let clean_msg = sanitize_single_line(raw_msg, MAX_LSP_MESSAGE_CHARS);
        if clean_msg.is_empty() {
            continue;
        }
        diags.push(LspDiagnostic {
            line: (line0 as u32).saturating_add(1),
            col: (col0 as u32).saturating_add(1),
            severity: sev,
            message: clean_msg,
        });
    }
    diags.sort_by(|a, b| {
        severity_rank(a.severity)
            .cmp(&severity_rank(b.severity))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.col.cmp(&b.col))
    });
    diags.truncate(max_diagnostics);
    Some(diags)
}

struct ReaderDoneGuard(Arc<(Mutex<bool>, Condvar)>);

impl Drop for ReaderDoneGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut done = lock.lock().unwrap_or_else(|p| p.into_inner());
        *done = true;
        cvar.notify_all();
    }
}

struct LspClient {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    reader_thread: Option<JoinHandle<()>>,
    reader_done: Arc<(Mutex<bool>, Condvar)>,
    next_id: i64,
    opened_versions: HashMap<String, i64>,
}

impl LspClient {
    fn spawn(
        lang: LspLanguage,
        workspace_root: &Path,
        config: &LspConfig,
    ) -> std::io::Result<Self> {
        let (program, args): (String, Vec<String>) =
            if let Some(override_cmd) = config.server_override.as_ref() {
                let Some((first, rest)) = override_cmd.split_first() else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "empty LSP server_override",
                    ));
                };
                (first.clone(), rest.to_vec())
            } else {
                let defaults = lang.default_command();
                let Some((first, rest)) = defaults.split_first() else {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "empty default LSP command",
                    ));
                };
                (
                    (*first).to_string(),
                    rest.iter().map(|s| (*s).to_string()).collect(),
                )
            };

        let mut cmd = Command::new(&program);
        cmd.args(&args)
            .current_dir(workspace_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        crate::hooks::strip_sensitive_env(&mut cmd);
        crate::hooks::spawn_in_own_process_group(&mut cmd);

        let mut child = cmd.spawn()?;
        let stdin = child.stdin.take().ok_or_else(|| {
            let _ = crate::hooks::kill_process_tree(&mut child);
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "missing LSP stdin")
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            if let Err(err) = set_nonblocking_fd(stdin.as_raw_fd()) {
                let _ = crate::hooks::kill_process_tree(&mut child);
                return Err(err);
            }
        }
        let stdout = child.stdout.take().ok_or_else(|| {
            let _ = crate::hooks::kill_process_tree(&mut child);
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "missing LSP stdout")
        })?;

        let (tx, rx) = mpsc::channel::<Value>();
        let reader_done = Arc::new((Mutex::new(false), Condvar::new()));
        let reader_done_clone = Arc::clone(&reader_done);
        let reader_thread = std::thread::Builder::new()
            .name("morpheus-lsp-reader".into())
            .spawn(move || {
                let _done_guard = ReaderDoneGuard(reader_done_clone);
                let mut reader = BufReader::new(stdout);
                while let Some(msg) = read_jsonrpc_message(&mut reader) {
                    if tx.send(msg).is_err() {
                        break;
                    }
                }
            })
            .ok();

        let mut client = Self {
            child,
            stdin: Some(stdin),
            rx,
            reader_thread,
            reader_done,
            next_id: 1,
            opened_versions: HashMap::new(),
        };

        let init_id = client.next_id;
        client.next_id += 1;
        let root_uri = path_to_file_uri(workspace_root);
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": init_id,
            "method": "initialize",
            "params": {
                "processId": std::process::id(),
                "rootUri": root_uri,
                "capabilities": {
                    "textDocument": {
                        "publishDiagnostics": {}
                    }
                }
            }
        });

        let deadline = Instant::now() + config.startup_timeout;
        if let Some(stdin_ref) = client.stdin.as_mut() {
            write_jsonrpc_message_with_deadline(stdin_ref, &init_req, deadline)?;
        }

        let mut initialized_ok = false;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match client.rx.recv_timeout(remaining) {
                Ok(msg) => {
                    if msg.get("id").and_then(Value::as_i64) == Some(init_id) {
                        initialized_ok = msg.get("error").is_none();
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        if !initialized_ok {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "LSP initialize failed or timed out",
            ));
        }

        let initialized_notif = json!({
            "jsonrpc": "2.0",
            "method": "initialized",
            "params": {}
        });
        if let Some(stdin_ref) = client.stdin.as_mut() {
            let notif_deadline = Instant::now() + config.startup_timeout;
            write_jsonrpc_message_with_deadline(stdin_ref, &initialized_notif, notif_deadline)?;
        }

        Ok(client)
    }

    fn notify_write_and_collect(
        &mut self,
        uri: &str,
        language_id: &str,
        content: &str,
        timeout: Duration,
        max_diagnostics: usize,
    ) -> std::result::Result<Vec<LspDiagnostic>, ()> {
        // Drain any stale notifications so we only observe fresh diagnostics
        // produced by this write/edit.
        while self.rx.try_recv().is_ok() {}

        let Some(stdin_ref) = self.stdin.as_mut() else {
            return Err(());
        };

        let deadline = Instant::now() + timeout;
        let expected_version = if let Some(version) = self.opened_versions.get_mut(uri) {
            *version += 1;
            let next_ver = *version;
            let did_change = json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": {
                        "uri": uri,
                        "version": next_ver,
                    },
                    "contentChanges": [
                        { "text": content }
                    ]
                }
            });
            write_jsonrpc_message_with_deadline(stdin_ref, &did_change, deadline)
                .map_err(|_| ())?;
            next_ver
        } else {
            self.opened_versions.insert(uri.to_string(), 1);
            let did_open = json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": uri,
                        "languageId": language_id,
                        "version": 1,
                        "text": content,
                    }
                }
            });
            write_jsonrpc_message_with_deadline(stdin_ref, &did_open, deadline).map_err(|_| ())?;
            1
        };

        let did_save = json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didSave",
            "params": {
                "textDocument": { "uri": uri },
            }
        });
        write_jsonrpc_message_with_deadline(stdin_ref, &did_save, deadline).map_err(|_| ())?;

        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match self.rx.recv_timeout(remaining) {
                Ok(msg) => {
                    if let Some(diags) =
                        parse_publish_diagnostics(&msg, uri, expected_version, max_diagnostics)
                    {
                        return Ok(diags);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(()),
            }
        }
        Ok(Vec::new())
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        // Close stdin first without blocking on writes to a potentially full or
        // hung pipe, then unconditionally reap the process tree.
        drop(self.stdin.take());
        let _ = crate::hooks::kill_process_tree(&mut self.child);
        if let Some(handle) = self.reader_thread.take() {
            let (lock, cvar) = &*self.reader_done;
            let done = lock.lock().unwrap_or_else(|p| p.into_inner());
            let (done, _) = cvar
                .wait_timeout_while(done, Duration::from_millis(100), |finished| !*finished)
                .unwrap_or_else(|p| p.into_inner());
            let finished = *done;
            drop(done);
            if finished {
                let _ = handle.join();
            }
        }
    }
}

enum ServerSlot {
    Ready(LspClient),
    Unavailable,
}

/// Thread-safe, lazy stdio LSP manager scoped to a workspace root.
///
/// Spawns zero subprocesses on [`LazyLspManager::new`]. Subprocesses are only
/// spawned lazily on the first [`LazyLspManager::diagnostics_after_write`]
/// call when `config.enabled == true`, and are unconditionally reaped on
/// [`LazyLspManager::shutdown`] or [`Drop`].
pub struct LazyLspManager {
    workspace_root: PathBuf,
    config: LspConfig,
    slots: Mutex<HashMap<LspLanguage, ServerSlot>>,
}

impl LazyLspManager {
    /// Construct a new manager. Never spawns any subprocess.
    pub fn new(workspace_root: impl AsRef<Path>, config: LspConfig) -> Self {
        let root = std::fs::canonicalize(workspace_root.as_ref())
            .unwrap_or_else(|_| workspace_root.as_ref().to_path_buf());
        Self {
            workspace_root: root,
            config,
            slots: Mutex::new(HashMap::new()),
        }
    }

    /// Whether LSP diagnostics are enabled for this manager.
    pub fn is_enabled(&self) -> bool {
        self.config.enabled
    }

    /// Notify the language server of a workspace file write/edit and collect
    /// fresh diagnostics up to `config.diagnostic_timeout`.
    ///
    /// Returns immediately with an empty `Vec` (zero spawns, zero locks) when
    /// disabled.
    pub fn diagnostics_after_write(&self, file_path: &Path, content: &str) -> Vec<LspDiagnostic> {
        if !self.config.enabled {
            return Vec::new();
        }
        if !crate::trust::is_workspace_trusted(&self.workspace_root) {
            return Vec::new();
        }
        let Some(lang) = LspLanguage::from_path(file_path) else {
            return Vec::new();
        };
        let Ok(canonical_file) = std::fs::canonicalize(file_path) else {
            return Vec::new();
        };
        if !canonical_file.starts_with(&self.workspace_root) {
            return Vec::new();
        }
        let uri = path_to_file_uri(&canonical_file);

        let Ok(mut slots) = self.slots.lock() else {
            return Vec::new();
        };

        slots.entry(lang).or_insert_with(|| {
            match LspClient::spawn(lang, &self.workspace_root, &self.config) {
                Ok(client) => ServerSlot::Ready(client),
                Err(_) => ServerSlot::Unavailable,
            }
        });

        let failed = match slots.get_mut(&lang) {
            Some(ServerSlot::Unavailable) | None => return Vec::new(),
            Some(ServerSlot::Ready(client)) => match client.notify_write_and_collect(
                &uri,
                lang.language_id(),
                content,
                self.config.diagnostic_timeout,
                self.config.max_diagnostics,
            ) {
                Ok(diags) => return diags,
                Err(()) => true,
            },
        };
        if failed {
            slots.insert(lang, ServerSlot::Unavailable);
        }
        Vec::new()
    }

    /// Shut down and reap all running language server subprocesses.
    pub fn shutdown(&self) {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slots.clear();
    }

    #[cfg(test)]
    fn active_server_pid(&self, lang: LspLanguage) -> Option<u32> {
        let slots = self.slots.lock().ok()?;
        match slots.get(&lang) {
            Some(ServerSlot::Ready(client)) => Some(client.child.id()),
            _ => None,
        }
    }

    #[cfg(test)]
    fn is_unavailable(&self, lang: LspLanguage) -> bool {
        self.slots
            .lock()
            .ok()
            .is_some_and(|s| matches!(s.get(&lang), Some(ServerSlot::Unavailable)))
    }
}

impl Drop for LazyLspManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryStore;
    use crate::profiles::{toolset_mask, workspace_mask};
    use crate::tools::{active_tools, ToolCall, ToolExecutor};
    use morpheus_core::{BudgetMeterMode, EdgMode, FreehandMode, Grant, PolicyAxes, ReceiptsMode};
    use std::sync::Arc;

    fn python3_available() -> bool {
        Command::new("python3")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    fn write_mock_lsp_script(dir: &Path, pid_log: &Path) -> PathBuf {
        let script_path = dir.join("mock_lsp.py");
        let script = format!(
            r#"import json, os, sys

with open({pid_log:?}, "a", encoding="utf-8") as f:
    f.write(f"{{os.getpid()}}\n")

def read_msg():
    content_length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("utf-8", errors="replace").strip()
        if s == "":
            break
        if ":" in s:
            k, v = s.split(":", 1)
            if k.strip().lower() == "content-length":
                content_length = int(v.strip())
    if not content_length:
        return None
    body = sys.stdin.buffer.read(content_length)
    if not body:
        return None
    return json.loads(body.decode("utf-8"))

def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    header = f"Content-Length: {{len(data)}}\r\n\r\n".encode("ascii")
    sys.stdout.buffer.write(header + data)
    sys.stdout.buffer.flush()

texts = {{}}
while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    if method == "initialize":
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": {{"capabilities": {{}}}}}})
    elif method == "textDocument/didOpen":
        td = msg["params"]["textDocument"]
        texts[td["uri"]] = td["text"]
    elif method == "textDocument/didChange":
        td = msg["params"]["textDocument"]
        texts[td["uri"]] = msg["params"]["contentChanges"][-1]["text"]
    elif method == "textDocument/didSave":
        uri = msg["params"]["textDocument"]["uri"]
        text = msg["params"].get("text", texts.get(uri, ""))
        diags = []
        for idx, line in enumerate(text.splitlines()):
            if "WARN_ME" in line:
                diags.append({{
                    "range": {{"start": {{"line": idx, "character": 2}}, "end": {{"line": idx, "character": 9}}}},
                    "severity": 2,
                    "message": "unused variable \x1b[33mfoo\x1b[0m"
                }})
            if "ERR_ME" in line:
                diags.append({{
                    "range": {{"start": {{"line": idx, "character": 4}}, "end": {{"line": idx, "character": 10}}}},
                    "severity": 1,
                    "message": "type mismatch\u202E\nexpected i32"
                }})
        send_msg({{
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {{"uri": uri, "diagnostics": diags}}
        }})
    elif method == "shutdown":
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": None}})
    elif method == "exit":
        break
"#,
            pid_log = pid_log.to_string_lossy()
        );
        std::fs::write(&script_path, script).unwrap();
        script_path
    }

    #[cfg(unix)]
    fn pid_is_alive(pid: u32) -> bool {
        // `kill -0 <pid>` returns 0 if process exists and is alive.
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn lsp_language_detection_and_formatting() {
        assert_eq!(
            LspLanguage::from_path(Path::new("src/main.rs")),
            Some(LspLanguage::Rust)
        );
        assert_eq!(
            LspLanguage::from_path(Path::new("app.tsx")),
            Some(LspLanguage::TypeScript)
        );
        assert_eq!(
            LspLanguage::from_path(Path::new("script.py")),
            Some(LspLanguage::Python)
        );
        assert_eq!(
            LspLanguage::from_path(Path::new("main.go")),
            Some(LspLanguage::Go)
        );
        assert_eq!(
            LspLanguage::from_path(Path::new("lib.hpp")),
            Some(LspLanguage::Cpp)
        );
        assert_eq!(LspLanguage::from_path(Path::new("README.md")), None);

        let formatted = format_lsp_diagnostics(
            "src/lib.rs",
            &[
                LspDiagnostic {
                    line: 12,
                    col: 5,
                    severity: "error",
                    message: "cannot find value `x`".into(),
                },
                LspDiagnostic {
                    line: 20,
                    col: 1,
                    severity: "warning",
                    message: "unused import".into(),
                },
            ],
        );
        assert_eq!(
            formatted,
            "[lsp] src/lib.rs:12:5 [error]: cannot find value `x`\n[lsp] src/lib.rs:20:1 [warning]: unused import"
        );
    }

    #[test]
    fn missing_lsp_binary_caches_unavailable_fast() {
        let dir = crate::test_support::temp_dir("lsp-missing-bin");
        crate::trust::trust_workspace_for_test(&dir);
        let file = dir.join("demo.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let mgr = LazyLspManager::new(
            &dir,
            LspConfig {
                enabled: true,
                startup_timeout: Duration::from_millis(500),
                diagnostic_timeout: Duration::from_millis(200),
                max_diagnostics: 10,
                server_override: Some(vec!["morpheus-nonexistent-lsp-binary-xyz".into()]),
            },
        );
        assert!(!mgr.is_unavailable(LspLanguage::Rust));
        let first = mgr.diagnostics_after_write(&file, "fn main() {}\n");
        assert!(first.is_empty());
        assert!(mgr.is_unavailable(LspLanguage::Rust));

        // Second call hits cached Unavailable slot immediately.
        let t0 = Instant::now();
        let second = mgr.diagnostics_after_write(&file, "fn main() {}\n");
        let elapsed = t0.elapsed();
        assert!(second.is_empty());
        assert!(
            elapsed < Duration::from_millis(50),
            "cached Unavailable lookup should be instant, took {elapsed:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lazy_lsp_lifecycle_receipts_drop_cleanup_and_cold_path_measurement() {
        if !python3_available() {
            eprintln!("skipping mock stdio LSP test: python3 not available");
            return;
        }
        let dir = crate::test_support::temp_dir("lsp-lifecycle");
        crate::trust::trust_workspace_for_test(&dir);
        let helper_dir = crate::test_support::temp_dir("lsp-helper");
        let pid_log = helper_dir.join("spawns.log");
        let mock_script = write_mock_lsp_script(&helper_dir, &pid_log);

        let file = dir.join("lib.rs");
        std::fs::write(&file, "fn ok() {}\n").unwrap();

        let memory = MemoryStore::open(dir.join(".morpheus")).unwrap();
        let file_mask = toolset_mask(&["file".to_string()]).unwrap();
        let ws_mask = workspace_mask(&["repo_read".to_string(), "repo_write".to_string()]).unwrap();
        let grant = Grant {
            toolsets: file_mask,
            prompt_sections: 0,
            workspaces: ws_mask,
            max_fuel: 8,
            allow_freehand: false,
            allow_handle_receipts: false,
            allow_edg: false,
            allow_budget_meter: false,
            policy_epoch: 1,
        };
        let policy = PolicyAxes {
            freehand: FreehandMode::Off,
            receipts: ReceiptsMode::Full,
            edg: EdgMode::Off,
            budget_meter: BudgetMeterMode::Off,
            toolsets: file_mask,
            prompt_sections: 0,
        };
        let tools = active_tools(grant, policy);

        // (1) LazyLspManager::new() spawns ZERO subprocesses, and `read` spawns ZERO subprocesses.
        let mgr = Arc::new(LazyLspManager::new(
            &dir,
            LspConfig {
                enabled: true,
                startup_timeout: Duration::from_secs(2),
                diagnostic_timeout: Duration::from_millis(500),
                max_diagnostics: 10,
                server_override: Some(vec![
                    "python3".into(),
                    mock_script.to_string_lossy().into_owned(),
                ]),
            },
        ));
        assert!(
            !pid_log.exists(),
            "LazyLspManager::new() must not spawn any subprocess"
        );

        let exec_lsp = ToolExecutor::new(&dir, &memory, tools.clone()).with_lsp(Arc::clone(&mgr));
        let read_out = exec_lsp.execute(&ToolCall::new("r1", "read", json!({"path": "lib.rs"})));
        assert!(!read_out.is_error);
        assert!(
            !pid_log.exists(),
            "read tool must not trigger lazy LSP spawn"
        );

        // (2) First `write` lazily spawns LSP and appends sorted, sanitized diagnostics.
        let write_out = exec_lsp.execute(&ToolCall::new(
            "w1",
            "write",
            json!({
                "path": "lib.rs",
                "content": "let w = WARN_ME;\nlet e = ERR_ME;\n"
            }),
        ));
        assert!(!write_out.is_error, "write failed: {}", write_out.content);
        assert!(pid_log.exists(), "first write must lazily spawn LSP");
        assert!(
            write_out
                .content
                .contains("[lsp] lib.rs:2:5 [error]: type mismatch expected i32"),
            "expected error diagnostic in write receipt, got:\n{}",
            write_out.content
        );
        assert!(
            write_out
                .content
                .contains("[lsp] lib.rs:1:3 [warning]: unused variable foo"),
            "expected warning diagnostic in write receipt, got:\n{}",
            write_out.content
        );
        // Errors must be sorted before warnings.
        let err_pos = write_out.content.find("[error]").unwrap();
        let warn_pos = write_out.content.find("[warning]").unwrap();
        assert!(err_pos < warn_pos, "errors must sort before warnings");

        // (3) Subsequent `edit` reuses the single warm LSP process and updates diagnostics.
        let edit_out = exec_lsp.execute(&ToolCall::new(
            "e1",
            "edit",
            json!({
                "path": "lib.rs",
                "old_string": "let e = ERR_ME;",
                "new_string": "let e = 42;"
            }),
        ));
        assert!(!edit_out.is_error, "edit failed: {}", edit_out.content);
        assert!(
            !edit_out.content.contains("[error]"),
            "error should clear after edit, got:\n{}",
            edit_out.content
        );
        assert!(
            edit_out
                .content
                .contains("[lsp] lib.rs:1:3 [warning]: unused variable foo"),
            "remaining warning should still appear, got:\n{}",
            edit_out.content
        );
        let spawns_text = std::fs::read_to_string(&pid_log).unwrap();
        assert_eq!(
            spawns_text.lines().count(),
            1,
            "expected exactly 1 lazy LSP spawn across write+edit"
        );

        // (4) Speed Doctrine Cold-Path Measurement: median edit wall-time with lsp: off vs lsp: on.
        let exec_off = ToolExecutor::new(&dir, &memory, tools);
        let mut off_samples_us = Vec::new();
        let mut on_samples_us = Vec::new();
        for i in 0..7u32 {
            let from = if i % 2 == 0 { "42" } else { "43" };
            let to = if i % 2 == 0 { "43" } else { "42" };
            let t0 = Instant::now();
            let o = exec_off.execute(&ToolCall::new(
                format!("off-{i}"),
                "edit",
                json!({
                    "path": "lib.rs",
                    "old_string": format!("let e = {from};"),
                    "new_string": format!("let e = {to};")
                }),
            ));
            assert!(!o.is_error);
            assert!(!o.content.contains("[lsp]"));
            off_samples_us.push(t0.elapsed().as_micros());
        }
        // Reset file to `let e = 42;` for LSP-on timing loop.
        std::fs::write(&file, "let w = WARN_ME;\nlet e = 42;\n").unwrap();
        for i in 0..7u32 {
            let from = if i % 2 == 0 { "42" } else { "43" };
            let to = if i % 2 == 0 { "43" } else { "42" };
            let t0 = Instant::now();
            let o = exec_lsp.execute(&ToolCall::new(
                format!("on-{i}"),
                "edit",
                json!({
                    "path": "lib.rs",
                    "old_string": format!("let e = {from};"),
                    "new_string": format!("let e = {to};")
                }),
            ));
            assert!(!o.is_error);
            assert!(o.content.contains("[lsp]"));
            on_samples_us.push(t0.elapsed().as_micros());
        }
        off_samples_us.sort_unstable();
        on_samples_us.sort_unstable();
        let off_median_us = off_samples_us[off_samples_us.len() / 2];
        let on_median_us = on_samples_us[on_samples_us.len() / 2];
        eprintln!(
            "[lsp-bench] median edit wall-time: lsp=off {} us | lsp=on (warm mock) {} us",
            off_median_us, on_median_us
        );

        // (5) Drop kills the LSP subprocess (verify PID no longer alive).
        let child_pid = mgr.active_server_pid(LspLanguage::Rust).unwrap();
        drop(exec_lsp);
        drop(mgr);
        #[cfg(unix)]
        {
            let deadline = Instant::now() + Duration::from_secs(2);
            while pid_is_alive(child_pid) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                !pid_is_alive(child_pid),
                "LSP child process {child_pid} must be killed on Drop"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&helper_dir);
    }

    #[test]
    fn read_jsonrpc_message_bounds_headers_and_rejects_malformed_content_length() {
        // 1. Header line exceeding MAX_HEADER_LINE_BYTES without '\n' must return None.
        let oversized = vec![b'A'; MAX_HEADER_LINE_BYTES + 128];
        let mut cursor = std::io::Cursor::new(oversized);
        assert!(read_jsonrpc_message(&mut cursor).is_none());

        // 2. More than MAX_HEADER_LINES headers must return None.
        let mut many_headers = String::new();
        for i in 0..=MAX_HEADER_LINES {
            many_headers.push_str(&format!("X-Extra-{i}: value\r\n"));
        }
        many_headers.push_str("Content-Length: 2\r\n\r\n{}");
        let mut cursor = std::io::Cursor::new(many_headers.into_bytes());
        assert!(read_jsonrpc_message(&mut cursor).is_none());

        // 3. Negative / malformed second Content-Length must fail closed.
        let malformed = b"Content-Length: 2\r\nContent-Length: -1\r\n\r\n{}";
        let mut cursor = std::io::Cursor::new(&malformed[..]);
        assert!(read_jsonrpc_message(&mut cursor).is_none());

        // 4. Conflicting Content-Length values must fail closed.
        let conflicting = b"Content-Length: 2\r\nContent-Length: 4\r\n\r\n{}";
        let mut cursor = std::io::Cursor::new(&conflicting[..]);
        assert!(read_jsonrpc_message(&mut cursor).is_none());

        // 5. Valid message still parses cleanly.
        let valid = b"Content-Length: 2\r\n\r\n{}";
        let mut cursor = std::io::Cursor::new(&valid[..]);
        assert_eq!(read_jsonrpc_message(&mut cursor), Some(json!({})));
    }

    #[test]
    fn stale_version_publish_diagnostics_is_filtered_out() {
        if !python3_available() {
            eprintln!("skipping stale version LSP test: python3 not available");
            return;
        }
        let dir = crate::test_support::temp_dir("lsp-stale-ver");
        crate::trust::trust_workspace_for_test(&dir);
        let helper_dir = crate::test_support::temp_dir("lsp-stale-helper");
        let script_path = helper_dir.join("stale_lsp.py");
        let script = r#"import json, sys

def read_msg():
    content_length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("utf-8", errors="replace").strip()
        if s == "":
            break
        if ":" in s:
            k, v = s.split(":", 1)
            if k.strip().lower() == "content-length":
                content_length = int(v.strip())
    if not content_length:
        return None
    body = sys.stdin.buffer.read(content_length)
    return json.loads(body.decode("utf-8")) if body else None

def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    header = f"Content-Length: {len(data)}\r\n\r\n".encode("ascii")
    sys.stdout.buffer.write(header + data)
    sys.stdout.buffer.flush()

last_ver = 0
while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    if method == "initialize":
        send_msg({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {}}})
    elif method == "textDocument/didOpen":
        last_ver = msg["params"]["textDocument"]["version"]
    elif method == "textDocument/didChange":
        last_ver = msg["params"]["textDocument"]["version"]
    elif method == "textDocument/didSave":
        uri = msg["params"]["textDocument"]["uri"]
        if last_ver == 1:
            # Delay version-1 response so call 1 times out, then emit stale v1
            # right before v2 when version-2 save arrives.
            pass
        elif last_ver == 2:
            send_msg({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {
                    "uri": uri,
                    "version": 1,
                    "diagnostics": [{
                        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 5}},
                        "severity": 1,
                        "message": "stale v1 error"
                    }]
                }
            })
            send_msg({
                "jsonrpc": "2.0",
                "method": "textDocument/publishDiagnostics",
                "params": {
                    "uri": uri,
                    "version": 2,
                    "diagnostics": []
                }
            })
"#;
        std::fs::write(&script_path, script).unwrap();

        let file = dir.join("main.rs");
        std::fs::write(&file, "fn broken() {}\n").unwrap();

        let mgr = LazyLspManager::new(
            &dir,
            LspConfig {
                enabled: true,
                startup_timeout: Duration::from_secs(2),
                diagnostic_timeout: Duration::from_millis(120),
                max_diagnostics: 10,
                server_override: Some(vec![
                    "python3".into(),
                    script_path.to_string_lossy().into_owned(),
                ]),
            },
        );

        // Version 1 times out without diagnostics (server holds back v1).
        let v1 = mgr.diagnostics_after_write(&file, "fn broken() {}\n");
        assert!(v1.is_empty());

        // Version 2 clean edit receives stale v1 error first, then clean v2;
        // stale v1 must be ignored and v2 must return 0 errors.
        let v2 = mgr.diagnostics_after_write(&file, "fn clean() {}\n");
        assert!(
            v2.is_empty(),
            "stale version-1 error must be filtered out, got: {v2:?}"
        );

        mgr.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&helper_dir);
    }

    #[test]
    fn file_uri_normalization_matches_subdelims_and_lowercase_percent_encoding() {
        assert!(file_uri_matches(
            "file:///tmp/c++/caf%c3%a9.cpp",
            "file:///tmp/c%2B%2B/caf%C3%A9.cpp"
        ));
        assert!(file_uri_matches(
            "file:///tmp/a:b@(1)/file.rs",
            "file:///tmp/a%3Ab%40%281%29/file.rs"
        ));
        assert!(!file_uri_matches("file:///tmp/a.rs", "file:///tmp/b.rs"));

        if !python3_available() {
            eprintln!("skipping URI normalization LSP test: python3 not available");
            return;
        }
        let dir = crate::test_support::temp_dir("lsp-uri-norm");
        crate::trust::trust_workspace_for_test(&dir);
        let helper_dir = crate::test_support::temp_dir("lsp-uri-helper");
        let cpp_dir = dir.join("c++");
        std::fs::create_dir_all(&cpp_dir).unwrap();
        let file = cpp_dir.join("caf\u{00e9}.cpp");
        std::fs::write(&file, "int x = 1;\n").unwrap();
        let canonical_file = std::fs::canonicalize(&file).unwrap();
        let server_uri = format!(
            "file://{}/c++/caf%c3%a9.cpp",
            std::fs::canonicalize(&dir).unwrap().to_string_lossy()
        );

        let script_path = helper_dir.join("uri_lsp.py");
        let script = format!(
            r#"import json, sys

SERVER_URI = {server_uri:?}

def read_msg():
    content_length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("utf-8", errors="replace").strip()
        if s == "":
            break
        if ":" in s:
            k, v = s.split(":", 1)
            if k.strip().lower() == "content-length":
                content_length = int(v.strip())
    if not content_length:
        return None
    body = sys.stdin.buffer.read(content_length)
    return json.loads(body.decode("utf-8")) if body else None

def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    header = f"Content-Length: {{len(data)}}\r\n\r\n".encode("ascii")
    sys.stdout.buffer.write(header + data)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    if method == "initialize":
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": {{"capabilities": {{}}}}}})
    elif method == "textDocument/didSave":
        send_msg({{
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {{
                "uri": SERVER_URI,
                "version": 1,
                "diagnostics": [{{
                    "range": {{"start": {{"line": 0, "character": 4}}, "end": {{"line": 0, "character": 5}}}},
                    "severity": 1,
                    "message": "expected semicolon"
                }}]
            }}
        }})
"#,
            server_uri = server_uri
        );
        std::fs::write(&script_path, script).unwrap();

        let mgr = LazyLspManager::new(
            &dir,
            LspConfig {
                enabled: true,
                startup_timeout: Duration::from_secs(2),
                diagnostic_timeout: Duration::from_millis(500),
                max_diagnostics: 10,
                server_override: Some(vec![
                    "python3".into(),
                    script_path.to_string_lossy().into_owned(),
                ]),
            },
        );
        let diags = mgr.diagnostics_after_write(&canonical_file, "int x = 1\n");
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].severity, "error");
        assert_eq!(diags[0].message, "expected semicolon");

        mgr.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&helper_dir);
    }

    #[test]
    fn lsp_client_drop_on_hung_subprocess_returns_immediately_and_kills_pid() {
        if !python3_available() {
            eprintln!("skipping hung LSP drop test: python3 not available");
            return;
        }
        let dir = crate::test_support::temp_dir("lsp-hung-drop");
        crate::trust::trust_workspace_for_test(&dir);
        let helper_dir = crate::test_support::temp_dir("lsp-hung-helper");
        let script_path = helper_dir.join("hung_lsp.py");
        let script = r#"import json, sys, time

def read_msg():
    content_length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("utf-8", errors="replace").strip()
        if s == "":
            break
        if ":" in s:
            k, v = s.split(":", 1)
            if k.strip().lower() == "content-length":
                content_length = int(v.strip())
    if not content_length:
        return None
    body = sys.stdin.buffer.read(content_length)
    return json.loads(body.decode("utf-8")) if body else None

def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    header = f"Content-Length: {len(data)}\r\n\r\n".encode("ascii")
    sys.stdout.buffer.write(header + data)
    sys.stdout.buffer.flush()

msg = read_msg()
if msg and msg.get("method") == "initialize":
    send_msg({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {}}})
# Never read stdin again: simulate a hung LSP server.
while True:
    time.sleep(60)
"#;
        std::fs::write(&script_path, script).unwrap();
        let file = dir.join("hung.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let mgr = LazyLspManager::new(
            &dir,
            LspConfig {
                enabled: true,
                startup_timeout: Duration::from_secs(2),
                diagnostic_timeout: Duration::from_millis(50),
                max_diagnostics: 10,
                server_override: Some(vec![
                    "python3".into(),
                    script_path.to_string_lossy().into_owned(),
                ]),
            },
        );
        let _ = mgr.diagnostics_after_write(&file, "fn main() {}\n");
        let child_pid = mgr.active_server_pid(LspLanguage::Rust).unwrap();

        let t0 = Instant::now();
        drop(mgr);
        let drop_elapsed = t0.elapsed();
        assert!(
            drop_elapsed < Duration::from_secs(2),
            "Drop on hung LSP server must return promptly, took {drop_elapsed:?}"
        );
        #[cfg(unix)]
        {
            let deadline = Instant::now() + Duration::from_secs(2);
            while pid_is_alive(child_pid) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                !pid_is_alive(child_pid),
                "hung LSP child {child_pid} must be killed on Drop"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&helper_dir);
    }

    #[test]
    fn untrusted_workspace_never_spawns_lsp_subprocess() {
        if !python3_available() {
            eprintln!("skipping untrusted LSP test: python3 not available");
            return;
        }
        let dir = crate::test_support::temp_dir("lsp-untrusted");
        let helper_dir = crate::test_support::temp_dir("lsp-untrusted-helper");
        let pid_log = helper_dir.join("spawns.log");
        let mock_script = write_mock_lsp_script(&helper_dir, &pid_log);
        let file = dir.join("lib.rs");
        std::fs::write(&file, "let e = ERR_ME;\n").unwrap();

        let mgr = LazyLspManager::new(
            &dir,
            LspConfig {
                enabled: true,
                startup_timeout: Duration::from_secs(2),
                diagnostic_timeout: Duration::from_millis(300),
                max_diagnostics: 10,
                server_override: Some(vec![
                    "python3".into(),
                    mock_script.to_string_lossy().into_owned(),
                ]),
            },
        );
        let diags = mgr.diagnostics_after_write(&file, "let e = ERR_ME;\n");
        assert!(diags.is_empty());
        assert!(
            !pid_log.exists(),
            "untrusted workspace must spawn ZERO LSP subprocesses"
        );
        assert!(mgr.active_server_pid(LspLanguage::Rust).is_none());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&helper_dir);
    }

    #[test]
    fn stalled_lsp_large_write_times_out_within_diagnostic_timeout() {
        if !python3_available() {
            eprintln!("skipping stalled large-write LSP test: python3 not available");
            return;
        }
        let dir = crate::test_support::temp_dir("lsp-large-write");
        crate::trust::trust_workspace_for_test(&dir);
        let helper_dir = crate::test_support::temp_dir("lsp-large-write-helper");
        let script_path = helper_dir.join("stalled_lsp.py");
        let script = r#"import json, sys, time

def read_msg():
    content_length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("utf-8", errors="replace").strip()
        if s == "":
            break
        if ":" in s:
            k, v = s.split(":", 1)
            if k.strip().lower() == "content-length":
                content_length = int(v.strip())
    if not content_length:
        return None
    body = sys.stdin.buffer.read(content_length)
    return json.loads(body.decode("utf-8")) if body else None

def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    header = f"Content-Length: {len(data)}\r\n\r\n".encode("ascii")
    sys.stdout.buffer.write(header + data)
    sys.stdout.buffer.flush()

msg = read_msg()
if msg and msg.get("method") == "initialize":
    send_msg({"jsonrpc": "2.0", "id": msg["id"], "result": {"capabilities": {}}})
# Stop reading stdin so a >128 KiB write fills the pipe buffer and stalls.
while True:
    time.sleep(60)
"#;
        std::fs::write(&script_path, script).unwrap();
        let file = dir.join("big.rs");
        // >128 KiB payload to overflow OS pipe buffer (typically 64 KiB on Linux).
        let big_payload = "let x = 1;\n".repeat(16_000);
        assert!(big_payload.len() > 128 * 1024);
        std::fs::write(&file, &big_payload).unwrap();

        let mgr = LazyLspManager::new(
            &dir,
            LspConfig {
                enabled: true,
                startup_timeout: Duration::from_secs(2),
                diagnostic_timeout: Duration::from_millis(120),
                max_diagnostics: 10,
                server_override: Some(vec![
                    "python3".into(),
                    script_path.to_string_lossy().into_owned(),
                ]),
            },
        );
        // First call spawns server and tries to write >128 KiB; must fail fast instead of deadlocking.
        let t0 = Instant::now();
        let diags = mgr.diagnostics_after_write(&file, &big_payload);
        let elapsed = t0.elapsed();
        assert!(diags.is_empty());
        assert!(
            elapsed < Duration::from_secs(2),
            "large write to stalled LSP must time out promptly, took {elapsed:?}"
        );
        assert!(
            mgr.is_unavailable(LspLanguage::Rust),
            "stalled LSP write failure must mark slot Unavailable"
        );

        mgr.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&helper_dir);
    }

    #[cfg(unix)]
    #[test]
    fn lsp_drop_returns_promptly_when_detached_grandchild_holds_stdout() {
        if !python3_available() {
            eprintln!("skipping detached grandchild LSP drop test: python3 not available");
            return;
        }
        let dir = crate::test_support::temp_dir("lsp-setsid-drop");
        crate::trust::trust_workspace_for_test(&dir);
        let helper_dir = crate::test_support::temp_dir("lsp-setsid-helper");
        let grandchild_pid_file = helper_dir.join("grandchild.pid");
        let script_path = helper_dir.join("setsid_lsp.py");
        let script = format!(
            r#"import json, os, sys, time

def read_msg():
    content_length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        s = line.decode("utf-8", errors="replace").strip()
        if s == "":
            break
        if ":" in s:
            k, v = s.split(":", 1)
            if k.strip().lower() == "content-length":
                content_length = int(v.strip())
    if not content_length:
        return None
    body = sys.stdin.buffer.read(content_length)
    return json.loads(body.decode("utf-8")) if body else None

def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    header = f"Content-Length: {{len(data)}}\r\n\r\n".encode("ascii")
    sys.stdout.buffer.write(header + data)
    sys.stdout.buffer.flush()

pid = os.fork()
if pid == 0:
    os.setsid()
    with open({pid_file:?}, "w", encoding="utf-8") as f:
        f.write(str(os.getpid()))
    # Inherit stdout and sleep briefly so parent's process-group kill cannot close stdout.
    time.sleep(3)
    os._exit(0)

msg = read_msg()
if msg and msg.get("method") == "initialize":
    send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": {{"capabilities": {{}}}}}})
while True:
    time.sleep(60)
"#,
            pid_file = grandchild_pid_file.to_string_lossy()
        );
        std::fs::write(&script_path, script).unwrap();
        let file = dir.join("main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let mgr = LazyLspManager::new(
            &dir,
            LspConfig {
                enabled: true,
                startup_timeout: Duration::from_secs(2),
                diagnostic_timeout: Duration::from_millis(50),
                max_diagnostics: 10,
                server_override: Some(vec![
                    "python3".into(),
                    script_path.to_string_lossy().into_owned(),
                ]),
            },
        );
        let _ = mgr.diagnostics_after_write(&file, "fn main() {}\n");

        let t0 = Instant::now();
        drop(mgr);
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "Drop must not block on detached setsid grandchild holding stdout, took {elapsed:?}"
        );

        // Clean up detached grandchild if still running.
        if let Ok(pid_str) = std::fs::read_to_string(&grandchild_pid_file) {
            if let Ok(gpid) = pid_str.trim().parse::<i32>() {
                unsafe {
                    let _ = libc::kill(gpid, libc::SIGKILL);
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&helper_dir);
    }

    #[test]
    fn lsp_proto_strict_crlf_digits_version_uri_and_path_sanitization() {
        // 1. Bare LF header and signed `+2` Content-Length must be rejected.
        let bare_lf = b"Content-Length: 2\n\n{}";
        let mut cursor = std::io::Cursor::new(&bare_lf[..]);
        assert!(read_jsonrpc_message(&mut cursor).is_none());

        let plus_len = b"Content-Length: +2\r\n\r\n{}";
        let mut cursor = std::io::Cursor::new(&plus_len[..]);
        assert!(read_jsonrpc_message(&mut cursor).is_none());

        // 2. publishDiagnostics version: None and Null allowed; string/float/mismatch rejected.
        let expected_uri = "file:///repo/lib.rs";
        let base_diag = json!([{
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
            "severity": 1,
            "message": "boom"
        }]);
        let msg_no_ver = json!({
            "method": "textDocument/publishDiagnostics",
            "params": {"uri": expected_uri, "diagnostics": base_diag}
        });
        assert_eq!(
            parse_publish_diagnostics(&msg_no_ver, expected_uri, 2, 10).map(|v| v.len()),
            Some(1)
        );
        let msg_null_ver = json!({
            "method": "textDocument/publishDiagnostics",
            "params": {"uri": expected_uri, "version": null, "diagnostics": base_diag}
        });
        assert_eq!(
            parse_publish_diagnostics(&msg_null_ver, expected_uri, 2, 10).map(|v| v.len()),
            Some(1)
        );
        let msg_str_ver = json!({
            "method": "textDocument/publishDiagnostics",
            "params": {"uri": expected_uri, "version": "2", "diagnostics": base_diag}
        });
        assert!(parse_publish_diagnostics(&msg_str_ver, expected_uri, 2, 10).is_none());
        let msg_float_ver = json!({
            "method": "textDocument/publishDiagnostics",
            "params": {"uri": expected_uri, "version": 2.0, "diagnostics": base_diag}
        });
        assert!(parse_publish_diagnostics(&msg_float_ver, expected_uri, 2, 10).is_none());

        // 3. Raw fragment '#' or query '?' in file URI must never match percent-encoded filename.
        assert!(!file_uri_matches(
            "file:///repo/a#L1",
            "file:///repo/a%23L1"
        ));
        assert!(!file_uri_matches(
            "file:///repo/a?x=1",
            "file:///repo/a%3Fx%3D1"
        ));
        assert!(file_uri_matches(
            "file:///repo/a%23L1",
            "file:///repo/a%23L1"
        ));

        // 4. format_lsp_diagnostics must sanitize rel_path (ANSI, Bidi, newlines).
        let formatted = format_lsp_diagnostics(
            "src/\x1b[31m\u{202E}evil\npath.rs",
            &[LspDiagnostic {
                line: 1,
                col: 1,
                severity: "error",
                message: "bad".into(),
            }],
        );
        assert_eq!(formatted, "[lsp] src/evil path.rs:1:1 [error]: bad");
    }

    #[test]
    fn lsp_proto_rejects_malformed_percent_encodings_and_strict_jsonrpc_headers() {
        // 1. Malformed percent escapes, truncated escapes, and %00 must return None
        //    (never fall through to pushing literal '%').
        assert!(decode_file_uri_path("file:///repo/foo%ZZ.rs").is_none());
        assert_eq!(
            decode_file_uri_path("file:///repo/foo%25ZZ.rs"),
            Some(b"/repo/foo%ZZ.rs".to_vec())
        );
        assert!(!file_uri_matches(
            "file:///repo/foo%ZZ.rs",
            "file:///repo/foo%25ZZ.rs"
        ));
        assert!(decode_file_uri_path("file:///repo/100%").is_none());
        assert!(decode_file_uri_path("file:///repo/100%2").is_none());
        assert!(decode_file_uri_path("file:///repo/a%00b.rs").is_none());

        // 2. JSON-RPC header strictness: colonless header, whitespace/control in header name,
        //    and non-ASCII-space/tab whitespace (U+00A0, 0x0C) in Content-Length value.
        let colonless = b"X-No-Colon-Header\r\nContent-Length: 2\r\n\r\n{}";
        let mut cursor = std::io::Cursor::new(&colonless[..]);
        assert!(read_jsonrpc_message(&mut cursor).is_none());

        for bad_name in [
            b"Content-Length : 2\r\n\r\n{}".as_slice(),
            b" Content-Length: 2\r\n\r\n{}".as_slice(),
            b"Content\tLength: 2\r\n\r\n{}".as_slice(),
            b": 2\r\n\r\n{}".as_slice(),
            b"X-\x01Bad: 1\r\nContent-Length: 2\r\n\r\n{}".as_slice(),
        ] {
            let mut c = std::io::Cursor::new(bad_name);
            assert!(
                read_jsonrpc_message(&mut c).is_none(),
                "expected None for malformed header name {:?}",
                String::from_utf8_lossy(bad_name)
            );
        }

        let nbsp_before = "Content-Length: \u{00a0}2\r\n\r\n{}".as_bytes();
        let mut c = std::io::Cursor::new(nbsp_before);
        assert!(read_jsonrpc_message(&mut c).is_none());

        let nbsp_after = "Content-Length: 2\u{00a0}\r\n\r\n{}".as_bytes();
        let mut c = std::io::Cursor::new(nbsp_after);
        assert!(read_jsonrpc_message(&mut c).is_none());

        let form_feed = b"Content-Length: \x0c2\r\n\r\n{}";
        let mut c = std::io::Cursor::new(&form_feed[..]);
        assert!(read_jsonrpc_message(&mut c).is_none());

        // Valid ASCII space and tab around Content-Length value must still parse.
        let valid_ows = b"Content-Length: \t2 \t\r\n\r\n{}";
        let mut c = std::io::Cursor::new(&valid_ows[..]);
        assert_eq!(read_jsonrpc_message(&mut c), Some(json!({})));
    }
}
