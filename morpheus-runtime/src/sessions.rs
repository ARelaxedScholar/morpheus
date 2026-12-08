//! Universal session discovery and `/resume` support.
//!
//! Morpheus can pick up two kinds of history:
//!
//! * its own per-tab sight ledgers in `<workspace>/logs/<host>-<tab>.jsonl`;
//! * pre-existing sessions written by foreign harnesses (`pi`, `claude`,
//!   `codex`, `reasonix`, `agy`) before Morpheus was ever installed.
//!
//! Foreign session files are opened **read-only** and are never modified. Only
//! the text the user actually typed is carried forward, verbatim, so the real
//! intent and rules survive into the next harness.

use crate::engine::MorpheusEngine;
use crate::error::Result;
use crate::handoff::HandoffPacket;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// At most this many sessions are returned by the convenience
/// [`discover_resumable_sessions`] wrapper. The streaming variant has no cap,
/// so every session is reachable as the user scrolls.
const COLLECTED_SESSION_LIMIT: usize = 200;

/// How many bytes of a session file are inspected when building a picker row.
/// Titles come from the head of the file, never from a full read.
const HEAD_PREVIEW_BYTES: u64 = 16 * 1024;

/// Session files larger than this are not read end-to-end when resuming; only
/// a bounded tail is inspected.
const MAX_FULL_INTENT_READ_BYTES: u64 = 2 * 1024 * 1024;

/// Tail window used for session files above [`MAX_FULL_INTENT_READ_BYTES`].
const INTENT_TAIL_BYTES: u64 = 1024 * 1024;

/// How many trailing user messages are carried into a handoff packet.
const MAX_USER_MESSAGES: usize = 6;

/// Approximate character budget for a verbatim intent packet.
const MAX_INTENT_CHARS: usize = 2000;

/// Longest title preview shown in a pane or session picker.
const MAX_TITLE_CHARS: usize = 160;

/// Where a resumable session came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionSource {
    MorpheusTab,
    Pi,
    Claude,
    Codex,
    Reasonix,
    Agy,
}

impl SessionSource {
    /// Short prefix used in a session's full label.
    pub fn prefix(&self) -> &'static str {
        match self {
            Self::MorpheusTab => "morpheus",
            Self::Pi => "pi",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Reasonix => "reasonix",
            Self::Agy => "agy",
        }
    }
}

/// One session the user can resume, from Morpheus or a foreign harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumableSession {
    pub id: String,
    pub source: SessionSource,
    pub source_label: String,
    pub title: String,
    pub path: PathBuf,
    pub updated_unix_ms: u64,
    pub turns: usize,
}

impl ResumableSession {
    /// Stable label such as `morpheus/main` or `claude/abc123`.
    pub fn full_label(&self) -> String {
        format!("{}/{}", self.source.prefix(), self.source_label)
    }
}

/// Discover resume-able sessions in a Morpheus workspace and in the foreign
/// harness stores under the current user's home directory.
///
/// This is the collecting form of
/// [`discover_resumable_sessions_streaming`], capped at
/// [`COLLECTED_SESSION_LIMIT`] sessions, newest first.
pub fn discover_resumable_sessions(workspace_dir: &Path, host: &str) -> Vec<ResumableSession> {
    let mut sessions = Vec::new();
    discover_resumable_sessions_streaming(workspace_dir, host, |session| {
        sessions.push(session);
        sessions.len() < COLLECTED_SESSION_LIMIT
    });
    sessions
}

/// Stream every resumable session, newest first, as soon as it is known.
///
/// Discovery is metadata-only: candidate files are collected from the
/// workspace and every foreign harness store without opening any of them,
/// then sorted by modification time. Only the first [`HEAD_PREVIEW_BYTES`] of
/// each selected file is read to produce its one-line title and approximate
/// turn count, so a multi-megabyte transcript never has to be read in full
/// just to fill a picker row.
///
/// Return `false` from `on_session` to stop immediately; a UI can close its
/// modal and cancel the rest of the walk without waiting for the store.
pub fn discover_resumable_sessions_streaming<F>(workspace_dir: &Path, host: &str, on_session: F)
where
    F: FnMut(ResumableSession) -> bool,
{
    stream_resumable_sessions(workspace_dir, host, home_dir().as_deref(), on_session);
}

/// [`discover_resumable_sessions_streaming`] with an explicit home directory.
fn stream_resumable_sessions<F>(
    workspace_dir: &Path,
    host: &str,
    home: Option<&Path>,
    mut on_session: F,
) where
    F: FnMut(ResumableSession) -> bool,
{
    for candidate in collect_candidates(workspace_dir, host, home) {
        let Some(session) = candidate.into_resumable() else {
            continue;
        };
        if !on_session(session) {
            break;
        }
    }
}

/// Testable form of [`discover_resumable_sessions`] with an explicit home.
#[cfg(test)]
fn discover_resumable_sessions_in(
    workspace_dir: &Path,
    host: &str,
    home: &Path,
) -> Vec<ResumableSession> {
    let mut sessions = Vec::new();
    stream_resumable_sessions(workspace_dir, host, Some(home), |session| {
        sessions.push(session);
        sessions.len() < COLLECTED_SESSION_LIMIT
    });
    sessions
}

/// The user's home directory without pulling in an extra dependency.
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()))
        .map(PathBuf::from)
}

/// A session file found by metadata alone, before any of it is read.
struct SessionCandidate {
    path: PathBuf,
    source: SessionSource,
    label: String,
    updated_unix_ms: u64,
}

impl SessionCandidate {
    fn full_label(&self) -> String {
        format!("{}/{}", self.source.prefix(), self.label)
    }

    /// Phase C: read only the head of the file to build a picker row.
    fn into_resumable(self) -> Option<ResumableSession> {
        let scan = scan_session_head(&self.path, &self.source)?;
        let (title, turns) = match self.source {
            SessionSource::MorpheusTab => (
                scan.morpheus_preview
                    .unwrap_or_else(|| "no ledger rows yet".to_string()),
                scan.rows,
            ),
            _ => {
                let title = if scan.first_user.is_none() && scan.last_user.is_none() {
                    format!("{} (no user messages)", self.label)
                } else {
                    preview_title(scan.first_user.as_deref(), scan.last_user.as_deref())
                };
                (title, scan.user_turns)
            }
        };
        Some(ResumableSession {
            id: self.label.clone(),
            source: self.source,
            source_label: self.label,
            title,
            path: self.path,
            updated_unix_ms: self.updated_unix_ms,
            turns,
        })
    }
}

/// Phase A + B: collect every candidate from metadata alone, then order them
/// newest first across all harnesses.
fn collect_candidates(
    workspace_dir: &Path,
    host: &str,
    home: Option<&Path>,
) -> Vec<SessionCandidate> {
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    collect_morpheus_candidates(workspace_dir, host, &mut seen, &mut candidates);
    if let Some(home) = home {
        collect_foreign_candidates(home, &mut seen, &mut candidates);
        collect_agy_candidates(home, &mut seen, &mut candidates);
    }
    candidates.sort_by(|a, b| {
        b.updated_unix_ms
            .cmp(&a.updated_unix_ms)
            .then_with(|| a.full_label().cmp(&b.full_label()))
    });
    candidates
}

/// `<workspace>/logs/<host>-<tab>.jsonl` -> one candidate per tab.
fn collect_morpheus_candidates(
    workspace_dir: &Path,
    host: &str,
    seen: &mut HashSet<PathBuf>,
    candidates: &mut Vec<SessionCandidate>,
) {
    let Ok(entries) = std::fs::read_dir(workspace_dir.join("logs")) else {
        return;
    };
    let prefix = format!("{host}-");
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(stripped) = name.strip_prefix(&prefix) else {
            continue;
        };
        let Some(tab) = stripped.strip_suffix(".jsonl").map(str::to_string) else {
            continue;
        };
        if tab.is_empty() || !path.is_file() || !seen.insert(path.clone()) {
            continue;
        }
        candidates.push(SessionCandidate {
            updated_unix_ms: file_mtime_ms(&path),
            path,
            source: SessionSource::MorpheusTab,
            label: tab,
        });
    }
}

/// Walk every foreign harness store for `*.jsonl` sessions. No file contents
/// are read here; only paths and modification times are collected.
fn collect_foreign_candidates(
    home: &Path,
    seen: &mut HashSet<PathBuf>,
    candidates: &mut Vec<SessionCandidate>,
) {
    let roots = [
        (
            SessionSource::Pi,
            home.join(".pi").join("agent").join("sessions"),
            3,
        ),
        (SessionSource::Claude, home.join(".claude").join("projects"), 3),
        (SessionSource::Codex, home.join(".codex").join("sessions"), 4),
        // Reasonix has used a couple of layouts. Read the documented
        // locations and the real per-project session store when it exists.
        (
            SessionSource::Reasonix,
            home.join(".reasonix").join("sessions"),
            3,
        ),
        (
            SessionSource::Reasonix,
            home.join(".reasonix").join("projects"),
            4,
        ),
        (
            SessionSource::Reasonix,
            home.join(".local").join("share").join("reasonix"),
            3,
        ),
    ];

    for (source, root, max_depth) in roots {
        let mut files = Vec::new();
        collect_jsonl_files(&root, max_depth, &mut files);
        for path in files {
            if !seen.insert(path.clone()) {
                continue;
            }
            let label = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            candidates.push(SessionCandidate {
                updated_unix_ms: file_mtime_ms(&path),
                path,
                source: source.clone(),
                label,
            });
        }
    }
}

/// Antigravity (the `agy` CLI) keeps one UUID-named conversation directory
/// per session under `~/.gemini/antigravity-cli/brain/`, each with a
/// `.system_generated/logs/transcript.jsonl`. Only that exact child is
/// stat'ed — no recursive walk — so discovery stays one cheap check per
/// conversation.
fn collect_agy_candidates(
    home: &Path,
    seen: &mut HashSet<PathBuf>,
    candidates: &mut Vec<SessionCandidate>,
) {
    let brain = home.join(".gemini").join("antigravity-cli").join("brain");
    let Ok(entries) = std::fs::read_dir(&brain) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
            continue;
        }
        let Some(label) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let path = entry
            .path()
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        if !path.is_file() || !seen.insert(path.clone()) {
            continue;
        }
        candidates.push(SessionCandidate {
            updated_unix_ms: file_mtime_ms(&path),
            path,
            source: SessionSource::Agy,
            label,
        });
    }
}

fn preview_morpheus_row(row: &Value) -> String {
    let kind = row.get("kind").and_then(Value::as_str).unwrap_or("row");
    let text = match kind {
        "MarkRecorded" => {
            let state = row
                .get("mark_state")
                .and_then(Value::as_str)
                .unwrap_or("Marked");
            let claim = row
                .get("mark")
                .and_then(|mark| mark.get("claim"))
                .and_then(Value::as_str);
            match claim {
                Some(claim) if !claim.trim().is_empty() => format!("{state}: {claim}"),
                _ => state.to_string(),
            }
        }
        "RequestShaped" => {
            let request = row
                .get("request_id")
                .and_then(Value::as_str)
                .unwrap_or("request");
            match row.get("harness").and_then(Value::as_str) {
                Some(harness) if !harness.is_empty() => {
                    format!("request {request} via {harness}")
                }
                _ => format!("request {request}"),
            }
        }
        "ResponseObserved" => {
            let request = row
                .get("request_id")
                .and_then(Value::as_str)
                .unwrap_or("request");
            let turns = row.get("turn_count").and_then(Value::as_u64).unwrap_or(0);
            format!("response for {request} ({turns} turns)")
        }
        "DeliveryRefused" => {
            let request = row
                .get("request_id")
                .and_then(Value::as_str)
                .unwrap_or("request");
            let reason = row
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("refused");
            format!("refused {request}: {reason}")
        }
        "VerificationFailed" => {
            let verifier = row
                .get("verifier")
                .and_then(Value::as_str)
                .unwrap_or("verifier");
            format!("verification failed ({verifier})")
        }
        _ => kind.to_string(),
    };
    truncate_chars(&collapse_whitespace(&text), MAX_TITLE_CHARS)
}

/// Recursively gather `*.jsonl` files. `max_depth` counts entries below
/// `root`, so a file directly in `root` is depth 1.
fn collect_jsonl_files(root: &Path, max_depth: usize, found: &mut Vec<PathBuf>) {
    if max_depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect_jsonl_files(&path, max_depth - 1, found);
        } else if file_type.is_file()
            && path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
        {
            found.push(path);
        }
    }
}

fn file_mtime_ms(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Default)]
struct HeadScan {
    rows: usize,
    user_turns: usize,
    first_user: Option<String>,
    last_user: Option<String>,
    morpheus_preview: Option<String>,
}

/// Read only the first [`HEAD_PREVIEW_BYTES`] of a session file to build the
/// picker row. Never reads a long transcript end-to-end.
fn scan_session_head(path: &Path, source: &SessionSource) -> Option<HeadScan> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file).take(HEAD_PREVIEW_BYTES);
    let mut scan = HeadScan::default();
    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        scan.rows += 1;
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match source {
            SessionSource::MorpheusTab => {
                let preview = preview_morpheus_row(&value);
                if !preview.is_empty() {
                    scan.morpheus_preview = Some(preview);
                }
            }
            _ => {
                let Some(text) = user_text(&value, source) else {
                    continue;
                };
                let text = text.trim();
                if text.is_empty() {
                    continue;
                }
                scan.user_turns += 1;
                if scan.first_user.is_none() {
                    scan.first_user = Some(text.to_string());
                }
                scan.last_user = Some(text.to_string());
            }
        }
    }
    Some(scan)
}

/// Pull verbatim user text out of each harness's JSONL dialect.
fn user_text(value: &Value, source: &SessionSource) -> Option<String> {
    match source {
        SessionSource::MorpheusTab => None,
        SessionSource::Pi => {
            if value.get("type").and_then(Value::as_str) != Some("message") {
                return None;
            }
            let message = value.get("message")?;
            if message.get("role").and_then(Value::as_str) != Some("user") {
                return None;
            }
            content_text(message.get("content")?)
        }
        SessionSource::Claude => {
            if value.get("type").and_then(Value::as_str) != Some("user") {
                return None;
            }
            let message = value.get("message")?;
            if message.get("role").and_then(Value::as_str) != Some("user") {
                return None;
            }
            content_text(message.get("content")?)
        }
        SessionSource::Codex => {
            if value.get("type").and_then(Value::as_str) != Some("response_item") {
                return None;
            }
            let payload = value.get("payload")?;
            if payload.get("type").and_then(Value::as_str) != Some("message") {
                return None;
            }
            if payload.get("role").and_then(Value::as_str) != Some("user") {
                return None;
            }
            let text = content_text(payload.get("content")?)?;
            if is_environment_context(&text) {
                return None;
            }
            Some(text)
        }
        SessionSource::Reasonix => {
            // Current Reasonix sessions are plain role/content rows, but some
            // builds wrap them in a `message` object. Accept both.
            if value.get("role").and_then(Value::as_str) == Some("user") {
                return content_text(value.get("content")?);
            }
            let message = value.get("message")?;
            if message.get("role").and_then(Value::as_str) == Some("user") {
                return content_text(message.get("content")?);
            }
            None
        }
        SessionSource::Agy => {
            if value.get("type").and_then(Value::as_str) != Some("USER_INPUT") {
                return None;
            }
            let text = strip_user_request_wrappers(value.get("content").and_then(Value::as_str)?);
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_string())
        }
    }
}

/// Antigravity wraps each prompt in `<USER_REQUEST>` tags and appends
/// `<ADDITIONAL_METADATA>` / `<USER_SETTINGS_CHANGE>` blocks. Keep only the
/// request body so titles and verbatim intent carry just what the user wrote.
fn strip_user_request_wrappers(text: &str) -> String {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    match text.find(OPEN) {
        Some(start) => {
            let rest = &text[start + OPEN.len()..];
            let end = rest.find(CLOSE).unwrap_or(rest.len());
            rest[..end].to_string()
        }
        // A truncated head may lose the opening tag but keep the closer.
        None => text.replace(CLOSE, ""),
    }
}

/// Extract user-authored text from a string or a list of content blocks.
fn content_text(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") | Some("input_text") | Some("output_text") => {
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            if !text.trim().is_empty() {
                                parts.push(text);
                            }
                        }
                    }
                    Some("tool_result") | Some("tool_use") | Some("thinking") | Some("image")
                    | Some("input_image") => {}
                    _ => {
                        if let Some(text) = item.as_str() {
                            if !text.trim().is_empty() {
                                parts.push(text);
                            }
                        }
                    }
                }
            }
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        _ => None,
    }
}

fn is_environment_context(text: &str) -> bool {
    let text = text.trim();
    text.starts_with("<environment_context>") && text.ends_with("</environment_context>")
}

/// Read a session file for intent extraction: the whole file when it is small,
/// or a bounded tail when it is large, so resuming a multi-megabyte transcript
/// stays fast and cannot exhaust memory.
fn read_bounded_session_text(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let len = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
    let mut bytes = Vec::new();
    if len <= MAX_FULL_INTENT_READ_BYTES {
        file.read_to_end(&mut bytes)?;
    } else {
        file.seek(SeekFrom::Start(len - INTENT_TAIL_BYTES))?;
        file.read_to_end(&mut bytes)?;
        // Starting mid-file can split a line; drop the fragment so we never
        // parse a partial row.
        match bytes.iter().position(|byte| *byte == b'\n') {
            Some(index) => {
                bytes.drain(..=index);
            }
            None => bytes.clear(),
        }
    }
    Ok(match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => String::from_utf8_lossy(&error.into_bytes()).into_owned(),
    })
}

/// Read a JSONL session and return up to the last six user messages verbatim,
/// clamped to a sane character budget.
pub fn extract_verbatim_intent(path: &Path, source: SessionSource) -> Result<String> {
    if source == SessionSource::MorpheusTab {
        return extract_morpheus_intent(path);
    }

    let text = read_bounded_session_text(path)?;
    let mut recent: VecDeque<String> = VecDeque::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(text) = user_text(&value, &source) else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        if recent.len() == MAX_USER_MESSAGES {
            recent.pop_front();
        }
        recent.push_back(text.to_string());
    }

    let joined = recent.into_iter().collect::<Vec<_>>().join("\n\n");
    Ok(clamp_intent(joined))
}

/// A Morpheus ledger has no user prompt text, so carry the last six ledger
/// actions instead. This keeps resume useful for a local tab without inventing
/// transcript content.
fn extract_morpheus_intent(path: &Path) -> Result<String> {
    let text = read_bounded_session_text(path)?;
    let mut recent: VecDeque<String> = VecDeque::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let preview = preview_morpheus_row(&value);
        if preview.is_empty() {
            continue;
        }
        if recent.len() == MAX_USER_MESSAGES {
            recent.pop_front();
        }
        recent.push_back(preview);
    }

    if recent.is_empty() {
        let label = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "tab".to_string());
        return Ok(format!("Resume Morpheus tab {label}."));
    }

    Ok(clamp_intent(
        recent.into_iter().collect::<Vec<_>>().join("\n"),
    ))
}

/// Truncate on a character boundary, keeping the head and tail so both the
/// original rules and the latest request survive.
fn clamp_intent(text: String) -> String {
    let char_count = text.chars().count();
    if char_count <= MAX_INTENT_CHARS {
        return text;
    }
    let marker = "\n…\n";
    let head_len = MAX_INTENT_CHARS / 2;
    let tail_len = MAX_INTENT_CHARS.saturating_sub(head_len + marker.chars().count());
    let head: String = text.chars().take(head_len).collect();
    let tail: String = text.chars().skip(char_count - tail_len).collect();
    format!("{head}{marker}{tail}")
}

fn preview_title(first: Option<&str>, last: Option<&str>) -> String {
    let first = first
        .map(collapse_whitespace)
        .filter(|text| !text.is_empty());
    let last = last
        .map(collapse_whitespace)
        .filter(|text| !text.is_empty());
    let title = match (first, last) {
        (Some(first), Some(last)) if first != last => format!("{first} … {last}"),
        (Some(first), _) => first,
        (None, Some(last)) => last,
        (None, None) => "untitled session".to_string(),
    };
    truncate_chars(&title, MAX_TITLE_CHARS)
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Recent receipt/artifact handles already present in the workspace.
fn recent_handles(engine: &MorpheusEngine) -> Vec<String> {
    const LIMIT: usize = 8;
    let mut handles: Vec<String> = Vec::new();

    if let Ok(rows) = engine.ledger().rows() {
        for row in rows.iter().rev() {
            for elided in row.elided.iter().rev() {
                if !handles.contains(&elided.handle) {
                    handles.push(elided.handle.clone());
                    if handles.len() >= LIMIT {
                        return handles;
                    }
                }
            }
        }
    }

    let mut blobs: Vec<(u64, PathBuf)> = match std::fs::read_dir(engine.memory().handles_dir()) {
        Ok(entries) => entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if path
                    .extension()
                    .is_some_and(|extension| extension == "blob")
                {
                    Some((file_mtime_ms(&path), path))
                } else {
                    None
                }
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    blobs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    for (_, path) in blobs {
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if !is_sha256_hex(stem) {
            continue;
        }
        let handle = format!("sha256:{stem}");
        if !handles.contains(&handle) {
            handles.push(handle);
            if handles.len() >= LIMIT {
                break;
            }
        }
    }
    handles
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Extract verbatim intent from a foreign session and seal a handoff packet
/// bound to `target_harness`, together with recent handles and the latest Mark.
pub fn resume_foreign_session(
    engine: &MorpheusEngine,
    session: &ResumableSession,
    target_harness: &str,
) -> Result<HandoffPacket> {
    let mut intent = extract_verbatim_intent(&session.path, session.source.clone())?;
    if intent.trim().is_empty() {
        intent = format!(
            "Resume {} session \"{}\" verbatim. No user-authored text was found in the saved session.",
            session.full_label(),
            session.title
        );
    }

    let handles = recent_handles(engine);
    let latest_mark = engine.latest_mark_state()?;
    let mut packet = HandoffPacket::new(
        intent,
        handles,
        latest_mark,
        session.source_label.clone(),
        target_harness,
    );
    packet.seal();
    packet.verify()?;
    Ok(packet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::MorpheusEngine;

    #[test]
    fn discovers_morpheus_tabs_in_temp_workspace() {
        let root = crate::test_support::temp_dir("sessions-morpheus");
        let workspace = root.join("workspace");
        let home = root.join("home");
        std::fs::create_dir_all(workspace.join("logs")).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        let log = workspace.join("logs").join("testhost-main.jsonl");
        let rows = [
            r#"{"seq":1,"recorded_at_unix_ms":1,"kind":"RequestShaped","request_id":"req_1","harness":"reasonix"}"#,
            r#"{"seq":2,"recorded_at_unix_ms":2,"kind":"MarkRecorded","request_id":"req_1","mark_state":"Marked","mark":{"task_id":"t1","claim":"ships universal resume","verifier":"cmd","artifact_ref":"out.txt","artifact_sha256":"00","mark_state":"Marked"}}"#,
        ];
        std::fs::write(&log, rows.join("\n") + "\n").unwrap();
        // A log for a different host must not be claimed by this host.
        std::fs::write(
            workspace.join("logs").join("otherhost-ignored.jsonl"),
            "{\"kind\":\"RequestShaped\"}\n",
        )
        .unwrap();

        let sessions = discover_resumable_sessions_in(&workspace, "testhost", &home);

        let main = sessions
            .iter()
            .find(|session| session.source == SessionSource::MorpheusTab)
            .expect("testhost tab was discovered");
        assert_eq!(main.id, "main");
        assert_eq!(main.source_label, "main");
        assert_eq!(main.full_label(), "morpheus/main");
        assert_eq!(main.turns, 2);
        assert!(main.title.contains("ships universal resume"));
        assert_eq!(main.path, log);
        assert!(!sessions
            .iter()
            .any(|session| session.source_label == "ignored"));

        // The Morpheus ledger carries its last six actions through resume.
        let intent = extract_verbatim_intent(&main.path, SessionSource::MorpheusTab).unwrap();
        assert!(intent.contains("ships universal resume"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn discovers_foreign_sessions_extracts_intent_and_seals_packet() {
        let root = crate::test_support::temp_dir("sessions-foreign");
        let workspace = root.join("workspace");
        let home = root.join("home");

        let pi_file = home
            .join(".pi")
            .join("agent")
            .join("sessions")
            .join("-tmp-project")
            .join("2026-11-15_alpha.jsonl");
        let claude_file = home
            .join(".claude")
            .join("projects")
            .join("-tmp-project")
            .join("claude-abc123.jsonl");
        std::fs::create_dir_all(pi_file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(claude_file.parent().unwrap()).unwrap();

        let pi_text = [
            r#"{"type":"session","version":3,"id":"pi-1","timestamp":"2026-11-15T10:00:00.000Z","cwd":"/tmp/project"}"#,
            r#"{"type":"message","id":"m1","timestamp":1,"message":{"role":"system","content":"you are pi"}}"#,
            r#"{"type":"message","id":"m2","timestamp":2,"message":{"role":"user","content":[{"type":"text","text":"Implement universal resume exactly as specified."}]}}"#,
            r#"{"type":"message","id":"m3","timestamp":3,"message":{"role":"assistant","content":[{"type":"text","text":"Working on it."}]}}"#,
            r#"{"type":"message","id":"m4","timestamp":4,"message":{"role":"user","content":[{"type":"text","text":"Never edit morpheus-core or its lockfile."}]}}"#,
        ]
        .join("\n")
            + "\n";
        std::fs::write(&pi_file, &pi_text).unwrap();

        let claude_text = [
            r#"{"type":"mode","mode":"default","sessionId":"claude-abc123"}"#,
            r#"{"type":"user","message":{"role":"user","content":"Resume my Claude tab and keep the routine intact."}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ignored tool output"}]}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"Keep foreign session files read-only."}]}}"#,
        ]
        .join("\n")
            + "\n";
        std::fs::write(&claude_file, &claude_text).unwrap();

        let engine = MorpheusEngine::open(&workspace, "host", "main").unwrap();
        let receipt = engine.put_receipt(b"artifact bytes").unwrap();

        let sessions = discover_resumable_sessions_in(&workspace, "host", &home);

        let pi = sessions
            .iter()
            .find(|session| session.source == SessionSource::Pi)
            .expect("mock pi session was discovered");
        assert_eq!(pi.id, "2026-11-15_alpha");
        assert_eq!(pi.source_label, "2026-11-15_alpha");
        assert_eq!(pi.full_label(), "pi/2026-11-15_alpha");
        assert_eq!(pi.turns, 2);
        assert!(pi.title.contains("Implement universal resume"));
        assert!(pi.title.contains("Never edit morpheus-core"));

        let claude = sessions
            .iter()
            .find(|session| session.source == SessionSource::Claude)
            .expect("mock claude session was discovered");
        assert_eq!(claude.full_label(), "claude/claude-abc123");
        assert_eq!(claude.turns, 2, "tool results are not user turns");

        let pi_intent = extract_verbatim_intent(&pi.path, SessionSource::Pi).unwrap();
        assert!(pi_intent.contains("Implement universal resume exactly as specified."));
        assert!(pi_intent.contains("Never edit morpheus-core or its lockfile."));

        let claude_intent = extract_verbatim_intent(&claude.path, SessionSource::Claude).unwrap();
        assert!(claude_intent.contains("Resume my Claude tab and keep the routine intact."));
        assert!(claude_intent.contains("Keep foreign session files read-only."));
        assert!(!claude_intent.contains("ignored tool output"));

        let packet = resume_foreign_session(&engine, pi, "reasonix").unwrap();
        packet.verify().expect("sealed packet verifies");
        assert_eq!(packet.source_harness, "2026-11-15_alpha");
        assert_eq!(packet.target_harness, "reasonix");
        assert_eq!(packet.packet_sha256.len(), 64);
        assert_eq!(packet.latest_mark_state, "Pending");
        assert!(packet
            .verbatim_user_intent_and_rules
            .contains("Never edit morpheus-core"));
        assert!(
            packet.memory_and_artifact_handles.contains(&receipt.handle),
            "recent workspace handles are carried into the packet"
        );

        let claude_packet = resume_foreign_session(&engine, claude, "codex").unwrap();
        claude_packet.verify().expect("claude packet verifies");

        // Foreign session stores are strictly read-only.
        assert_eq!(std::fs::read_to_string(&pi_file).unwrap(), pi_text);
        assert_eq!(std::fs::read_to_string(&claude_file).unwrap(), claude_text);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn discovers_antigravity_sessions_extracts_user_input_and_seals_packet() {
        let root = crate::test_support::temp_dir("sessions-agy");
        let workspace = root.join("workspace");
        let home = root.join("home");
        let conversation = "1b2c3d4e-0000-4000-8000-abcdefabcdef";
        let brain = home.join(".gemini").join("antigravity-cli").join("brain");
        let transcript = brain
            .join(conversation)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();

        let transcript_text = [
            r#"{"step_index":0,"type":"USER_INPUT","content":"<USER_REQUEST>\nImplement Agy session resume exactly as specified.\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-12-08T10:00:00-05:00.\n</ADDITIONAL_METADATA>"}"#,
            r#"{"step_index":1,"type":"PLANNER_RESPONSE","content":"assistant text is not user intent"}"#,
            r#"{"step_index":2,"type":"USER_INPUT","content":"<USER_REQUEST>Never edit morpheus-core.</USER_REQUEST>"}"#,
        ]
        .join("\n")
            + "\n";
        std::fs::write(&transcript, &transcript_text).unwrap();

        // Only the exact `.system_generated/logs/transcript.jsonl` child of a
        // conversation directory counts; shallower and deeper look-alikes are
        // not sessions.
        let shallow = brain.join("not-a-conversation").join("transcript.jsonl");
        std::fs::create_dir_all(shallow.parent().unwrap()).unwrap();
        std::fs::write(
            &shallow,
            "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>decoy</USER_REQUEST>\"}\n",
        )
        .unwrap();
        let deep = brain
            .join("nested")
            .join("nested")
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        std::fs::create_dir_all(deep.parent().unwrap()).unwrap();
        std::fs::write(
            &deep,
            "{\"type\":\"USER_INPUT\",\"content\":\"<USER_REQUEST>decoy</USER_REQUEST>\"}\n",
        )
        .unwrap();

        let engine = MorpheusEngine::open(&workspace, "host", "main").unwrap();
        let sessions = discover_resumable_sessions_in(&workspace, "host", &home);

        let agy_sessions: Vec<&ResumableSession> = sessions
            .iter()
            .filter(|session| session.source == SessionSource::Agy)
            .collect();
        assert_eq!(agy_sessions.len(), 1, "decoys are not discovered");
        let agy = agy_sessions[0];
        assert_eq!(agy.id, conversation);
        assert_eq!(agy.source_label, conversation);
        assert_eq!(agy.full_label(), format!("agy/{conversation}"));
        assert_eq!(agy.path, transcript);
        assert_eq!(agy.turns, 2, "only USER_INPUT rows are user turns");
        assert!(agy.title.contains("Implement Agy session resume"));
        assert!(agy.title.contains("Never edit morpheus-core"));
        assert!(!agy.title.contains("USER_REQUEST"));
        assert!(!agy.title.contains("ADDITIONAL_METADATA"));

        let intent = extract_verbatim_intent(&agy.path, SessionSource::Agy).unwrap();
        assert!(intent.contains("Implement Agy session resume exactly as specified."));
        assert!(intent.contains("Never edit morpheus-core."));
        assert!(!intent.contains("USER_REQUEST"));
        assert!(!intent.contains("ADDITIONAL_METADATA"));
        assert!(!intent.contains("assistant text is not user intent"));

        let packet = resume_foreign_session(&engine, agy, "reasonix").unwrap();
        packet.verify().expect("sealed agy packet verifies");
        assert_eq!(packet.source_harness, conversation);
        assert_eq!(packet.target_harness, "reasonix");
        assert_eq!(packet.packet_sha256.len(), 64);
        assert!(packet
            .verbatim_user_intent_and_rules
            .contains("Never edit morpheus-core"));

        // The Antigravity store is strictly read-only.
        assert_eq!(
            std::fs::read_to_string(&transcript).unwrap(),
            transcript_text
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    fn set_mtime(path: &Path, unix_ms: u64) {
        let file = File::options().write(true).open(path).unwrap();
        let modified = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(unix_ms);
        file.set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
    }

    #[test]
    fn streaming_discovery_is_newest_first_and_stops_on_request() {
        let root = crate::test_support::temp_dir("sessions-streaming");
        let workspace = root.join("workspace");
        let home = root.join("home");
        let sessions_dir = home
            .join(".pi")
            .join("agent")
            .join("sessions")
            .join("-tmp-project");
        std::fs::create_dir_all(&sessions_dir).unwrap();
        std::fs::create_dir_all(workspace.join("logs")).unwrap();

        let write_pi_session = |name: &str, mtime_ms: u64| {
            let path = sessions_dir.join(name);
            let row = format!(
                "{{\"type\":\"message\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"text\",\"text\":\"{name} intent\"}}]}}}}\n"
            );
            std::fs::write(&path, row).unwrap();
            set_mtime(&path, mtime_ms);
            path
        };
        let oldest = write_pi_session("oldest.jsonl", 1_000);
        let newest = write_pi_session("newest.jsonl", 3_000);
        let middle = write_pi_session("middle.jsonl", 2_000);

        // A Morpheus ledger participates in the same cross-harness ordering.
        let tab = workspace.join("logs").join("host-main.jsonl");
        std::fs::write(
            &tab,
            "{\"kind\":\"RequestShaped\",\"request_id\":\"req_1\"}\n",
        )
        .unwrap();
        set_mtime(&tab, 4_000);

        let mut all = Vec::new();
        stream_resumable_sessions(&workspace, "host", Some(&home), |session| {
            all.push(session);
            true
        });

        assert_eq!(
            all.iter()
                .map(|session| session.updated_unix_ms)
                .collect::<Vec<_>>(),
            vec![4_000, 3_000, 2_000, 1_000],
            "sessions stream strictly newest-first across harnesses"
        );
        assert!(all.windows(2).all(|pair| pair[0].updated_unix_ms > pair[1].updated_unix_ms));
        assert_eq!(
            all.iter().map(|session| session.path.clone()).collect::<Vec<_>>(),
            vec![tab, newest, middle, oldest]
        );

        let mut seen = Vec::new();
        stream_resumable_sessions(&workspace, "host", Some(&home), |session| {
            seen.push(session.updated_unix_ms);
            false
        });
        assert_eq!(
            seen,
            vec![4_000],
            "the walk stops immediately once the receiver declines"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
