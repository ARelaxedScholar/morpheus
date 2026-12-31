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

/// One sanitized, 1-based LSP document symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspSymbol {
    pub name: String,
    pub kind: &'static str,
    pub line: u32,
    pub end_line: u32,
    pub col: u32,
    pub depth: u8,
    pub detail: Option<String>,
}

/// One sanitized, 1-based LSP location (definition or reference).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspLocation {
    pub rel_path: String,
    pub line: u32,
    pub col: u32,
    pub is_definition: bool,
    pub preview: Option<String>,
}

/// Summary of an applied atomic `textDocument/rename` workspace edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspRenameResult {
    pub files_modified: Vec<String>,
    pub edits_applied: usize,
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

/// Format document symbols as a compact, indented outline for agents.
pub fn format_lsp_symbols(rel_path: &str, symbols: &[LspSymbol]) -> String {
    let clean_path = sanitize_single_line(rel_path, 256);
    if symbols.is_empty() {
        return format!("LSP symbols ({clean_path}): (none)");
    }
    let mut out = format!("LSP symbols ({clean_path}, {} items):\n", symbols.len());
    for sym in symbols {
        let indent = "  ".repeat(usize::from(sym.depth.min(6)));
        let span = if sym.end_line > sym.line {
            format!("L{}-L{}", sym.line, sym.end_line)
        } else {
            format!("L{}", sym.line)
        };
        if let Some(detail) = sym.detail.as_deref().filter(|d| !d.is_empty()) {
            out.push_str(&format!(
                "{indent}[{}] {} ({}:{}) — {}\n",
                sym.kind, sym.name, span, sym.col, detail
            ));
        } else {
            out.push_str(&format!(
                "{indent}[{}] {} ({}:{})\n",
                sym.kind, sym.name, span, sym.col
            ));
        }
    }
    out.trim_end().to_string()
}

/// Format definitions and references for a symbol query.
pub fn format_lsp_locations(header: &str, locations: &[LspLocation]) -> String {
    let clean_header = sanitize_single_line(header, 256);
    if locations.is_empty() {
        return format!("{clean_header}: (no locations found)");
    }
    let mut out = format!("{clean_header} ({} locations):\n", locations.len());
    for loc in locations {
        let tag = if loc.is_definition { "def" } else { "ref" };
        let clean_path = sanitize_single_line(&loc.rel_path, 256);
        if let Some(preview) = loc.preview.as_deref().filter(|p| !p.is_empty()) {
            out.push_str(&format!(
                "[{tag}] {}:{}:{} | {}\n",
                clean_path, loc.line, loc.col, preview
            ));
        } else {
            out.push_str(&format!(
                "[{tag}] {}:{}:{}\n",
                clean_path, loc.line, loc.col
            ));
        }
    }
    out.trim_end().to_string()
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

/// Decode an RFC 8089 `file://` URI into a filesystem [`PathBuf`].
pub(crate) fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let bytes = decode_file_uri_path(uri)?;
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(OsString::from_vec(bytes)))
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(bytes).ok().map(PathBuf::from)
    }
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
                        "publishDiagnostics": {},
                        "documentSymbol": {
                            "hierarchicalDocumentSymbolSupport": true
                        },
                        "definition": {},
                        "references": {},
                        "rename": {}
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

    fn ensure_document_synced(
        &mut self,
        uri: &str,
        language_id: &str,
        content: &str,
        deadline: Instant,
    ) -> std::result::Result<(), ()> {
        let Some(stdin_ref) = self.stdin.as_mut() else {
            return Err(());
        };
        if let Some(version) = self.opened_versions.get_mut(uri) {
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
            write_jsonrpc_message_with_deadline(stdin_ref, &did_change, deadline).map_err(|_| ())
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
            write_jsonrpc_message_with_deadline(stdin_ref, &did_open, deadline).map_err(|_| ())
        }
    }

    fn send_request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> std::result::Result<Value, LspRequestError> {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let deadline = Instant::now() + timeout;
        let Some(stdin_ref) = self.stdin.as_mut() else {
            return Err(LspRequestError::Transport("LSP stdin closed".into()));
        };
        write_jsonrpc_message_with_deadline(stdin_ref, &req, deadline).map_err(|e| {
            LspRequestError::Transport(format!("failed to send LSP `{method}` request: {e}"))
        })?;

        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            match self.rx.recv_timeout(remaining) {
                Ok(msg) => {
                    if msg.get("id").and_then(Value::as_i64) == Some(id) {
                        if let Some(err) = msg.get("error") {
                            let detail = err
                                .get("message")
                                .and_then(Value::as_str)
                                .map(|s| sanitize_single_line(s, MAX_LSP_MESSAGE_CHARS))
                                .unwrap_or_else(|| "unknown LSP error".into());
                            return Err(LspRequestError::Rpc(format!(
                                "LSP `{method}` error: {detail}"
                            )));
                        }
                        return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(LspRequestError::Transport(format!(
                        "LSP `{method}` timed out after {}ms",
                        timeout.as_millis()
                    )));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(LspRequestError::Transport(format!(
                        "LSP server disconnected during `{method}`"
                    )));
                }
            }
        }
        Err(LspRequestError::Transport(format!(
            "LSP `{method}` timed out after {}ms",
            timeout.as_millis()
        )))
    }
}

enum LspRequestError {
    Rpc(String),
    Transport(String),
}

const MAX_DOCUMENT_SYMBOL_DEPTH: u8 = 16;
const MAX_LSP_LOCATION_ENTRIES: usize = 256;
const MAX_LSP_FILE_BYTES: u64 = 1024 * 1024;
const MAX_WORKSPACE_EDIT_FILES: usize = 64;
const MAX_WORKSPACE_EDIT_TOTAL: usize = 1024;

fn lsp_symbol_kind_str(code: Option<u64>) -> &'static str {
    match code {
        Some(1) => "file",
        Some(2) => "mod",
        Some(3) => "ns",
        Some(4) => "pkg",
        Some(5) => "class",
        Some(6) => "method",
        Some(7) => "prop",
        Some(8) => "field",
        Some(9) => "ctor",
        Some(10) => "enum",
        Some(11) => "iface",
        Some(12) => "fn",
        Some(13) => "var",
        Some(14) => "const",
        Some(22) => "variant",
        Some(23) => "struct",
        Some(24) => "event",
        Some(25) => "op",
        Some(26) => "type",
        _ => "sym",
    }
}

fn parse_document_symbols(result: &Value, max_symbols: usize) -> Vec<LspSymbol> {
    let mut out = Vec::new();
    let Some(items) = result.as_array() else {
        return out;
    };
    fn push_recursive(items: &[Value], depth: u8, max_symbols: usize, out: &mut Vec<LspSymbol>) {
        if depth >= MAX_DOCUMENT_SYMBOL_DEPTH {
            return;
        }
        for item in items {
            if out.len() >= max_symbols {
                return;
            }
            let Some(raw_name) = item.get("name").and_then(Value::as_str) else {
                continue;
            };
            let name = sanitize_single_line(raw_name, 120);
            if name.is_empty() {
                continue;
            }
            let kind = lsp_symbol_kind_str(item.get("kind").and_then(Value::as_u64));
            let range = item
                .get("selectionRange")
                .or_else(|| item.get("range"))
                .or_else(|| item.get("location").and_then(|l| l.get("range")));
            let full_range = item
                .get("range")
                .or_else(|| item.get("location").and_then(|l| l.get("range")));
            let start_line0 = range
                .and_then(|r| r.get("start"))
                .and_then(|s| s.get("line"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let start_col0 = range
                .and_then(|r| r.get("start"))
                .and_then(|s| s.get("character"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let end_line0 = full_range
                .and_then(|r| r.get("end"))
                .and_then(|e| e.get("line"))
                .and_then(Value::as_u64)
                .unwrap_or(start_line0);
            let detail = item
                .get("detail")
                .and_then(Value::as_str)
                .map(|d| sanitize_single_line(d, 100))
                .filter(|d| !d.is_empty());
            out.push(LspSymbol {
                name,
                kind,
                line: (start_line0 as u32).saturating_add(1),
                end_line: (end_line0 as u32).saturating_add(1),
                col: (start_col0 as u32).saturating_add(1),
                depth,
                detail,
            });
            if depth + 1 < MAX_DOCUMENT_SYMBOL_DEPTH {
                if let Some(children) = item.get("children").and_then(Value::as_array) {
                    push_recursive(children, depth + 1, max_symbols, out);
                }
            }
        }
    }
    push_recursive(items, 0, max_symbols, &mut out);
    out
}

fn parse_location_entries(result: &Value) -> Vec<(String, u32, u32)> {
    let mut raw_entries = Vec::new();
    let extract_one = |obj: &Value| -> Option<(String, u32, u32)> {
        // Location: { uri, range: { start: { line, character } } }
        // LocationLink: { targetUri, targetSelectionRange | targetRange }
        let uri = obj
            .get("uri")
            .or_else(|| obj.get("targetUri"))
            .and_then(Value::as_str)?;
        let range = obj
            .get("range")
            .or_else(|| obj.get("targetSelectionRange"))
            .or_else(|| obj.get("targetRange"))?;
        let start = range.get("start")?;
        let line0 = start.get("line").and_then(Value::as_u64)? as u32;
        let col0 = start.get("character").and_then(Value::as_u64).unwrap_or(0) as u32;
        Some((
            uri.to_string(),
            line0.saturating_add(1),
            col0.saturating_add(1),
        ))
    };
    if let Some(arr) = result.as_array() {
        for item in arr {
            if raw_entries.len() >= MAX_LSP_LOCATION_ENTRIES {
                break;
            }
            if let Some(loc) = extract_one(item) {
                raw_entries.push(loc);
            }
        }
    } else if result.is_object() {
        if let Some(loc) = extract_one(result) {
            raw_entries.push(loc);
        }
    }
    raw_entries
}

/// Raw LSP 0-based text edit `(start_line, start_utf16_col, end_line, end_utf16_col, new_text)`.
type RawLspEdit = (u32, u32, u32, u32, String);

fn parse_text_edit(obj: &Value) -> Option<RawLspEdit> {
    let range = obj.get("range")?;
    let start = range.get("start")?;
    let end = range.get("end")?;
    let sl = start.get("line").and_then(Value::as_u64)? as u32;
    let sc = start.get("character").and_then(Value::as_u64)? as u32;
    let el = end.get("line").and_then(Value::as_u64)? as u32;
    let ec = end.get("character").and_then(Value::as_u64)? as u32;
    let new_text = obj.get("newText").and_then(Value::as_str)?.to_string();
    Some((sl, sc, el, ec, new_text))
}

fn parse_workspace_edit(
    result: &Value,
) -> std::result::Result<HashMap<String, Vec<RawLspEdit>>, String> {
    if result.is_null() {
        return Err("LSP rename returned no edits".into());
    }
    let mut by_uri: HashMap<String, Vec<RawLspEdit>> = HashMap::new();
    let mut total_edits: usize = 0;
    if let Some(doc_changes) = result.get("documentChanges").and_then(Value::as_array) {
        for item in doc_changes {
            if item.get("kind").is_some() {
                return Err(
                    "LSP rename requested unsupported file create/rename/delete operation".into(),
                );
            }
            let Some(uri) = item
                .get("textDocument")
                .and_then(|td| td.get("uri"))
                .and_then(Value::as_str)
            else {
                return Err("malformed LSP WorkspaceEdit documentChanges entry".into());
            };
            let Some(edits) = item.get("edits").and_then(Value::as_array) else {
                return Err("malformed LSP WorkspaceEdit edits array".into());
            };
            if !by_uri.contains_key(uri) && by_uri.len() >= MAX_WORKSPACE_EDIT_FILES {
                return Err(format!(
                    "LSP WorkspaceEdit exceeds {MAX_WORKSPACE_EDIT_FILES} file limit"
                ));
            }
            let bucket = by_uri.entry(uri.to_string()).or_default();
            for edit in edits {
                total_edits += 1;
                if total_edits > MAX_WORKSPACE_EDIT_TOTAL {
                    return Err(format!(
                        "LSP WorkspaceEdit exceeds {MAX_WORKSPACE_EDIT_TOTAL} total edit limit"
                    ));
                }
                let parsed = parse_text_edit(edit)
                    .ok_or_else(|| "malformed TextEdit in LSP WorkspaceEdit".to_string())?;
                bucket.push(parsed);
            }
        }
    } else if let Some(changes) = result.get("changes").and_then(Value::as_object) {
        for (uri, edits_val) in changes {
            let Some(edits) = edits_val.as_array() else {
                return Err("malformed LSP WorkspaceEdit changes entry".into());
            };
            if !by_uri.contains_key(uri) && by_uri.len() >= MAX_WORKSPACE_EDIT_FILES {
                return Err(format!(
                    "LSP WorkspaceEdit exceeds {MAX_WORKSPACE_EDIT_FILES} file limit"
                ));
            }
            let bucket = by_uri.entry(uri.clone()).or_default();
            for edit in edits {
                total_edits += 1;
                if total_edits > MAX_WORKSPACE_EDIT_TOTAL {
                    return Err(format!(
                        "LSP WorkspaceEdit exceeds {MAX_WORKSPACE_EDIT_TOTAL} total edit limit"
                    ));
                }
                let parsed = parse_text_edit(edit)
                    .ok_or_else(|| "malformed TextEdit in LSP WorkspaceEdit".to_string())?;
                bucket.push(parsed);
            }
        }
    }
    if by_uri.is_empty() {
        return Err("LSP rename returned an empty WorkspaceEdit".into());
    }
    Ok(by_uri)
}

fn utf16_col_to_byte_offset(line: &str, utf16_col: usize) -> std::result::Result<usize, String> {
    let mut units = 0usize;
    for (byte_idx, ch) in line.char_indices() {
        if units == utf16_col {
            return Ok(byte_idx);
        }
        if units > utf16_col {
            return Err(format!(
                "LSP UTF-16 column {utf16_col} falls inside a UTF-16 surrogate pair"
            ));
        }
        units += ch.len_utf16();
    }
    if units == utf16_col {
        Ok(line.len())
    } else {
        Err(format!(
            "LSP UTF-16 column {utf16_col} exceeds line length ({units} UTF-16 code units)"
        ))
    }
}

fn line_col_to_byte_offset(
    source: &str,
    line_starts: &[usize],
    line0: u32,
    utf16_col: u32,
) -> std::result::Result<usize, String> {
    let idx = line0 as usize;
    if idx >= line_starts.len() {
        return Err(format!(
            "LSP line {line0} is out of bounds (file has {} line entries)",
            line_starts.len()
        ));
    }
    let start = line_starts[idx];
    let raw_end = if idx + 1 < line_starts.len() {
        line_starts[idx + 1]
    } else {
        source.len()
    };
    let line_slice = &source[start..raw_end];
    let trimmed = line_slice.trim_end_matches(['\r', '\n']);
    let col_bytes = utf16_col_to_byte_offset(trimmed, utf16_col as usize)?;
    Ok(start + col_bytes)
}

pub(crate) fn apply_lsp_text_edits(
    source: &str,
    edits: &[RawLspEdit],
) -> std::result::Result<String, String> {
    if source.len() as u64 > MAX_LSP_FILE_BYTES {
        return Err("LSP edit target exceeds 1 MiB cap".into());
    }
    let mut line_starts = vec![0usize];
    for (idx, b) in source.bytes().enumerate() {
        if b == b'\n' {
            line_starts.push(idx + 1);
        }
    }

    let mut byte_edits: Vec<(usize, usize, &str)> = Vec::with_capacity(edits.len());
    for (sl, sc, el, ec, new_text) in edits {
        let start_b = line_col_to_byte_offset(source, &line_starts, *sl, *sc)?;
        let end_b = line_col_to_byte_offset(source, &line_starts, *el, *ec)?;
        if start_b > end_b || !source.is_char_boundary(start_b) || !source.is_char_boundary(end_b) {
            return Err("LSP TextEdit has inverted or invalid byte range".into());
        }
        byte_edits.push((start_b, end_b, new_text.as_str()));
    }

    byte_edits.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    for pair in byte_edits.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err("LSP WorkspaceEdit contains overlapping TextEdits".into());
        }
    }

    let mut final_len = source.len() as u64;
    for &(start_b, end_b, new_text) in &byte_edits {
        let removed = (end_b - start_b) as u64;
        let added = new_text.len() as u64;
        final_len = final_len.saturating_sub(removed).saturating_add(added);
        if final_len > MAX_LSP_FILE_BYTES {
            return Err("LSP edit result exceeds 1 MiB post-edit size cap".into());
        }
    }

    let mut updated = source.to_string();
    for (start_b, end_b, new_text) in byte_edits.into_iter().rev() {
        updated.replace_range(start_b..end_b, new_text);
    }
    Ok(updated)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TargetFileSnapshot {
    len: u64,
    mtime_nanos: u128,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl TargetFileSnapshot {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        let mtime_nanos = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        #[cfg(unix)]
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt as _;
            (meta.dev(), meta.ino())
        };
        Self {
            len: meta.len(),
            mtime_nanos,
            #[cfg(unix)]
            dev,
            #[cfg(unix)]
            ino,
        }
    }
}

fn atomic_write_preserving_perms(
    workspace_root: &Path,
    path: &Path,
    content: &str,
    expected: Option<TargetFileSnapshot>,
) -> std::io::Result<()> {
    let existing_meta = std::fs::symlink_metadata(path)?;
    if existing_meta.file_type().is_symlink() || !existing_meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to write non-regular or symlink target",
        ));
    }
    let existing_perms = existing_meta.permissions();
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no parent")
    })?;
    let canon_parent = std::fs::canonicalize(parent)?;
    if !canon_parent.starts_with(workspace_root) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to write outside workspace root",
        ));
    }
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let pid = std::process::id();
    let mut tmp_path = None;
    let mut tmp_file = None;
    for attempt in 0..8u32 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let candidate = parent.join(format!(
            ".{file_name}.morpheus-lsp-{pid}-{nanos}-{attempt}.tmp"
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => {
                tmp_path = Some(candidate);
                tmp_file = Some(file);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let (tmp_path, mut tmp_file) = match (tmp_path, tmp_file) {
        (Some(p), Some(f)) => (p, f),
        _ => {
            return Err(std::io::Error::other(
                "failed to allocate temporary file for LSP rename",
            ));
        }
    };
    let write_res = (|| -> std::io::Result<()> {
        tmp_file.write_all(content.as_bytes())?;
        tmp_file.set_permissions(existing_perms)?;
        drop(tmp_file);
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    let canon_parent_now = match std::fs::canonicalize(parent) {
        Ok(p) => p,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
    };
    if !canon_parent_now.starts_with(workspace_root) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "parent directory escaped workspace root before rename",
        ));
    }
    let current_meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
    };
    if current_meta.file_type().is_symlink() || !current_meta.is_file() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to rename over symlink or non-regular target",
        ));
    }
    if let Some(exp) = expected {
        if TargetFileSnapshot::from_metadata(&current_meta) != exp {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(std::io::Error::other(
                "target file changed concurrently before atomic rename",
            ));
        }
    }
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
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

    fn request_timeout(&self) -> Duration {
        self.config
            .startup_timeout
            .max(self.config.diagnostic_timeout)
    }

    fn prepare_file(
        &self,
        file_path: &Path,
    ) -> std::result::Result<(LspLanguage, PathBuf, String, String), String> {
        if !self.config.enabled {
            return Err("LSP is disabled (enable `lsp.enabled = true` or pass `--lsp`)".into());
        }
        if !crate::trust::is_workspace_trusted(&self.workspace_root) {
            return Err(
                "workspace is not trusted for spawning language servers (run `morpheus trust`)"
                    .into(),
            );
        }
        let lang = LspLanguage::from_path(file_path)
            .ok_or_else(|| format!("unsupported LSP file type: {}", file_path.display()))?;
        let canonical = std::fs::canonicalize(file_path)
            .map_err(|e| format!("failed to resolve {}: {e}", file_path.display()))?;
        if !canonical.starts_with(&self.workspace_root) {
            return Err("path escapes workspace root".into());
        }
        let meta = std::fs::metadata(&canonical)
            .map_err(|e| format!("failed to stat {}: {e}", file_path.display()))?;
        if !meta.is_file() {
            return Err("LSP target is not a regular file".into());
        }
        if meta.len() > MAX_LSP_FILE_BYTES {
            return Err("file exceeds 1 MiB LSP sync cap".into());
        }
        let content = std::fs::read_to_string(&canonical)
            .map_err(|e| format!("failed to read {}: {e}", file_path.display()))?;
        let uri = path_to_file_uri(&canonical);
        Ok((lang, canonical, uri, content))
    }

    /// Query hierarchical or flat `textDocument/documentSymbol` for a file inside the workspace.
    pub fn document_symbols(
        &self,
        file_path: &Path,
    ) -> std::result::Result<Vec<LspSymbol>, String> {
        let (lang, _canonical, uri, content) = self.prepare_file(file_path)?;
        let timeout = self.request_timeout();
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slots.entry(lang).or_insert_with(|| {
            match LspClient::spawn(lang, &self.workspace_root, &self.config) {
                Ok(client) => ServerSlot::Ready(client),
                Err(_) => ServerSlot::Unavailable,
            }
        });
        let result = match slots.get_mut(&lang) {
            Some(ServerSlot::Ready(client)) => {
                let deadline = Instant::now() + timeout;
                if client
                    .ensure_document_synced(&uri, lang.language_id(), &content, deadline)
                    .is_err()
                {
                    slots.insert(lang, ServerSlot::Unavailable);
                    return Err("failed to sync document to LSP server".into());
                }
                client.send_request(
                    "textDocument/documentSymbol",
                    json!({ "textDocument": { "uri": uri } }),
                    timeout,
                )
            }
            _ => return Err(format!("LSP server unavailable for {}", lang.language_id())),
        };
        match result {
            Ok(val) => Ok(parse_document_symbols(&val, 256)),
            Err(LspRequestError::Rpc(err)) => Err(err),
            Err(LspRequestError::Transport(err)) => {
                slots.remove(&lang);
                Err(err)
            }
        }
    }

    /// Query `textDocument/definition` (optional) and `textDocument/references` at a 1-based `(line, col)`.
    pub fn references(
        &self,
        file_path: &Path,
        line: u32,
        col: u32,
        include_definition: bool,
    ) -> std::result::Result<Vec<LspLocation>, String> {
        let (lang, _canonical, uri, content) = self.prepare_file(file_path)?;
        let timeout = self.request_timeout();
        let line0 = line.saturating_sub(1);
        let col0 = col.saturating_sub(1);

        let (def_entries, ref_entries) = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slots.entry(lang).or_insert_with(|| {
                match LspClient::spawn(lang, &self.workspace_root, &self.config) {
                    Ok(client) => ServerSlot::Ready(client),
                    Err(_) => ServerSlot::Unavailable,
                }
            });
            let Some(ServerSlot::Ready(client)) = slots.get_mut(&lang) else {
                return Err(format!("LSP server unavailable for {}", lang.language_id()));
            };
            let deadline = Instant::now() + timeout;
            if client
                .ensure_document_synced(&uri, lang.language_id(), &content, deadline)
                .is_err()
            {
                slots.remove(&lang);
                return Err("failed to sync document to LSP server".into());
            }
            let defs = if include_definition {
                match client.send_request(
                    "textDocument/definition",
                    json!({
                        "textDocument": { "uri": uri },
                        "position": { "line": line0, "character": col0 }
                    }),
                    timeout,
                ) {
                    Ok(v) => parse_location_entries(&v),
                    Err(LspRequestError::Rpc(_)) => Vec::new(),
                    Err(LspRequestError::Transport(err)) => {
                        slots.remove(&lang);
                        return Err(err);
                    }
                }
            } else {
                Vec::new()
            };
            let refs = match client.send_request(
                "textDocument/references",
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": line0, "character": col0 },
                    "context": { "includeDeclaration": true }
                }),
                timeout,
            ) {
                Ok(v) => parse_location_entries(&v),
                Err(LspRequestError::Rpc(err)) => return Err(err),
                Err(LspRequestError::Transport(err)) => {
                    slots.remove(&lang);
                    return Err(err);
                }
            };
            (defs, refs)
        };

        let mut seen: HashMap<(String, u32, u32), usize> = HashMap::new();
        let mut line_cache: HashMap<PathBuf, Vec<String>> = HashMap::new();
        let mut out: Vec<LspLocation> = Vec::new();

        let mut push_loc = |raw_uri: String, loc_line: u32, loc_col: u32, is_def: bool| -> bool {
            let Some(path) = file_uri_to_path(&raw_uri) else {
                return true;
            };
            let Ok(canonical) = std::fs::canonicalize(&path) else {
                return true;
            };
            if !canonical.starts_with(&self.workspace_root) {
                return true;
            }
            let rel_path = canonical
                .strip_prefix(&self.workspace_root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| canonical.to_string_lossy().into_owned());
            let key = (rel_path.clone(), loc_line, loc_col);
            if let Some(&idx) = seen.get(&key) {
                if is_def {
                    out[idx].is_definition = true;
                }
                return true;
            }
            if out.len() >= 80 {
                return false;
            }
            let preview = line_cache
                .entry(canonical.clone())
                .or_insert_with(|| {
                    std::fs::metadata(&canonical)
                        .ok()
                        .filter(|m| m.is_file() && m.len() <= MAX_LSP_FILE_BYTES)
                        .and_then(|_| std::fs::read_to_string(&canonical).ok())
                        .map(|s| s.lines().map(str::to_string).collect())
                        .unwrap_or_default()
                })
                .get(loc_line.saturating_sub(1) as usize)
                .map(|l| sanitize_single_line(l.trim(), 120))
                .filter(|s| !s.is_empty());
            seen.insert(key, out.len());
            out.push(LspLocation {
                rel_path,
                line: loc_line,
                col: loc_col,
                is_definition: is_def,
                preview,
            });
            out.len() < 80
        };

        for (u, l, c) in def_entries {
            if !push_loc(u, l, c, true) {
                break;
            }
        }
        for (u, l, c) in ref_entries {
            if !push_loc(u, l, c, false) {
                break;
            }
        }
        Ok(out)
    }

    /// Perform an atomic, workspace-contained `textDocument/rename` at a 1-based `(line, col)`.
    ///
    /// Fail-closed: if ANY target file in the returned `WorkspaceEdit` escapes
    /// `self.workspace_root`, is a symlink, or fails edit validation, ZERO files
    /// are modified.
    pub fn rename_symbol(
        &self,
        file_path: &Path,
        line: u32,
        col: u32,
        new_name: &str,
    ) -> std::result::Result<LspRenameResult, String> {
        let trimmed = new_name.trim();
        if trimmed.is_empty()
            || trimmed.len() > 128
            || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("invalid rename identifier: must be non-empty without whitespace or control characters".into());
        }
        let (lang, _canonical, uri, content) = self.prepare_file(file_path)?;
        let timeout = self.request_timeout();
        let line0 = line.saturating_sub(1);
        let col0 = col.saturating_sub(1);

        let workspace_edit_val = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slots.entry(lang).or_insert_with(|| {
                match LspClient::spawn(lang, &self.workspace_root, &self.config) {
                    Ok(client) => ServerSlot::Ready(client),
                    Err(_) => ServerSlot::Unavailable,
                }
            });
            let Some(ServerSlot::Ready(client)) = slots.get_mut(&lang) else {
                return Err(format!("LSP server unavailable for {}", lang.language_id()));
            };
            let deadline = Instant::now() + timeout;
            if client
                .ensure_document_synced(&uri, lang.language_id(), &content, deadline)
                .is_err()
            {
                slots.remove(&lang);
                return Err("failed to sync document to LSP server".into());
            }
            match client.send_request(
                "textDocument/rename",
                json!({
                    "textDocument": { "uri": uri },
                    "position": { "line": line0, "character": col0 },
                    "newName": trimmed
                }),
                timeout,
            ) {
                Ok(val) => val,
                Err(LspRequestError::Rpc(err)) => return Err(err),
                Err(LspRequestError::Transport(err)) => {
                    slots.remove(&lang);
                    return Err(err);
                }
            }
        };

        let edits_by_uri = parse_workspace_edit(&workspace_edit_val)?;
        // Phase 1a: Resolve every target URI to canonical PathBuf and merge edits by canonical path.
        let mut merged_by_canonical: std::collections::BTreeMap<PathBuf, Vec<RawLspEdit>> =
            std::collections::BTreeMap::new();
        for (target_uri, edits) in edits_by_uri {
            if edits.is_empty() {
                continue;
            }
            let raw_path = file_uri_to_path(&target_uri)
                .ok_or_else(|| format!("refusing invalid LSP URI: {target_uri}"))?;
            if std::fs::symlink_metadata(&raw_path)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                return Err(format!(
                    "refusing to rename through symlink target: {}",
                    raw_path.display()
                ));
            }
            let canonical = std::fs::canonicalize(&raw_path).map_err(|e| {
                format!(
                    "failed to resolve rename target {}: {e}",
                    raw_path.display()
                )
            })?;
            if !canonical.starts_with(&self.workspace_root) {
                return Err(format!(
                    "refusing LSP rename outside workspace root: {}",
                    canonical.display()
                ));
            }
            merged_by_canonical
                .entry(canonical)
                .or_default()
                .extend(edits);
        }

        // Phase 1b: Validate every canonical file's metadata/size and compute every updated file in memory.
        struct PreparedRename {
            canonical: PathBuf,
            rel: String,
            canonical_uri: String,
            original: String,
            updated: String,
            edit_count: usize,
            snapshot: TargetFileSnapshot,
        }
        let mut prepared: Vec<PreparedRename> = Vec::with_capacity(merged_by_canonical.len());
        for (canonical, edits) in merged_by_canonical {
            let meta = std::fs::symlink_metadata(&canonical)
                .map_err(|e| format!("failed to stat {}: {e}", canonical.display()))?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(format!(
                    "refusing to rename non-regular or symlink target: {}",
                    canonical.display()
                ));
            }
            if meta.len() > MAX_LSP_FILE_BYTES {
                return Err(format!(
                    "refusing LSP rename on file exceeding 1 MiB cap: {}",
                    canonical.display()
                ));
            }
            let snapshot = TargetFileSnapshot::from_metadata(&meta);
            let original = std::fs::read_to_string(&canonical)
                .map_err(|e| format!("failed to read {}: {e}", canonical.display()))?;
            let updated = apply_lsp_text_edits(&original, &edits)?;
            let rel = canonical
                .strip_prefix(&self.workspace_root)
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| canonical.to_string_lossy().into_owned());
            let canonical_uri = path_to_file_uri(&canonical);
            prepared.push(PreparedRename {
                canonical,
                rel,
                canonical_uri,
                original,
                updated,
                edit_count: edits.len(),
                snapshot,
            });
        }

        if prepared.is_empty() {
            return Err("LSP rename produced zero text edits".into());
        }
        prepared.sort_by(|a, b| a.rel.cmp(&b.rel));

        // Phase 2: Write validated files atomically, rolling back prior writes on mid-batch failure.
        let mut files_modified = Vec::with_capacity(prepared.len());
        let mut written_indices: Vec<usize> = Vec::with_capacity(prepared.len());
        let mut edits_applied = 0usize;
        for (idx, item) in prepared.iter().enumerate() {
            if let Err(e) = atomic_write_preserving_perms(
                &self.workspace_root,
                &item.canonical,
                &item.updated,
                Some(item.snapshot),
            ) {
                for prev_idx in written_indices.into_iter().rev() {
                    let prev = &prepared[prev_idx];
                    let _ = atomic_write_preserving_perms(
                        &self.workspace_root,
                        &prev.canonical,
                        &prev.original,
                        None,
                    );
                }
                return Err(format!("failed to write {}: {e}", item.rel));
            }
            written_indices.push(idx);
            files_modified.push(item.rel.clone());
            edits_applied += item.edit_count;
        }

        // Phase 3: Best-effort sync updated files back to the LSP server.
        if let Ok(mut slots) = self.slots.lock() {
            if let Some(ServerSlot::Ready(client)) = slots.get_mut(&lang) {
                let deadline = Instant::now() + timeout;
                for item in &prepared {
                    let _ = client.ensure_document_synced(
                        &item.canonical_uri,
                        lang.language_id(),
                        &item.updated,
                        deadline,
                    );
                }
            }
        }

        Ok(LspRenameResult {
            files_modified,
            edits_applied,
        })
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

    #[test]
    fn lsp_text_edits_handle_utf16_reverse_order_and_reject_overlap() {
        let src = "let café = old_name;\nlet b = old_name + 1;\n";
        // Line 0: "let café = old_name;" -> 'é' is 1 UTF-16 unit (2 UTF-8 bytes)
        // UTF-16 cols: l(0)e(1)t(2) (3)c(4)a(5)f(6)é(7) (8)=(9) (10)o(11)..e(19)
        let edits = vec![
            (0, 11, 0, 19, "new_name".to_string()),
            (1, 8, 1, 16, "new_name".to_string()),
        ];
        let out = apply_lsp_text_edits(src, &edits).unwrap();
        assert_eq!(out, "let café = new_name;\nlet b = new_name + 1;\n");

        // Overlapping edits must fail closed.
        let overlap = vec![(0, 0, 0, 5, "x".to_string()), (0, 4, 0, 8, "y".to_string())];
        assert!(apply_lsp_text_edits(src, &overlap).is_err());
    }

    #[test]
    fn lsp_symbols_references_and_fail_closed_atomic_rename() {
        if !python3_available() {
            eprintln!("skipping mock stdio LSP symbol ops test: python3 not available");
            return;
        }
        let dir = crate::test_support::temp_dir("lsp-symops");
        crate::trust::trust_workspace_for_test(&dir);
        let outside_dir = crate::test_support::temp_dir("lsp-symops-outside");
        let outside_file = outside_dir.join("secret.rs");
        std::fs::write(&outside_file, "fn secret() {}\n").unwrap();

        let file_a = dir.join("a.rs");
        let file_b = dir.join("b.rs");
        std::fs::write(&file_a, "pub fn old_fn() -> i32 { 1 }\n").unwrap();
        std::fs::write(&file_b, "fn caller() -> i32 { crate::old_fn() }\n").unwrap();

        let script_path = outside_dir.join("mock_sym_lsp.py");
        let outside_uri = path_to_file_uri(&std::fs::canonicalize(&outside_file).unwrap());
        let file_a_uri = path_to_file_uri(&std::fs::canonicalize(&file_a).unwrap());
        let file_b_uri = path_to_file_uri(&std::fs::canonicalize(&file_b).unwrap());
        let script = format!(
            r#"import json, sys

def read_msg():
    cl = None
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
                cl = int(v.strip())
    if not cl:
        return None
    body = sys.stdin.buffer.read(cl)
    return json.loads(body.decode("utf-8")) if body else None

def send_msg(obj):
    data = json.dumps(obj).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {{len(data)}}\r\n\r\n".encode("ascii") + data)
    sys.stdout.buffer.flush()

while True:
    msg = read_msg()
    if msg is None:
        break
    m = msg.get("method")
    if m == "initialize":
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": {{"capabilities": {{}}}}}})
    elif m == "textDocument/documentSymbol":
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": [
            {{
                "name": "old_fn",
                "kind": 12,
                "detail": "fn() -> i32",
                "range": {{"start": {{"line": 0, "character": 0}}, "end": {{"line": 0, "character": 28}}}},
                "selectionRange": {{"start": {{"line": 0, "character": 7}}, "end": {{"line": 0, "character": 13}}}},
                "children": []
            }}
        ]}})
    elif m == "textDocument/definition":
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": [
            {{"uri": {file_a_uri:?}, "range": {{"start": {{"line": 0, "character": 7}}, "end": {{"line": 0, "character": 13}}}}}}
        ]}})
    elif m == "textDocument/references":
        send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": [
            {{"uri": {file_a_uri:?}, "range": {{"start": {{"line": 0, "character": 7}}, "end": {{"line": 0, "character": 13}}}}}},
            {{"uri": {file_b_uri:?}, "range": {{"start": {{"line": 0, "character": 28}}, "end": {{"line": 0, "character": 34}}}}}},
            {{"uri": {outside_uri:?}, "range": {{"start": {{"line": 0, "character": 3}}, "end": {{"line": 0, "character": 9}}}}}}
        ]}})
    elif m == "textDocument/rename":
        new_name = msg["params"]["newName"]
        if new_name == "escape_attack":
            send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": {{
                "changes": {{
                    {file_a_uri:?}: [{{"range": {{"start": {{"line": 0, "character": 7}}, "end": {{"line": 0, "character": 13}}}}, "newText": new_name}}],
                    {outside_uri:?}: [{{"range": {{"start": {{"line": 0, "character": 3}}, "end": {{"line": 0, "character": 9}}}}, "newText": "pwned"}}]
                }}
            }}}})
        else:
            send_msg({{"jsonrpc": "2.0", "id": msg["id"], "result": {{
                "changes": {{
                    {file_a_uri:?}: [{{"range": {{"start": {{"line": 0, "character": 7}}, "end": {{"line": 0, "character": 13}}}}, "newText": new_name}}],
                    {file_b_uri:?}: [{{"range": {{"start": {{"line": 0, "character": 28}}, "end": {{"line": 0, "character": 34}}}}, "newText": new_name}}]
                }}
            }}}})
"#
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

        let syms = mgr.document_symbols(&file_a).unwrap();
        assert_eq!(syms.len(), 1);
        assert_eq!(syms[0].name, "old_fn");
        assert_eq!(syms[0].kind, "fn");
        assert_eq!(syms[0].line, 1);
        assert_eq!(syms[0].col, 8);

        // References must filter out the outside-workspace URI.
        let refs = mgr.references(&file_a, 1, 8, true).unwrap();
        assert_eq!(refs.len(), 2);
        assert!(refs.iter().any(|r| r.rel_path == "a.rs" && r.is_definition));
        assert!(refs
            .iter()
            .any(|r| r.rel_path == "b.rs" && !r.is_definition));

        // Escape attack in WorkspaceEdit must fail closed and modify ZERO files.
        let err = mgr
            .rename_symbol(&file_a, 1, 8, "escape_attack")
            .unwrap_err();
        assert!(err.contains("outside workspace root"), "got: {err}");
        assert_eq!(
            std::fs::read_to_string(&file_a).unwrap(),
            "pub fn old_fn() -> i32 { 1 }\n"
        );
        assert_eq!(
            std::fs::read_to_string(&outside_file).unwrap(),
            "fn secret() {}\n"
        );

        // Clean rename updates both workspace files atomically.
        let res = mgr.rename_symbol(&file_a, 1, 8, "new_fn").unwrap();
        assert_eq!(res.files_modified, vec!["a.rs", "b.rs"]);
        assert_eq!(res.edits_applied, 2);
        assert_eq!(
            std::fs::read_to_string(&file_a).unwrap(),
            "pub fn new_fn() -> i32 { 1 }\n"
        );
        assert_eq!(
            std::fs::read_to_string(&file_b).unwrap(),
            "fn caller() -> i32 { crate::new_fn() }\n"
        );
    }

    #[test]
    fn lsp_audit_bounds_recursion_utf16_sanitization_and_snapshot() {
        // 1. parse_document_symbols caps recursion depth at < 16.
        let mut node = json!({
            "name": "leaf",
            "kind": 12,
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
            "selectionRange": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}
        });
        for d in (0..25).rev() {
            node = json!({
                "name": format!("lvl_{d}"),
                "kind": 2,
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                "selectionRange": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                "children": [node]
            });
        }
        let syms = parse_document_symbols(&json!([node]), 256);
        assert_eq!(syms.len(), 16);
        assert!(syms.iter().all(|s| s.depth < 16));

        // 2. parse_location_entries caps at MAX_LSP_LOCATION_ENTRIES.
        let many_locs: Vec<Value> = (0..400)
            .map(|i| {
                json!({
                    "uri": "file:///tmp/a.rs",
                    "range": {"start": {"line": i, "character": 0}, "end": {"line": i, "character": 1}}
                })
            })
            .collect();
        assert_eq!(
            parse_location_entries(&Value::Array(many_locs)).len(),
            MAX_LSP_LOCATION_ENTRIES
        );

        // 3. parse_workspace_edit enforces <= 64 files and <= 1024 edits.
        let mut too_many_files = serde_json::Map::new();
        for i in 0..65 {
            too_many_files.insert(
                format!("file:///tmp/f{i}.rs"),
                json!([{
                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                    "newText": "x"
                }]),
            );
        }
        let err = parse_workspace_edit(&json!({"changes": too_many_files})).unwrap_err();
        assert!(err.contains("64 file limit"), "{err}");

        let too_many_edits: Vec<Value> = (0..1025)
            .map(|_| {
                json!({
                    "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
                    "newText": "a"
                })
            })
            .collect();
        let err = parse_workspace_edit(&json!({
            "changes": { "file:///tmp/f0.rs": too_many_edits }
        }))
        .unwrap_err();
        assert!(err.contains("1024 total edit limit"), "{err}");

        // 4. apply_lsp_text_edits fails closed on out-of-bounds line/col, mid-surrogate UTF-16, and >1 MiB post-edit.
        assert!(apply_lsp_text_edits("abc\n", &[(5, 0, 5, 1, "x".into())]).is_err());
        assert!(apply_lsp_text_edits("abc\n", &[(0, 99, 0, 100, "x".into())]).is_err());
        // '😀' is 2 UTF-16 code units; col 1 is mid-surrogate.
        assert!(apply_lsp_text_edits("😀x\n", &[(0, 1, 0, 2, "y".into())]).is_err());
        let big = "a".repeat((MAX_LSP_FILE_BYTES as usize) + 10);
        assert!(apply_lsp_text_edits("x", &[(0, 0, 0, 1, big)]).is_err());

        // 5. format_lsp_locations sanitizes rel_path.
        let formatted = format_lsp_locations(
            "refs",
            &[LspLocation {
                rel_path: "src/\x1b[31mevil\n.rs".into(),
                line: 1,
                col: 1,
                is_definition: true,
                preview: None,
            }],
        );
        assert!(!formatted.contains('\x1b'));
        assert!(!formatted.contains("evil\n.rs"));

        // 6. atomic_write_preserving_perms rejects concurrent file modification.
        let dir = crate::test_support::temp_dir("lsp-atomic-snap");
        let canon_dir = std::fs::canonicalize(&dir).unwrap();
        let target = canon_dir.join("t.rs");
        std::fs::write(&target, "v1\n").unwrap();
        let snap = TargetFileSnapshot::from_metadata(&std::fs::symlink_metadata(&target).unwrap());
        std::fs::write(&target, "v2-changed-concurrently\n").unwrap();
        let err =
            atomic_write_preserving_perms(&canon_dir, &target, "v3\n", Some(snap)).unwrap_err();
        assert!(
            err.to_string().contains("changed concurrently"),
            "unexpected error: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "v2-changed-concurrently\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
